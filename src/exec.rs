//! Process execution abstraction. Every interaction with git, `workshop` and
//! `secret-tool` goes through [`Runner`] so the loop can be tested without
//! them.

use std::fmt;
use std::future::Future;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::error::{Error, Result};

/// Default cap on captured stdout (agent output and patch series).
pub const DEFAULT_MAX_STDOUT: usize = 256 << 20;

/// Cap on captured stderr; the rest is drained and discarded.
const MAX_STDERR: usize = 1 << 20;

/// A process invocation: program, arguments, stdin bytes and limits.
#[derive(Clone, Default)]
pub struct CommandSpec {
    /// Executable name or path.
    pub program: String,
    /// Arguments; never put secrets here.
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Extra environment variables. Values are never logged.
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment.
    pub env_remove: Vec<String>,
    /// Bytes piped to stdin.
    pub stdin: Vec<u8>,
    /// Kill the process after this long.
    pub timeout: Option<Duration>,
    /// Fail when stdout exceeds this many bytes ([`DEFAULT_MAX_STDOUT`] if unset).
    pub max_stdout: Option<usize>,
}

impl CommandSpec {
    /// Starts a spec for `program` with `args`.
    pub fn new<I, S>(program: &str, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            program: program.to_owned(),
            args: args.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Sets the bytes piped to stdin.
    pub fn with_stdin(mut self, stdin: impl Into<Vec<u8>>) -> Self {
        self.stdin = stdin.into();
        self
    }

    /// Sets the time limit.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the stdout limit.
    pub fn with_max_stdout(mut self, limit: usize) -> Self {
        self.max_stdout = Some(limit);
        self
    }

    /// Sets the working directory.
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Adds an environment variable.
    pub fn with_env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Removes variables from the inherited environment.
    pub fn without_env<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.env_remove.extend(names.into_iter().map(Into::into));
        self
    }

    /// Human-readable command line without stdin or environment values.
    pub fn display(&self) -> String {
        let mut s = self.program.clone();
        for a in &self.args {
            s.push(' ');
            s.push_str(a);
        }
        s
    }
}

impl fmt::Debug for CommandSpec {
    // Hand-written so environment values (credentials) never reach logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env_names: Vec<&str> = self.env.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("CommandSpec")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &env_names)
            .field("env_remove", &self.env_remove)
            .field("stdin_len", &self.stdin.len())
            .field("timeout", &self.timeout)
            .field("max_stdout", &self.max_stdout)
            .finish()
    }
}

/// Captured result of a process.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// Exit code; `None` when killed by a signal.
    pub status: Option<i32>,
    /// Captured stdout.
    pub stdout: Vec<u8>,
    /// Captured stderr (truncated to 1 MiB).
    pub stderr: Vec<u8>,
}

impl Output {
    /// True when the process exited with code 0.
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    /// Stdout decoded lossily as UTF-8.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Stderr decoded lossily, trimmed and truncated for error messages.
    pub fn stderr_excerpt(&self) -> String {
        String::from_utf8_lossy(&self.stderr)
            .trim()
            .chars()
            .take(2000)
            .collect()
    }
}

/// Something that can run a [`CommandSpec`].
pub trait Runner: Send + Sync {
    /// Runs the command to completion, capturing output. A non-zero exit is
    /// *not* an error at this level.
    fn run(&self, spec: &CommandSpec) -> impl Future<Output = Result<Output>> + Send;
}

/// Converts a non-zero exit into [`Error::Command`].
pub fn check(spec: &CommandSpec, out: Output) -> Result<Output> {
    if out.success() {
        return Ok(out);
    }
    Err(Error::Command {
        command: spec.display(),
        code: out
            .status
            .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
        stderr: out.stderr_excerpt(),
    })
}

/// Runs a command and converts a non-zero exit into [`Error::Command`].
pub async fn run_checked<R: Runner>(runner: &R, spec: &CommandSpec) -> Result<Output> {
    let out = runner.run(spec).await?;
    check(spec, out)
}

/// Real process runner backed by `tokio::process`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessRunner;

