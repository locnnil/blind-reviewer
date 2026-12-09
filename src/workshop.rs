//! Thin wrapper over the `workshop` CLI: `run` for definition actions,
//! `exec` for setup commands and `restore`.
//!
//! Payloads (prompts, bundles, files) travel on stdin and results on stdout.
//! Credentials are passed by name with `--env NAME`, their values only
//! through the CLI's own environment, so they never appear in arguments.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::Result;
use crate::exec::{CommandSpec, Output, Runner, check};

/// Extra time the CLI gets beyond the in-workshop `--timeout`, so the
/// workshop side stops the command before the orchestrator kills the CLI.
const TIMEOUT_GRACE: Duration = Duration::from_secs(60);

/// Per-call options.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    /// Bytes piped to the command.
    pub stdin: &'a [u8],
    /// Variables passed into the workshop (`--env NAME`), with values.
    pub env: &'a [(String, String)],
    /// Time budget inside the workshop.
    pub timeout: Duration,
    /// Cap on captured stdout.
    pub max_stdout: usize,
}

impl<'a> Call<'a> {
    /// A call with no stdin and no credentials.
    pub fn new(timeout: Duration, max_stdout: usize) -> Self {
        Self {
            stdin: &[],
            env: &[],
            timeout,
            max_stdout,
        }
    }

    /// Sets stdin.
    pub fn stdin(mut self, stdin: &'a [u8]) -> Self {
        self.stdin = stdin;
        self
    }

    /// Sets the credentials passed into the workshop.
    pub fn env(mut self, env: &'a [(String, String)]) -> Self {
        self.env = env;
        self
    }
}

/// One workshop in one Workshop project.
#[derive(Debug)]
pub struct Workshop<'r, R> {
    runner: &'r R,
    program: String,
    project: PathBuf,
    name: String,
    scrub: Vec<String>,
}

