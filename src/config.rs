//! Orchestrator configuration (`config.json`).
//!
//! Paths may start with `~`; relative paths are resolved against the
//! directory of the configuration file.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::AgentKind;
use crate::error::{Error, Result};
use crate::sanitize::SanitizerConfig;
use crate::util::expand_home;

/// Default location of the configuration file.
pub const DEFAULT_CONFIG: &str = "~/blind/orch/config.json";

/// Top-level configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Per-ticket state and artifacts (host only, never mounted).
    pub state_dir: PathBuf,
    /// Directory of `<ID>.md` ticket files.
    pub tickets_dir: PathBuf,
    /// Host-only trusted clone the branches are rebuilt in.
    pub trusted_clone: PathBuf,
    /// Manifest of pinned workshop definitions (`sha256sum` format).
    pub pin_manifest: PathBuf,
    /// Upstream base in the trusted clone, e.g. `origin/main`.
    pub base_ref: String,
    /// The implementer persona; commits are authored as this person.
    pub implementer: Persona,
    /// The reviewer persona.
    pub reviewer: Persona,
    /// Branch prefix; defaults to the implementer's lowercase first name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_prefix: Option<String>,
    /// The implementer's workshop.
    pub dev: Side,
    /// The reviewer's workshop.
    pub review: Side,
    /// Loop policy.
    #[serde(default, rename = "loop")]
    pub policy: LoopPolicy,
    /// Sanitizer lists and caps.
    #[serde(default)]
    pub sanitizer: SanitizerConfig,
    /// Size and time limits.
    #[serde(default)]
    pub limits: Limits,
    /// External programs.
    #[serde(default)]
    pub programs: Programs,
}

/// A persona: the name the other side sees and the commit identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Persona {
    /// Display name, e.g. `Alex`.
    pub name: String,
    /// Email address used in commits.
    pub email: String,
}

/// One workshop and the agent running in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Side {
    /// Host path of the Workshop project (the directory with `.workshop/`).
    pub project: PathBuf,
    /// Workshop name inside the project.
    pub workshop: String,
    /// Output format of the agent action.
    pub agent: AgentKind,
    /// Credentials passed to the agent action only (`--env NAME`).
    #[serde(default)]
    pub credentials: Vec<Credential>,
    /// Time budget of one agent call, in seconds.
    #[serde(default = "default_agent_timeout")]
    pub timeout_secs: u64,
    /// Extra arguments appended to every agent action call.
    #[serde(default)]
    pub agent_args: Vec<String>,
    /// Directory inside the workshop for transcripts (Copilot `--share`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_dir: Option<String>,
    /// File installed as the agent's persona instructions by `setup`
    /// (defaults to the built-in template for the agent kind).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<PathBuf>,
}

impl Side {
    /// Agent call time budget.
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}

/// A secret handed to an agent through an environment variable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    /// Variable name, e.g. `COPILOT_GITHUB_TOKEN`.
    pub env: String,
    /// `secret-tool lookup` attributes; when empty (or the lookup fails) the
    /// orchestrator's own environment is used.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub keyring: BTreeMap<String, String>,
}

/// When to stop and hand the ticket to the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoopPolicy {
    /// Escalate after this many review rounds without approval.
    pub max_rounds: u32,
    /// Escalate when one blocking thread is reopened this many times.
    pub max_reopens: u32,
    /// Telltale lint failures sent back before escalating (per round).
    pub lint_retries: u32,
    /// Requests to resend unreadable JSON (per round and side).
    pub format_retries: u32,
    /// Approvals with open blocking threads sent back (per round).
    pub mismatch_retries: u32,
    /// Nudges about uncommitted changes (per round).
    pub commit_retries: u32,
    /// Ask the dev workshop for uncommitted changes before exporting.
    pub check_dirty: bool,
    /// `workshop restore` and re-run setup before each new ticket.
    pub restore_between_tickets: bool,
    /// Before accepting an approval, review once more in a fresh session.
    pub fresh_final_review: bool,
}

impl Default for LoopPolicy {
    fn default() -> Self {
        Self {
            max_rounds: 5,
            max_reopens: 2,
            lint_retries: 2,
            format_retries: 2,
            mismatch_retries: 1,
            commit_retries: 1,
            check_dirty: true,
            restore_between_tickets: false,
            fresh_final_review: false,
        }
    }
}