impl Runner for ProcessRunner {
    async fn run(&self, spec: &CommandSpec) -> Result<Output> {
        let mut cmd = Command::new(&spec.program);
        cmd.args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for name in &spec.env_remove {
            cmd.env_remove(name);
        }
        cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
        if let Some(cwd) = &spec.cwd {
            cmd.current_dir(cwd);
        }
        let mut child = cmd.spawn().map_err(|source| Error::Spawn {
            program: spec.program.clone(),
            source,
        })?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let max_stdout = spec.max_stdout.unwrap_or(DEFAULT_MAX_STDOUT);

        // Feed stdin and drain both pipes concurrently so large payloads
        // cannot deadlock.
        let write = async {
            if let Some(mut stdin) = stdin {
                match stdin.write_all(&spec.stdin).await {
                    Ok(()) => {}
                    // The child may legitimately exit without reading everything.
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => {}
                    Err(e) => return Err(Error::Io(e)),
                }
                // Dropping `stdin` here closes the pipe so the child sees EOF.
            }
            Ok(())
        };
        let work = async {
            let (written, out, err) =
                tokio::join!(write, drain(stdout, max_stdout), drain(stderr, MAX_STDERR));
            written?;
            let (stdout, overflow) = out?;
            let (stderr, _) = err?;
            if overflow {
                return Err(Error::OutputTooLarge {
                    command: spec.display(),
                    limit: max_stdout,
                });
            }
            let status = child.wait().await?;
            Ok::<_, Error>(Output {
                status: status.code(),
                stdout,
                stderr,
            })
        };

        match spec.timeout {
            // Dropping the future on timeout kills the child (`kill_on_drop`).
            Some(limit) => tokio::time::timeout(limit, work)
                .await
                .map_err(|_| Error::Timeout {
                    command: spec.display(),
                    after: limit,
                })?,
            None => work.await,
        }
    }
}

/// Reads a pipe to EOF, keeping at most `cap` bytes. Returns the bytes and
/// whether anything was discarded.
async fn drain<R: AsyncRead + Unpin>(pipe: Option<R>, cap: usize) -> Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut overflow = false;
    let Some(mut pipe) = pipe else {
        return Ok((buf, overflow));
    };
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let room = cap.saturating_sub(buf.len());
        if n > room {
            overflow = true;
        }
        buf.extend_from_slice(&chunk[..n.min(room)]);
    }
    Ok((buf, overflow))
}

#[cfg(test)]
pub(crate) mod fake {
    //! Test runner that lets a closure intercept commands.

    use super::*;

    type Handler = dyn Fn(&CommandSpec) -> Option<Result<Output>> + Send + Sync;

    /// Intercepts commands via `handler`; falls back to real processes when
    /// the handler returns `None`.
    pub struct FakeRunner {
        handler: Box<Handler>,
    }

    impl FakeRunner {
        pub fn new(
            handler: impl Fn(&CommandSpec) -> Option<Result<Output>> + Send + Sync + 'static,
        ) -> Self {
            Self {
                handler: Box::new(handler),
            }
        }
    }

    impl Runner for FakeRunner {
        async fn run(&self, spec: &CommandSpec) -> Result<Output> {
            match (self.handler)(spec) {
                Some(r) => r,
                None => ProcessRunner.run(spec).await,
            }
        }
    }

    /// Successful output carrying `stdout`.
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Option<Result<Output>> {
        Some(Ok(Output {
            status: Some(0),
            stdout: stdout.into(),
            stderr: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipes_stdin_to_stdout() {
        let spec = CommandSpec::new("cat", Vec::<String>::new()).with_stdin(vec![b'x'; 1 << 20]);
        let out = run_checked(&ProcessRunner, &spec).await.expect("cat runs");
        assert_eq!(out.stdout.len(), 1 << 20);
    }

    #[tokio::test]
    async fn nonzero_exit_is_reported() {
        let spec = CommandSpec::new("sh", ["-c", "echo boom >&2; exit 3"]);
        let err = run_checked(&ProcessRunner, &spec).await.unwrap_err();
        assert!(
            matches!(err, Error::Command { ref code, ref stderr, .. } if code == "3" && stderr == "boom")
        );
    }

    #[tokio::test]
    async fn timeout_kills() {
        let spec = CommandSpec::new("sleep", ["5"]).with_timeout(Duration::from_millis(50));
        let err = ProcessRunner.run(&spec).await.unwrap_err();
        assert!(matches!(err, Error::Timeout { .. }));
    }

    #[tokio::test]
    async fn stdout_cap_is_enforced() {
        let mut spec = CommandSpec::new("head", ["-c", "5000", "/dev/zero"]);
        spec.max_stdout = Some(1000);
        let err = ProcessRunner.run(&spec).await.unwrap_err();
        assert!(matches!(err, Error::OutputTooLarge { limit: 1000, .. }));
    }

    #[tokio::test]
    async fn env_is_set_and_removed() {
        let spec = CommandSpec::new("sh", ["-c", "printf '%s|%s' \"$A\" \"${HOME-unset}\""])
            .with_env("A", "1")
            .without_env(["HOME"]);
        let out = run_checked(&ProcessRunner, &spec).await.expect("sh runs");
        assert_eq!(out.stdout_text(), "1|unset");
    }

    #[test]
    fn debug_redacts_env_values() {
        let spec = CommandSpec::new("x", ["y"]).with_env("TOKEN", "s3cret");
        let shown = format!("{spec:?}");
        assert!(shown.contains("TOKEN"));
        assert!(!shown.contains("s3cret"));
    }
}
