//! Per-ticket state (`<state_dir>/<slug>/state.json`), artifacts, the
//! per-ticket log and the run lock.
//!
//! The state is saved after every step, and agent outputs are saved before
//! they are processed, so a crash resumes in the middle of the loop without
//! repeating finished agent calls.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::review::{Thread, Verdict};
use crate::ticket::Ticket;
use crate::util::{fnv1a, slug, unix_now, write_atomic};

/// Current state file format.
pub const STATE_VERSION: u32 = 1;

/// Name of the state file inside a ticket directory.
const STATE_FILE: &str = "state.json";

/// Name of the per-ticket log.
const LOG_FILE: &str = "log.txt";

/// What happens next for a ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Step {
    /// Create the branch at the base in the dev workshop.
    Start,
    /// First implementation.
    Implement,
    /// Address the latest review.
    Address,
    /// Ask again for replies that were missing or unreadable.
    Replies,
    /// Send the banned-words report back.
    Lint {
        /// CI-style report.
        report: String,
    },
    /// Ask to commit uncommitted changes.
    Commit {
        /// `git status --short` output.
        status: String,
    },
    /// Ask for commits when the branch has none.
    NoCommits,
    /// Export, sanitize, rebuild and deliver the branch.
    Relay,
    /// Review the delivered version.
    Review,
    /// The reviewer approved with blocking threads open.
    Mismatch {
        /// Open blocking thread ids.
        open: Vec<String>,
    },
    /// The reviewer's JSON could not be read.
    Reformat {
        /// What was wrong.
        problem: String,
    },
    /// Approved; waiting for the operator to merge.
    Done,
    /// Stopped for the operator (see [`TicketState::escalation`]).
    Escalated,
}

impl Step {
    /// Short name for logs and `status`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Implement => "implement",
            Self::Address => "address",
            Self::Replies => "replies",
            Self::Lint { .. } => "lint",
            Self::Commit { .. } => "commit",
            Self::NoCommits => "no-commits",
            Self::Relay => "relay",
            Self::Review => "review",
            Self::Mismatch { .. } => "mismatch",
            Self::Reformat { .. } => "reformat",
            Self::Done => "done",
            Self::Escalated => "escalated",
        }
    }

    /// True for `Done` and `Escalated`.
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Done | Self::Escalated)
    }
}

/// A version of the branch delivered to both workshops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// Round that produced it.
    pub round: u32,
    /// Head commit in the trusted clone.
    pub head: String,
    /// Tag in the trusted clone, e.g. `abc-123-v2`.
    pub tag: String,
}

/// Follow-ups already spent in the current round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Retries {
    /// Banned-words reports.
    pub lint: u32,
    /// Requests for the implementer's reply JSON.
    pub replies: u32,
    /// Requests to resend unreadable review JSON.
    pub reformat: u32,
    /// Approval mismatches sent back.
    pub mismatch: u32,
    /// Uncommitted-changes nudges.
    pub commit: u32,
    /// No-commits nudges.
    pub no_commits: u32,
}

/// One review outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictRecord {
    /// Round of the review.
    pub round: u32,
    /// The verdict.
    pub verdict: Verdict,
    /// Blocking threads open after the review.
    pub open_blocking: Vec<String>,
    /// Unix time.
    pub at: u64,
}

/// Why the loop stopped and where it continues after `reopen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Escalation {
    /// Explanation for the operator.
    pub reason: String,
    /// Step to resume at.
    pub resume: Step,
    /// Unix time.
    pub at: u64,
}

/// An agent output saved before it was processed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// Side, round and prompt hash of the call.
    pub key: String,
    /// Artifact holding the raw output.
    pub output: String,
}