/// Size and time limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Time budget of non-agent workshop and git calls, in seconds.
    pub step_timeout_secs: u64,
    /// Largest accepted patch series from the dev workshop.
    pub max_patch_bytes: usize,
    /// Largest binary file whose content is scanned; bigger ones are
    /// reported back instead of crossing unread.
    pub max_binary_bytes: usize,
    /// Largest captured agent output.
    pub max_agent_output_bytes: usize,
    /// Prompts are trimmed to stay below this (actions may receive them as
    /// a single argument, which Linux caps at 128 KiB).
    pub max_prompt_bytes: usize,
    /// Cap on the range-diff shown to the reviewer.
    pub max_range_diff_chars: usize,
    /// Cap on `git status` output shown to the implementer.
    pub max_status_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            step_timeout_secs: 600,
            max_patch_bytes: 64 << 20,
            max_binary_bytes: 32 << 20,
            max_agent_output_bytes: 64 << 20,
            max_prompt_bytes: 100_000,
            max_range_diff_chars: 40_000,
            max_status_chars: 4_000,
        }
    }
}

impl Limits {
    /// Non-agent step time budget.
    pub fn step_timeout(&self) -> Duration {
        Duration::from_secs(self.step_timeout_secs)
    }
}

/// External programs (names or absolute paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Programs {
    /// Workshop CLI.
    pub workshop: String,
    /// Git, used only in the trusted clone.
    pub git: String,
    /// Keyring lookups.
    pub secret_tool: String,
}

impl Default for Programs {
    fn default() -> Self {
        Self {
            workshop: "workshop".to_owned(),
            git: "git".to_owned(),
            secret_tool: "secret-tool".to_owned(),
        }
    }
}

fn default_agent_timeout() -> u64 {
    45 * 60
}

impl Config {
    /// Reads, resolves and validates a configuration file.
    pub fn load(path: &Path, home: Option<&Path>) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        let mut cfg: Self = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        cfg.resolve_paths(base, home)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Expands `~` and makes every path absolute relative to `base`.
    pub fn resolve_paths(&mut self, base: &Path, home: Option<&Path>) -> Result<()> {
        let base = if base.is_absolute() {
            base.to_path_buf()
        } else {
            std::env::current_dir()?.join(base)
        };
        let fix = |p: &mut PathBuf| -> Result<()> {
            let expanded = expand_home(p, home)?;
            *p = normalize(&base.join(expanded));
            Ok(())
        };
        fix(&mut self.state_dir)?;
        fix(&mut self.tickets_dir)?;
        fix(&mut self.trusted_clone)?;
        fix(&mut self.pin_manifest)?;
        for side in [&mut self.dev, &mut self.review] {
            fix(&mut side.project)?;
            if let Some(p) = side.instructions.as_mut() {
                fix(p)?;
            }
        }
        Ok(())
    }

    /// Checks names, identities and the isolation between the two sides.
    pub fn validate(&self) -> Result<()> {
        for (what, p) in [
            ("implementer", &self.implementer),
            ("reviewer", &self.reviewer),
        ] {
            p.validate(what)?;
        }
        if self
            .implementer
            .name
            .eq_ignore_ascii_case(&self.reviewer.name)
        {
            return Err(Error::Config(
                "implementer and reviewer need different names".to_owned(),
            ));
        }
        if !valid_ref_component(&self.branch_prefix()) {
            return Err(Error::Config(format!(
                "invalid branch prefix `{}`",
                self.branch_prefix()
            )));
        }
        if self.base_ref.trim().is_empty()
            || self.base_ref.starts_with('-')
            || self.base_ref.contains(char::is_whitespace)
        {
            return Err(Error::Config(format!(
                "invalid base_ref `{}`",
                self.base_ref
            )));
        }
        for (what, side) in [("dev", &self.dev), ("review", &self.review)] {
            side.validate(what)?;
        }
        if self.dev.project == self.review.project
            || self.dev.project.starts_with(&self.review.project)
            || self.review.project.starts_with(&self.dev.project)
        {
            return Err(Error::Config(
                "dev and review must be separate, non-nested Workshop projects".to_owned(),
            ));
        }
        for (what, path) in [
            ("state_dir", &self.state_dir),
            ("trusted_clone", &self.trusted_clone),
            ("pin_manifest", &self.pin_manifest),
            ("tickets_dir", &self.tickets_dir),
        ] {
            for side in [&self.dev, &self.review] {
                if path.starts_with(&side.project) {
                    return Err(Error::Config(format!(
                        "{what} ({}) must not be inside the Workshop project {}",
                        path.display(),
                        side.project.display()
                    )));
                }
            }
        }
        if self.policy.max_rounds == 0 {
            return Err(Error::Config(
                "loop.max_rounds must be at least 1".to_owned(),
            ));
        }
        if self.limits.max_prompt_bytes < 4096 {
            return Err(Error::Config(
                "limits.max_prompt_bytes is too small".to_owned(),
            ));
        }
        Ok(())
    }

