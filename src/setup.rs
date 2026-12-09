//! One-time setup inside each workshop, repeated after every
//! `workshop restore`: the implementer's git identity, Copilot's trailer
//! setting and user-level instructions, and OpenCode's review agent.

use std::time::Duration;

use crate::agent::AgentKind;
use crate::config::{Config, Side};
use crate::error::{Error, Result};
use crate::exec::Runner;
use crate::workshop::{Call, Workshop};

/// Built-in user-level instructions for Copilot.
pub const COPILOT_INSTRUCTIONS: &str = include_str!("../templates/copilot-instructions.md");

/// Built-in OpenCode review agent (V1 `permission:` map).
pub const REVIEW_AGENT: &str = include_str!("../templates/review-agent.md");

/// Where Copilot reads user-level instructions, relative to `$HOME`.
const COPILOT_INSTRUCTIONS_PATH: &str = ".copilot/copilot-instructions.md";

/// Where OpenCode reads the `review` agent, relative to `$HOME`.
const REVIEW_AGENT_PATH: &str = ".config/opencode/agents/review.md";

/// Writes stdin to `$HOME/<relative path>`, creating parent directories.
const WRITE_HOME_FILE: &str = r#"f="$HOME/$1"; mkdir -p "$(dirname "$f")" && cat > "$f""#;

const MAX_OUTPUT: usize = 1 << 20;

/// Fills `{implementer}` and `{reviewer}` in a template.
pub fn render(template: &str, cfg: &Config) -> String {
    template
        .replace("{implementer}", &cfg.implementer.name)
        .replace("{reviewer}", &cfg.reviewer.name)
}

/// Template for a side: the configured file, or the built-in one.
fn instructions(side: &Side, builtin: &str) -> Result<String> {
    match &side.instructions {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display()))),
        None => Ok(builtin.to_owned()),
    }
}

/// Configures both workshops. Returns a line per completed step.
pub async fn setup<R: Runner>(
    cfg: &Config,
    dev: &Workshop<'_, R>,
    review: &Workshop<'_, R>,
    timeout: Duration,
) -> Result<Vec<String>> {
    let call = Call::new(timeout, MAX_OUTPUT);
    let mut done = Vec::new();

    let who = &cfg.implementer;
    dev.exec(&["git", "config", "--global", "user.name", &who.name], call)
        .await?;
    dev.exec(
        &["git", "config", "--global", "user.email", &who.email],
        call,
    )
    .await?;
    done.push(format!(
        "{}: git identity {} <{}>",
        dev.name(),
        who.name,
        who.email
    ));

    if let Some(dir) = &cfg.dev.transcript_dir {
        dev.exec(&["mkdir", "-p", dir], call).await?;
        done.push(format!("{}: transcript directory {dir}", dev.name()));
    }

    if cfg.dev.agent == AgentKind::Copilot {
        dev.exec(&["copilot", "config", "includeCoAuthoredBy", "false"], call)
            .await?;
        let value = dev
            .exec(&["copilot", "config", "includeCoAuthoredBy"], call)
            .await?
            .stdout_text();
        if value.trim() != "false" {
            return Err(Error::Config(format!(
                "includeCoAuthoredBy is `{}` after setting it to false",
                value.trim()
            )));
        }
        done.push(format!("{}: includeCoAuthoredBy=false", dev.name()));

        let text = render(&instructions(&cfg.dev, COPILOT_INSTRUCTIONS)?, cfg);
        write_home_file(dev, COPILOT_INSTRUCTIONS_PATH, &text, call).await?;
        done.push(format!("{}: ~/{COPILOT_INSTRUCTIONS_PATH}", dev.name()));
    }

    if cfg.review.agent == AgentKind::Opencode {
        let text = render(&instructions(&cfg.review, REVIEW_AGENT)?, cfg);
        write_home_file(review, REVIEW_AGENT_PATH, &text, call).await?;
        done.push(format!("{}: ~/{REVIEW_AGENT_PATH}", review.name()));
    }
    Ok(done)
}

async fn write_home_file<R: Runner>(
    ws: &Workshop<'_, R>,
    relative: &str,
    text: &str,
    call: Call<'_>,
) -> Result<()> {
    ws.exec(
        &["sh", "-c", WRITE_HOME_FILE, "sh", relative],
        call.stdin(text.as_bytes()),
    )
    .await
    .map(drop)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::exec::CommandSpec;
    use crate::exec::fake::{FakeRunner, ok};

    #[test]
    fn templates_use_the_personas() {
        let cfg = Config::example();
        let dev = render(COPILOT_INSTRUCTIONS, &cfg);
        assert!(dev.starts_with("You're helping Alex,"));
        let review = render(REVIEW_AGENT, &cfg);
        assert!(review.contains("Helps Sam review"));
        assert!(review.contains("permission:\n  edit: deny"));
        assert!(
            !review.contains("permissions:"),
            "V2 syntax is ignored by OpenCode 1.x"
        );
        let scanner =
            crate::scan::Scanner::new(crate::scan::DEFAULT_TELLTALES, &[]).expect("scanner");
        assert_eq!(scanner.first(&dev), None);
        assert_eq!(
            scanner.first(review.split("---").nth(2).unwrap_or_default()),
            None
        );
    }

    #[tokio::test]
    async fn setup_configures_both_sides() {
        let seen: Arc<Mutex<Vec<CommandSpec>>> = Arc::default();
        let log = Arc::clone(&seen);
        let runner = FakeRunner::new(move |spec| {
            log.lock().expect("lock").push(spec.clone());
            if spec.args.ends_with(&[
                "copilot".into(),
                "config".into(),
                "includeCoAuthoredBy".into(),
            ]) {
                ok("false\n")
            } else {
                ok("")
            }
        });
        let cfg = Config::example();
        let dev = Workshop::new(&runner, "workshop", Path::new("/d"), "dev", &[]);
        let review = Workshop::new(&runner, "workshop", Path::new("/r"), "review", &[]);
        let done = setup(&cfg, &dev, &review, Duration::from_secs(5))
            .await
            .expect("setup");
        assert_eq!(done.len(), 5);
        let seen = seen.lock().expect("lock");
        let agent_file = seen
            .iter()
            .find(|s| s.args.last().is_some_and(|a| a == REVIEW_AGENT_PATH))
            .expect("agent file written");
        assert!(agent_file.args.contains(&"review".to_owned()));
        assert!(String::from_utf8_lossy(&agent_file.stdin).contains("Helps Sam"));
    }

    #[tokio::test]
    async fn unchanged_trailer_setting_fails() {
        let runner = FakeRunner::new(|_| ok("true\n"));
        let cfg = Config::example();
        let dev = Workshop::new(&runner, "workshop", Path::new("/d"), "dev", &[]);
        let review = Workshop::new(&runner, "workshop", Path::new("/r"), "review", &[]);
        assert!(
            setup(&cfg, &dev, &review, Duration::from_secs(5))
                .await
                .is_err()
        );
    }
}