/// Everything the loop knows about one ticket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketState {
    /// File format version.
    pub version: u32,
    /// Ticket id.
    pub ticket: String,
    /// Ticket title.
    pub title: String,
    /// Directory and tag prefix (`abc-123`).
    pub slug: String,
    /// Branch, e.g. `alex/abc-123`.
    pub branch: String,
    /// MR number shown to both sides.
    pub mr: u32,
    /// Upstream base commit, pinned when the ticket starts.
    pub base: String,
    /// Current round (1-based).
    pub round: u32,
    /// Next step.
    pub step: Step,
    /// Implementer session id (chosen by the orchestrator).
    pub implementer_session: String,
    /// Reviewer session id (reported by the agent).
    pub reviewer_session: Option<String>,
    /// Sanitized MR description.
    pub description: String,
    /// Sanitized summary of the latest review.
    pub summary: String,
    /// Latest version delivered to both workshops.
    pub delivered: Option<Version>,
    /// Version the reviewer last reviewed.
    pub reviewed: Option<Version>,
    /// Review threads.
    pub threads: Vec<Thread>,
    /// Next thread number.
    pub next_comment: u32,
    /// Review history.
    pub verdicts: Vec<VerdictRecord>,
    /// Follow-ups spent this round.
    pub retries: Retries,
    /// Rounds granted beyond `loop.max_rounds` by `reopen`.
    pub extra_rounds: u32,
    /// The fresh-session final review already happened.
    pub fresh_review_done: bool,
    /// Agent calls so far (numbers artifacts).
    pub calls: u32,
    /// Set while `step` is `Escalated`.
    pub escalation: Option<Escalation>,
    /// Agent output awaiting processing.
    pub pending: Option<Pending>,
    /// Unix time of creation.
    pub created_at: u64,
    /// Unix time of the last save.
    pub updated_at: u64,
}

impl TicketState {
    /// Fresh state for `ticket`.
    pub fn new(ticket: &Ticket, branch_prefix: &str, base: String, session: String) -> Self {
        let slug = slug(&ticket.id);
        let now = unix_now();
        Self {
            version: STATE_VERSION,
            ticket: ticket.id.clone(),
            title: ticket.title.clone(),
            branch: format!("{branch_prefix}/{slug}"),
            mr: mr_number(&ticket.id),
            slug,
            base,
            round: 1,
            step: Step::Start,
            implementer_session: session,
            reviewer_session: None,
            description: String::new(),
            summary: String::new(),
            delivered: None,
            reviewed: None,
            threads: Vec::new(),
            next_comment: 1,
            verdicts: Vec::new(),
            retries: Retries::default(),
            extra_rounds: 0,
            fresh_review_done: false,
            calls: 0,
            escalation: None,
            pending: None,
            created_at: now,
            updated_at: now,
        }
    }

    /// Stops the loop for the operator; `reopen` continues at `resume`.
    pub fn escalate(&mut self, reason: impl Into<String>, resume: Step) {
        self.escalation = Some(Escalation {
            reason: reason.into(),
            resume,
            at: unix_now(),
        });
        self.step = Step::Escalated;
    }

    /// Moves to the next round.
    pub fn next_round(&mut self) {
        self.round += 1;
        self.retries = Retries::default();
    }

    /// The last round allowed before escalating.
    pub fn round_limit(&self, max_rounds: u32) -> u32 {
        max_rounds.saturating_add(self.extra_rounds)
    }

    /// Resumes an escalated ticket: clears the escalation, resets this
    /// round's follow-ups and reopen counters, and grants one more round
    /// when the round limit was the problem. Returns the step it resumes at.
    pub fn reopen(&mut self, max_rounds: u32) -> Result<Step> {
        if self.step != Step::Escalated {
            return Err(Error::Config(format!(
                "ticket {} is not escalated (it is at `{}`)",
                self.ticket,
                self.step.label()
            )));
        }
        let resume = self.escalation.take().map_or(Step::Relay, |e| e.resume);
        self.step = resume.clone();
        self.retries = Retries::default();
        for thread in &mut self.threads {
            thread.reopens = 0;
            thread.last_reopened = None;
        }
        if self.round > self.round_limit(max_rounds) {
            self.extra_rounds = self.round - max_rounds;
        }
        Ok(resume)
    }
}

/// MR number derived from the ticket id (100..=999).
pub fn mr_number(id: &str) -> u32 {
    // The remainder is below 900, so the conversion cannot fail.
    100 + u32::try_from(fnv1a(id.as_bytes()) % 900).unwrap_or(0)
}