impl<'r, R: Runner> Workshop<'r, R> {
    /// Wraps workshop `name` in `project`. `scrub` lists variables
    /// (every credential of both sides) removed from the CLI's environment
    /// unless a call passes them explicitly.
    pub fn new(runner: &'r R, program: &str, project: &Path, name: &str, scrub: &[&str]) -> Self {
        Self {
            runner,
            program: program.to_owned(),
            project: project.to_path_buf(),
            name: name.to_owned(),
            scrub: scrub.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// Workshop name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Command for `workshop <sub> -p <project> -I [--env NAME]... --timeout Ns <name> -- <rest>`.
    /// `-I` forces non-interactive mode, so the CLI never allocates a
    /// terminal even if the orchestrator itself runs on one.
    fn spec(&self, sub: &str, rest: &[&str], call: &Call<'_>) -> CommandSpec {
        let project = self.project.to_string_lossy();
        let timeout = format!("{}s", call.timeout.as_secs().max(1));
        let mut args: Vec<&str> = vec![sub, "-p", &project, "-I"];
        for (name, _) in call.env {
            args.extend(["--env", name.as_str()]);
        }
        args.extend(["--timeout", &timeout, &self.name, "--"]);
        args.extend_from_slice(rest);
        let mut spec = CommandSpec::new(&self.program, args)
            .with_stdin(call.stdin)
            .with_timeout(call.timeout + TIMEOUT_GRACE)
            .without_env(self.scrub.iter().map(String::as_str));
        spec.max_stdout = Some(call.max_stdout);
        for (name, value) in call.env {
            spec = spec.with_env(name, value);
        }
        spec
    }

    /// Runs a definition action; a non-zero exit is returned, not raised.
    pub async fn run_raw(&self, action: &str, args: &[String], call: Call<'_>) -> Result<Output> {
        let mut rest = vec![action];
        rest.extend(args.iter().map(String::as_str));
        let spec = self.spec("run", &rest, &call);
        self.runner.run(&spec).await
    }

    /// Runs a definition action and fails on a non-zero exit.
    pub async fn run(&self, action: &str, args: &[String], call: Call<'_>) -> Result<Output> {
        let mut rest = vec![action];
        rest.extend(args.iter().map(String::as_str));
        let spec = self.spec("run", &rest, &call);
        let out = self.runner.run(&spec).await?;
        check(&spec, out)
    }

    /// Runs an arbitrary command inside the workshop (setup only).
    pub async fn exec(&self, command: &[&str], call: Call<'_>) -> Result<Output> {
        let spec = self.spec("exec", command, &call);
        let out = self.runner.run(&spec).await?;
        check(&spec, out)
    }

    /// `workshop restore`: back to the state of the last launch or refresh.
    pub async fn restore(&self, timeout: Duration) -> Result<()> {
        let project = self.project.to_string_lossy();
        let spec = CommandSpec::new(&self.program, ["restore", "-p", &project, &self.name])
            .with_timeout(timeout)
            .without_env(self.scrub.iter().map(String::as_str));
        let out = self.runner.run(&spec).await?;
        check(&spec, out).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::exec::fake::{FakeRunner, ok};

    fn recorder() -> (FakeRunner, Arc<Mutex<Vec<CommandSpec>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let runner = FakeRunner::new(move |spec| {
            log.lock().expect("lock").push(spec.clone());
            ok("out")
        });
        (runner, seen)
    }

    #[tokio::test]
    async fn run_passes_credentials_by_name_only() {
        let (runner, seen) = recorder();
        let ws = Workshop::new(
            &runner,
            "workshop",
            Path::new("/p/dev"),
            "dev",
            &["TOKEN", "OTHER"],
        );
        let env = [("TOKEN".to_owned(), "s3cret".to_owned())];
        let out = ws
            .run(
                "implement",
                &["--session-id=x".to_owned()],
                Call::new(Duration::from_secs(90), 10)
                    .stdin(b"prompt")
                    .env(&env),
            )
            .await
            .expect("runs");
        assert_eq!(out.stdout, b"out");
        let spec = seen.lock().expect("lock")[0].clone();
        assert_eq!(
            spec.args,
            [
                "run",
                "-p",
                "/p/dev",
                "-I",
                "--env",
                "TOKEN",
                "--timeout",
                "90s",
                "dev",
                "--",
                "implement",
                "--session-id=x"
            ]
        );
        assert!(!spec.args.iter().any(|a| a.contains("s3cret")));
        assert_eq!(spec.env, [("TOKEN".to_owned(), "s3cret".to_owned())]);
        assert_eq!(spec.env_remove, ["TOKEN", "OTHER"]);
        assert_eq!(spec.stdin, b"prompt");
        assert_eq!(spec.max_stdout, Some(10));
        assert_eq!(spec.timeout, Some(Duration::from_secs(150)));
    }

    #[tokio::test]
    async fn exec_and_restore() {
        let (runner, seen) = recorder();
        let ws = Workshop::new(&runner, "wk", Path::new("/p/r"), "review", &[]);
        ws.exec(&["sh", "-c", "true"], Call::new(Duration::from_secs(5), 10))
            .await
            .expect("exec");
        ws.restore(Duration::from_secs(5)).await.expect("restore");
        let seen = seen.lock().expect("lock");
        assert_eq!(
            seen[0].args,
            [
                "exec",
                "-p",
                "/p/r",
                "-I",
                "--timeout",
                "5s",
                "review",
                "--",
                "sh",
                "-c",
                "true"
            ]
        );
        assert_eq!(seen[1].args, ["restore", "-p", "/p/r", "review"]);
    }

    #[tokio::test]
    async fn failures_are_errors_unless_raw() {
        let runner = FakeRunner::new(|_| {
            Some(Ok(Output {
                status: Some(3),
                stdout: b"partial".to_vec(),
                stderr: b"boom".to_vec(),
            }))
        });
        let ws = Workshop::new(&runner, "workshop", Path::new("/p"), "dev", &[]);
        let call = Call::new(Duration::from_secs(5), 10);
        assert!(ws.run("status", &[], call).await.is_err());
        let raw = ws.run_raw("status", &[], call).await.expect("raw");
        assert_eq!(raw.status, Some(3));
    }
}
