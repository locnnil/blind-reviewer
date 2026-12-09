//! Error type shared by every orchestrator module.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// Convenient result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong while driving the loop.
///
/// Situations the operator has to judge (an agent that keeps leaking, a
/// reviewer that insists, too many rounds) are *escalations*, not errors; they
/// are recorded in the ticket state instead.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Filesystem or pipe failure.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// Malformed JSON in state, config or agent output.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// The process could not be started.
    #[error("failed to start `{program}`: {source}")]
    Spawn {
        /// Program that failed to start.
        program: String,
        /// Underlying OS error.
        source: io::Error,
    },

    /// The process ran but exited unsuccessfully.
    #[error("`{command}` exited with {code}: {stderr}")]
    Command {
        /// Program plus arguments (never stdin or environment values).
        command: String,
        /// Exit code, or `signal` when killed.
        code: String,
        /// Truncated stderr.
        stderr: String,
    },

    /// The process exceeded its time budget and was killed.
    #[error("`{command}` timed out after {after:?}")]
    Timeout {
        /// Program plus arguments.
        command: String,
        /// Configured limit.
        after: Duration,
    },

    /// The process wrote more to stdout than the configured cap.
    #[error("`{command}` wrote more than {limit} bytes to stdout")]
    OutputTooLarge {
        /// Program plus arguments.
        command: String,
        /// Configured cap in bytes.
        limit: usize,
    },

    /// A credential variable required for an agent call is not available.
    #[error("credential `{0}` is not available (not in the keyring or the environment)")]
    MissingEnv(String),

    /// Invalid or missing configuration.
    #[error("configuration error: {0}")]
    Config(String),

    /// Invalid ticket file.
    #[error("ticket error: {0}")]
    Ticket(String),

    /// A patch series could not be parsed or is unsafe to apply.
    #[error("sanitizer error: {0}")]
    Sanitize(String),

    /// An agent reported a failure (for example bad credentials).
    #[error("agent error: {0}")]
    Agent(String),

    /// Inconsistent repository state in the trusted clone.
    #[error("git error: {0}")]
    Git(String),

    /// Workshop definition files differ from the pinned hashes.
    #[error("workshop definitions changed since they were pinned: {0}")]
    DefinitionsChanged(String),

    /// Another orchestrator process holds the lock.
    #[error("another orchestrator is running (lock file {0})")]
    Locked(PathBuf),

    /// A path that must exist does not.
    #[error("missing path: {0}")]
    MissingPath(PathBuf),
}