/// Ticket directories under the state directory.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Store rooted at `root` (created on first save).
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
    }

    /// Directory of a ticket.
    pub fn dir(&self, ticket_id: &str) -> PathBuf {
        self.root.join(slug(ticket_id))
    }

    /// Loads a ticket's state, if it has one.
    pub fn load(&self, ticket_id: &str) -> Result<Option<TicketState>> {
        let path = self.dir(ticket_id).join(STATE_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let state: TicketState = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        if state.version != STATE_VERSION {
            return Err(Error::Config(format!(
                "{}: unsupported state version {}",
                path.display(),
                state.version
            )));
        }
        if state.ticket != ticket_id {
            return Err(Error::Config(format!(
                "{} belongs to ticket {}, not {ticket_id}",
                path.display(),
                state.ticket
            )));
        }
        Ok(Some(state))
    }

    /// Saves a ticket's state atomically.
    pub fn save(&self, state: &mut TicketState) -> Result<()> {
        state.updated_at = unix_now();
        let mut json = serde_json::to_vec_pretty(state)?;
        json.push(b'\n');
        write_atomic(&self.dir(&state.ticket).join(STATE_FILE), &json)
    }

    /// Every saved state, sorted by ticket id.
    pub fn all(&self) -> Result<Vec<TicketState>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut states = Vec::new();
        for entry in entries {
            let path = entry?.path().join(STATE_FILE);
            match fs::read_to_string(&path) {
                Ok(text) => states.push(
                    serde_json::from_str::<TicketState>(&text)
                        .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?,
                ),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        states.sort_by(|a, b| crate::ticket::natural_cmp(&a.ticket, &b.ticket));
        Ok(states)
    }

    /// Writes an artifact (prompt, raw output, patch) for a ticket.
    pub fn write_artifact(&self, ticket_id: &str, name: &str, data: &[u8]) -> Result<PathBuf> {
        let path = self.artifact_path(ticket_id, name)?;
        write_atomic(&path, data)?;
        Ok(path)
    }

    /// Reads an artifact back.
    pub fn read_artifact(&self, ticket_id: &str, name: &str) -> Result<Vec<u8>> {
        Ok(fs::read(self.artifact_path(ticket_id, name)?)?)
    }

    fn artifact_path(&self, ticket_id: &str, name: &str) -> Result<PathBuf> {
        let safe = !name.is_empty()
            && name != STATE_FILE
            && name != LOG_FILE
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !safe {
            return Err(Error::Config(format!("invalid artifact name `{name}`")));
        }
        Ok(self.dir(ticket_id).join(name))
    }

    /// Appends a timestamped line to the ticket's log.
    pub fn log(&self, ticket_id: &str, line: &str) -> Result<()> {
        let dir = self.dir(ticket_id);
        fs::create_dir_all(&dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(LOG_FILE))?;
        for (n, part) in line.lines().enumerate() {
            if n == 0 {
                writeln!(file, "{} {part}", unix_now())?;
            } else {
                writeln!(file, "    {part}")?;
            }
        }
        Ok(())
    }
}

/// Exclusive lock on the state directory, released on drop.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
}

impl Lock {
    /// Takes the lock, clearing it when the holder is gone.
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        fs::create_dir_all(state_dir)?;
        let path = state_dir.join("orchestrator.lock");
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    writeln!(file, "{}", std::process::id())?;
                    file.sync_all()?;
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    if holder_alive(&path) {
                        return Err(Error::Locked(path));
                    }
                    match fs::remove_file(&path) {
                        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                        _ => {}
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(Error::Locked(path))
    }
}