    /// Branch prefix (explicit or derived from the implementer's name).
    pub fn branch_prefix(&self) -> String {
        match &self.branch_prefix {
            Some(p) => p.clone(),
            None => crate::util::slug(
                self.implementer
                    .name
                    .split_whitespace()
                    .next()
                    .unwrap_or("dev"),
            ),
        }
    }

    /// Every credential variable name used by either side.
    pub fn credential_names(&self) -> Vec<&str> {
        self.dev
            .credentials
            .iter()
            .chain(&self.review.credentials)
            .map(|c| c.env.as_str())
            .collect()
    }

    /// A commented-by-example configuration matching the design document.
    pub fn example() -> Self {
        let keyring = |service: &str| {
            BTreeMap::from([
                ("service".to_owned(), service.to_owned()),
                ("account".to_owned(), "blind".to_owned()),
            ])
        };
        Self {
            state_dir: PathBuf::from("~/blind/orch/state"),
            tickets_dir: PathBuf::from("~/blind/tickets"),
            trusted_clone: PathBuf::from("~/blind/orch/trusted"),
            pin_manifest: PathBuf::from("~/blind/orch/definitions.sha256"),
            base_ref: "origin/main".to_owned(),
            implementer: Persona {
                name: "Alex".to_owned(),
                email: "alex@example.com".to_owned(),
            },
            reviewer: Persona {
                name: "Sam".to_owned(),
                email: "sam@example.com".to_owned(),
            },
            branch_prefix: None,
            dev: Side {
                project: PathBuf::from("~/blind/dev"),
                workshop: "dev".to_owned(),
                agent: AgentKind::Copilot,
                credentials: vec![Credential {
                    env: "COPILOT_GITHUB_TOKEN".to_owned(),
                    keyring: keyring("copilot"),
                }],
                timeout_secs: 45 * 60,
                agent_args: Vec::new(),
                transcript_dir: Some("/project/logs".to_owned()),
                instructions: None,
            },
            review: Side {
                project: PathBuf::from("~/blind/review"),
                workshop: "review".to_owned(),
                agent: AgentKind::Opencode,
                credentials: vec![Credential {
                    env: "OPENAI_API_KEY".to_owned(),
                    keyring: keyring("openai"),
                }],
                timeout_secs: 30 * 60,
                agent_args: Vec::new(),
                transcript_dir: None,
                instructions: None,
            },
            policy: LoopPolicy::default(),
            sanitizer: SanitizerConfig::default(),
            limits: Limits::default(),
            programs: Programs::default(),
        }
    }
}

impl Persona {
    fn validate(&self, what: &str) -> Result<()> {
        let name_ok = !self.name.trim().is_empty()
            && self.name.len() <= 100
            && !self
                .name
                .chars()
                .any(|c| c.is_control() || "<>\"".contains(c));
        if !name_ok {
            return Err(Error::Config(format!(
                "invalid {what} name `{}`",
                self.name
            )));
        }
        let email_ok = self.email.len() <= 200
            && self.email.split_once('@').is_some_and(|(user, host)| {
                !user.is_empty() && !host.is_empty() && !host.contains('@')
            })
            && !self
                .email
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "<>\"".contains(c));
        if !email_ok {
            return Err(Error::Config(format!(
                "invalid {what} email `{}`",
                self.email
            )));
        }
        Ok(())
    }
}