/// True when the PID in the lock file is running, or the file is too new
/// to have its PID written yet.
fn holder_alive(path: &Path) -> bool {
    let pid = fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    match pid {
        Some(pid) => Path::new(&format!("/proc/{pid}")).exists(),
        None => File::open(path)
            .and_then(|f| f.metadata())
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age < Duration::from_secs(10)),
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Nothing useful can be done if this fails; a stale lock is
        // detected by the next run.
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TempDir;
    use crate::review::{Post, Severity, ThreadStatus};

    fn ticket() -> Ticket {
        Ticket {
            id: "ABC-123".into(),
            title: "Add retries".into(),
            description: String::new(),
        }
    }

    fn state() -> TicketState {
        TicketState::new(&ticket(), "alex", "a".repeat(40), "s-1".into())
    }

    #[test]
    fn new_state_derives_names() {
        let st = state();
        assert_eq!(st.slug, "abc-123");
        assert_eq!(st.branch, "alex/abc-123");
        assert!((100..1000).contains(&st.mr));
        assert_eq!(st.mr, mr_number("ABC-123"));
        assert_eq!(st.step, Step::Start);
    }

    #[test]
    fn save_load_round_trip() {
        let tmp = TempDir::new("state");
        let store = Store::new(&tmp.0);
        assert!(store.load("ABC-123").expect("loads").is_none());
        let mut st = state();
        st.step = Step::Lint {
            report: "  a:1: x".into(),
        };
        st.threads.push(Thread {
            id: "c1".into(),
            path: Some("a.rs".into()),
            line: Some(3),
            severity: Severity::Blocking,
            status: ThreadStatus::Open,
            reopens: 0,
            last_reopened: None,
            posts: vec![Post {
                author: crate::review::Author::Reviewer,
                round: 1,
                reply: None,
                body: "x".into(),
            }],
        });
        st.verdicts.push(VerdictRecord {
            round: 1,
            verdict: Verdict::RequestChanges,
            open_blocking: vec!["c1".into()],
            at: 1,
        });
        store.save(&mut st).expect("saves");
        let back = store.load("ABC-123").expect("loads").expect("exists");
        assert_eq!(back, st);
        assert_eq!(store.all().expect("lists"), vec![st]);
        assert!(store.load("abc-123").is_err(), "slug collision is detected");
    }

    #[test]
    fn artifacts_and_log() {
        let tmp = TempDir::new("artifacts");
        let store = Store::new(&tmp.0);
        store
            .write_artifact("T-1", "001-dev-r1.prompt.md", b"hi")
            .expect("writes");
        assert_eq!(
            store
                .read_artifact("T-1", "001-dev-r1.prompt.md")
                .expect("reads"),
            b"hi"
        );
        for bad in ["state.json", "../x", ".hidden", "a/b", ""] {
            assert!(store.write_artifact("T-1", bad, b"x").is_err(), "{bad}");
        }
        store.log("T-1", "one\ntwo").expect("logs");
        let log = fs::read_to_string(store.dir("T-1").join(LOG_FILE)).expect("log");
        assert!(log.ends_with(" one\n    two\n"));
    }

    #[test]
    fn escalate_and_reopen() {
        let mut st = state();
        assert!(st.reopen(5).is_err());
        st.round = 6;
        st.retries.lint = 2;
        st.escalate("no approval after 5 rounds", Step::Address);
        assert_eq!(st.step, Step::Escalated);
        assert_eq!(st.reopen(5).expect("reopens"), Step::Address);
        assert_eq!(st.step, Step::Address);
        assert!(st.escalation.is_none());
        assert_eq!(st.retries, Retries::default());
        assert_eq!(st.round_limit(5), 6);
    }

    #[test]
    fn lock_is_exclusive_and_released() {
        let tmp = TempDir::new("lock");
        let lock = Lock::acquire(&tmp.0).expect("first");
        assert!(matches!(Lock::acquire(&tmp.0), Err(Error::Locked(_))));
        drop(lock);
        let _again = Lock::acquire(&tmp.0).expect("released");
    }

    #[test]
    fn stale_lock_is_cleared() {
        let tmp = TempDir::new("stale");
        // PIDs are below 2^22 on Linux, so this one cannot be running.
        fs::write(tmp.0.join("orchestrator.lock"), "999999999\n").expect("write");
        let _lock = Lock::acquire(&tmp.0).expect("stale lock is replaced");
    }

    #[test]
    fn step_json_shape() {
        let json = serde_json::to_string(&Step::Mismatch {
            open: vec!["c1".into()],
        })
        .expect("serializes");
        assert_eq!(json, r#"{"kind":"mismatch","open":["c1"]}"#);
        let back: Step = serde_json::from_str(r#"{"kind":"relay"}"#).expect("parses");
        assert_eq!(back, Step::Relay);
    }
}