impl Side {
    fn validate(&self, what: &str) -> Result<()> {
        let mut chars = self.workshop.chars();
        let name_ok = self.workshop.len() <= 63
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if !name_ok {
            return Err(Error::Config(format!(
                "invalid {what} workshop name `{}`",
                self.workshop
            )));
        }
        for cred in &self.credentials {
            let mut chars = cred.env.chars();
            let ok = chars
                .next()
                .is_some_and(|c| c.is_ascii_uppercase() || c == '_')
                && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !ok {
                return Err(Error::Config(format!(
                    "invalid credential variable `{}` in {what}",
                    cred.env
                )));
            }
        }
        if self.timeout_secs == 0 {
            return Err(Error::Config(format!(
                "{what}.timeout_secs must be positive"
            )));
        }
        if let Some(dir) = &self.transcript_dir
            && (!dir.starts_with('/') || dir.contains(char::is_whitespace))
        {
            return Err(Error::Config(format!(
                "{what}.transcript_dir must be an absolute path without spaces"
            )));
        }
        Ok(())
    }
}

/// A single git ref component: `[a-z0-9][a-z0-9._-]*`, not ending in
/// `.lock` or `.`, without `..`.
fn valid_ref_component(s: &str) -> bool {
    let mut chars = s.chars();
    s.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
        && !s.contains("..")
        && !s.ends_with(".lock")
        && !s.ends_with('.')
}

/// Lexically removes `.` and `..` components.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Config {
        let mut cfg = Config::example();
        cfg.resolve_paths(Path::new("/etc"), Some(Path::new("/home/me")))
            .expect("resolves");
        cfg
    }

    #[test]
    fn example_round_trips_and_validates() {
        let cfg = example();
        cfg.validate().expect("example is valid");
        assert_eq!(cfg.state_dir, PathBuf::from("/home/me/blind/orch/state"));
        assert_eq!(cfg.branch_prefix(), "alex");
        let json = serde_json::to_string_pretty(&Config::example()).expect("serializes");
        let back: Config = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, Config::example());
    }

    #[test]
    fn shipped_example_file_is_valid() {
        let mut cfg: Config =
            serde_json::from_str(include_str!("../examples/config.json")).expect("parses");
        cfg.resolve_paths(Path::new("/x"), Some(Path::new("/home/me")))
            .expect("resolves");
        cfg.validate().expect("valid");
    }

    #[test]
    fn relative_paths_follow_the_config_file() {
        let mut cfg = Config::example();
        cfg.state_dir = PathBuf::from("../state");
        cfg.resolve_paths(Path::new("/srv/orch/conf"), None)
            .expect_err("~ needs HOME");
        cfg.dev.project = PathBuf::from("/d");
        cfg.review.project = PathBuf::from("/r");
        cfg.tickets_dir = PathBuf::from("/t");
        cfg.trusted_clone = PathBuf::from("/c");
        cfg.pin_manifest = PathBuf::from("/m");
        cfg.resolve_paths(Path::new("/srv/orch/conf"), None)
            .expect("absolute");
        assert_eq!(cfg.state_dir, PathBuf::from("/srv/orch/state"));
    }

    #[test]
    fn isolation_rules() {
        let mut cfg = example();
        cfg.state_dir = cfg.dev.project.join("state");
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.review.project = cfg.dev.project.join("sub");
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.reviewer.name = "alex".to_owned();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_bad_values() {
        let mut cfg = example();
        cfg.implementer.email = "Alex <a@x>".to_owned();
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.dev.workshop = "Dev".to_owned();
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.review.credentials[0].env = "openai-key".to_owned();
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.branch_prefix = Some("a..b".to_owned());
        assert!(cfg.validate().is_err());

        let mut cfg = example();
        cfg.base_ref = "--upload-pack=x".to_owned();
        assert!(cfg.validate().is_err());

        assert!(serde_json::from_str::<Config>(r#"{"unknown": 1}"#).is_err());
    }

    #[test]
    fn credential_names_cover_both_sides() {
        assert_eq!(
            example().credential_names(),
            ["COPILOT_GITHUB_TOKEN", "OPENAI_API_KEY"]
        );
    }
}
