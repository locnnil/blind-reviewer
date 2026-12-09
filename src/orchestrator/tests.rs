//! Whole-loop tests. `workshop` is faked: each project's `src/` is a real
//! git repository standing in for `/project/src`, and the agents are scripts
//! that commit and answer in the real Copilot/OpenCode output formats. The
//! trusted clone and every git operation in it are real.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::json;

use super::*;
use crate::exec::fake::FakeRunner;
use crate::git::testutil::{TempDir, git, upstream};
use crate::review::ThreadStatus;
use crate::ticket::MarkdownDir;

/// One agent turn: gets the prompt and the workshop's `/project/src`.
type Script = Box<dyn FnOnce(&str, &Path) -> String + Send>;

/// A failure injected into the next matching workshop action.
#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The CLI process times out (orchestrator side).
    Timeout,
    /// The action exits with this status.
    Exit(i32),
    /// The action runs normally (lets a later fault hit a later call).
    Pass,
}

#[derive(Default)]
struct Shared {
    dev: VecDeque<Script>,
    review: VecDeque<Script>,
    faults: Vec<(&'static str, &'static str, Fault)>,
    calls: Vec<CommandSpec>,
}

/// Upstream, trusted clone, two Workshop projects and a ticket.
struct World {
    _root: TempDir,
    cfg: Config,
    base: String,
    shared: Arc<Mutex<Shared>>,
}

impl World {
    fn new() -> Self {
        let root = TempDir::new("loop");
        let r = root.0.clone();
        let up = r.join("up");
        std::fs::create_dir_all(&up).expect("mkdir");
        let base = upstream(&up);
        let up = up.to_string_lossy().into_owned();
        git(&r, &["clone", "-q", &up, "trusted"]);
        for side in ["dev", "review"] {
            let defs = r.join(side).join(".workshop");
            std::fs::create_dir_all(&defs).expect("mkdir");
            std::fs::write(defs.join(format!("{side}.yaml")), format!("name: {side}\n"))
                .expect("write");
            git(&r.join(side), &["clone", "-q", &up, "src"]);
        }
        std::fs::create_dir_all(r.join("tickets")).expect("mkdir");
        std::fs::write(
            r.join("tickets/ABC-1.md"),
            "# ABC-1: Greet the user\n\nAdd hello.txt with a greeting.\n",
        )
        .expect("write");

        let mut cfg = Config::example();
        cfg.state_dir = r.join("orch/state");
        cfg.tickets_dir = r.join("tickets");
        cfg.trusted_clone = r.join("trusted");
        cfg.pin_manifest = r.join("orch/definitions.sha256");
        cfg.dev.project = r.join("dev");
        cfg.review.project = r.join("review");
        cfg.validate().expect("valid config");
        Self {
            _root: root,
            cfg,
            base,
            shared: Arc::default(),
        }
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().expect("lock")
    }

    fn dev(&self, f: impl FnOnce(&str, &Path) -> String + Send + 'static) {
        self.shared().dev.push_back(Box::new(f));
    }

    fn review(&self, f: impl FnOnce(&str, &Path) -> String + Send + 'static) {
        self.shared().review.push_back(Box::new(f));
    }

    fn fault(&self, side: &'static str, action: &'static str, fault: Fault) {
        self.shared().faults.push((side, action, fault));
    }

    /// Workshop calls of `action`, in order.
    fn calls(&self, action: &str) -> Vec<CommandSpec> {
        self.shared()
            .calls
            .iter()
            .filter(|c| {
                c.args
                    .iter()
                    .position(|a| a == "--")
                    .and_then(|i| c.args.get(i + 1))
                    .is_some_and(|a| a == action)
            })
            .cloned()
            .collect()
    }

    fn scripts_left(&self) -> (usize, usize) {
        let sh = self.shared();
        (sh.dev.len(), sh.review.len())
    }

    /// The workshop of every `stop`, in order.
    fn stops(&self) -> Vec<&'static str> {
        self.calls("stop")
            .iter()
            .map(|c| {
                if Path::new(&c.args[2]) == self.cfg.dev.project {
                    "dev"
                } else {
                    "review"
                }
            })
            .collect()
    }

    fn runner(&self) -> FakeRunner {
        let shared = Arc::clone(&self.shared);
        let dev = self.cfg.dev.project.clone();
        FakeRunner::new(move |spec| match spec.program.as_str() {
            "workshop" => Some(fake_workshop(spec, &dev, &shared)),
            "secret-tool" => {
                let secret = if spec.args.iter().any(|a| a == "copilot") {
                    "gh-token\n"
                } else {
                    "sk-review\n"
                };
                Some(Ok(output(0, secret)))
            }
            _ => None,
        })
    }

    async fn orchestrator<'r>(&self, runner: &'r FakeRunner) -> Orchestrator<'r, FakeRunner> {
        let orch = Orchestrator::new(self.cfg.clone(), runner)
            .expect("orchestrator")
            .quiet(true);
        orch.pin().await.expect("pin");
        orch
    }

    fn tickets(&self) -> MarkdownDir {
        MarkdownDir::new(&self.cfg.tickets_dir)
    }

    fn src(&self, side: &str) -> PathBuf {
        let project = if side == "dev" {
            &self.cfg.dev.project
        } else {
            &self.cfg.review.project
        };
        project.join("src")
    }
}

fn output(status: i32, stdout: impl Into<Vec<u8>>) -> Output {
    Output {
        status: Some(status),
        stdout: stdout.into(),
        stderr: Vec::new(),
    }
}

/// Git as the workshop would run it (no access to the host's config).
fn run_git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    Output {
        status: out.status.code(),
        stdout: out.stdout,
        stderr: out.stderr,
    }
}

/// `workshop run|exec|restore -p <project> -I [--env N]... --timeout <T> <name> -- ...`
/// with the actions of `examples/dev.yaml` and `examples/review.yaml`.
fn fake_workshop(spec: &CommandSpec, dev: &Path, shared: &Mutex<Shared>) -> Result<Output> {
    let mut sh = shared.lock().expect("lock");
    sh.calls.push(spec.clone());
    let a = &spec.args;
    assert_eq!(a.get(1).map(String::as_str), Some("-p"), "{a:?}");
    let project = PathBuf::from(&a[2]);
    let side = if project == dev { "dev" } else { "review" };
    let src = project.join("src");
    if a[0] != "run" {
        return Ok(output(0, ""));
    }
    let sep = a.iter().position(|x| x == "--").expect("-- separator");
    let action = a[sep + 1].as_str();
    let args: Vec<&str> = a[sep + 2..].iter().map(String::as_str).collect();
    if let Some(i) = sh
        .faults
        .iter()
        .position(|(s, act, _)| *s == side && *act == action)
    {
        let (_, _, fault) = sh.faults.remove(i);
        match fault {
            Fault::Timeout => {
                return Err(Error::Timeout {
                    command: spec.display(),
                    after: spec.timeout.unwrap_or_default(),
                });
            }
            Fault::Exit(code) => {
                return Ok(Output {
                    status: Some(code),
                    stdout: Vec::new(),
                    stderr: b"injected failure".to_vec(),
                });
            }
            Fault::Pass => {}
        }
    }
    match action {
        "stop" => Ok(output(0, "")),
        "start" => Ok(run_git(
            &src,
            &["checkout", "-q", "-f", "-B", args[0], args[1]],
        )),
        "status" => Ok(run_git(&src, &["status", "--short"])),
        "export-patches" => Ok(run_git(
            &src,
            &[
                "-c",
                "diff.context=3",
                "-c",
                "format.mboxrd=false",
                "-c",
                "i18n.logOutputEncoding=UTF-8",
                "format-patch",
                "--stdout",
                "--binary",
                "--default-prefix",
                "--no-ext-diff",
                "--no-textconv",
                "--no-encode-email-headers",
                "--no-signature",
                "--no-cover-letter",
                "--no-base",
                "--no-attach",
                "--no-thread",
                "--no-notes",
                "--no-add-header",
                "--no-to",
                "--no-cc",
                "--no-from",
                "--subject-prefix=PATCH",
                "--no-signoff",
                &format!("{}..HEAD", args[0]),
            ],
        )),
        "import-bundle" => {
            let bundle = project.join("in.bundle");
            std::fs::write(&bundle, &spec.stdin)?;
            let bundle = bundle.to_string_lossy();
            let branch = args[0];
            // dev continues on the branch; review gets it as origin/<branch>.
            let (refspec, start) = if side == "dev" {
                (branch.to_owned(), "FETCH_HEAD".to_owned())
            } else {
                (
                    format!("+{branch}:refs/remotes/origin/{branch}"),
                    format!("origin/{branch}"),
                )
            };
            let fetched = run_git(&src, &["fetch", "-q", &bundle, &refspec]);
            if !fetched.success() {
                return Ok(fetched);
            }
            Ok(run_git(
                &src,
                &["checkout", "-q", "-f", "-B", branch, &start],
            ))
        }
        "implement" | "review" => {
            let script = if side == "dev" {
                sh.dev.pop_front()
            } else {
                sh.review.pop_front()
            };
            drop(sh);
            let script = script.unwrap_or_else(|| panic!("no scripted {side} turn left"));
            let prompt = String::from_utf8_lossy(&spec.stdin).into_owned();
            Ok(output(0, script(&prompt, &src)))
        }
        other => panic!("unexpected action `{other}`"),
    }
}

/// Copilot `--output-format json`: a progress message, then the answer.
fn copilot(answer: &str) -> String {
    [
        json!({"type": "session.start", "data": {"sessionId": "ignored"}}),
        json!({"type": "user.message", "data": {"content": "the prompt"}}),
        json!({"type": "assistant.message", "data": {"content": "Let me look.", "messageId": "m1", "apiCallId": "a1"}}),
        json!({"type": "assistant.message", "data": {"content": answer, "messageId": "m2", "apiCallId": "a2"}}),
    ]
    .iter()
    .map(|v| format!("{v}\n"))
    .collect()
}

/// OpenCode `run --format json` in session `ses_review`.
fn opencode(answer: &str) -> String {
    [
        json!({"type": "step_start", "sessionID": "ses_review", "part": {}}),
        json!({"type": "text", "sessionID": "ses_review", "part": {"type": "text", "text": answer}}),
        json!({"type": "step_finish", "sessionID": "ses_review", "part": {}}),
    ]
    .iter()
    .map(|v| format!("{v}\n"))
    .collect()
}

fn commit(src: &Path, file: &str, content: &str, message: &str) {
    std::fs::write(src.join(file), content).expect("write");
    git(src, &["add", "-A"]);
    git(src, &["commit", "-q", "-m", message]);
}

const CHANGES: &str = r#"{"verdict":"request_changes","summary":"Close, but greet the world.","comments":[
    {"path":"hello.txt","line":1,"severity":"blocking","body":"Say hello to the world."},
    {"path":"hello.txt","line":1,"severity":"nit","body":"Capitalize it?"}]}"#;

const APPROVE_C1: &str = r#"{"verdict":"approve","threads":[{"id":"c1","status":"resolved"}]}"#;

/// Round 1 implementer turn: one commit, plain answer.
fn implement_hello(_: &str, src: &Path) -> String {
    commit(src, "hello.txt", "hello\n", "Add a greeting");
    copilot("Adds hello.txt.")
}

#[tokio::test]
async fn two_rounds_end_in_approval() {
    let w = World::new();
    let base = w.base.clone();
    w.dev(|prompt, src| {
        assert!(prompt.contains("Greet the user"), "{prompt}");
        assert!(prompt.contains("Work on branch alex/abc-1"), "{prompt}");
        commit(
            src,
            "hello.txt",
            "hello\n",
            "Add a greeting\n\nCo-authored-by: Copilot <copilot@github.com>",
        );
        commit(src, "AGENTS.md", "notes\n", "Add notes");
        copilot("Adds hello.txt with a greeting.")
    });
    w.review(move |prompt, src| {
        assert!(
            prompt.contains("Adds hello.txt with a greeting."),
            "{prompt}"
        );
        assert!(prompt.contains("alex/abc-1"), "{prompt}");
        let log = git(
            src,
            &["log", "--format=%an|%s|%b", &format!("{base}..HEAD")],
        );
        assert_eq!(log, "Alex|Add a greeting|");
        opencode(&format!("Two things.\n\n{CHANGES}"))
    });
    w.dev(|prompt, src| {
        assert!(prompt.contains("c1 (blocking) hello.txt:1"), "{prompt}");
        assert!(prompt.contains("Say hello to the world."), "{prompt}");
        assert!(prompt.contains("c2 (nit)"), "{prompt}");
        assert!(!src.join("AGENTS.md").exists(), "dev got the sanitized branch");
        commit(src, "hello.txt", "hello world\n", "Greet the world");
        copilot(
            r#"Done. {"replies":[{"id":"c1","status":"fixed","note":"Great catch! It greets the world now."},
            {"id":"c2","status":"wontfix","note":"Lowercase matches the other files."}]}"#,
        )
    });
    w.review(|prompt, src| {
        assert!(
            prompt.contains("Alex: fixed: It greets the world now."),
            "{prompt}"
        );
        assert!(!prompt.contains("Great catch"), "{prompt}");
        assert!(prompt.contains("Greet the world"), "range-diff: {prompt}");
        let hello = std::fs::read_to_string(src.join("hello.txt")).expect("read");
        assert_eq!(hello, "hello world\n");
        opencode(APPROVE_C1)
    });
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    assert!(summary.escalated.is_empty());
    assert_eq!(w.scripts_left(), (0, 0));
    assert_eq!(w.stops(), ["dev", "review"], "once, before the first step");
    let again = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(again.skipped, ["ABC-1"]);
    assert_eq!(w.stops().len(), 2, "nothing to do, nothing stopped");

    let st = orch.store().load("ABC-1").expect("load").expect("state");
    assert_eq!(st.step, Step::Done);
    assert_eq!(st.round, 2);
    assert_eq!(st.description, "Adds hello.txt with a greeting.");
    assert_eq!(st.summary, "", "a new review replaces the old summary");
    assert_eq!(st.threads[0].status, ThreadStatus::Resolved);
    assert_eq!(
        st.threads[1].status,
        ThreadStatus::Open,
        "nits may stay open"
    );
    assert_eq!(st.verdicts.len(), 2);

    // The trusted clone holds both versions, made by Alex, minus AGENTS.md
    // and the trailer; both workshops hold the same commits.
    let trusted = &w.cfg.trusted_clone;
    let v2 = git(trusted, &["rev-parse", "refs/tags/abc-1-v2"]);
    git(trusted, &["rev-parse", "refs/tags/abc-1-v1"]);
    assert_eq!(git(trusted, &["rev-parse", "refs/heads/alex/abc-1"]), v2);
    assert_eq!(
        git(
            trusted,
            &["log", "--format=%an %cn|%B", &format!("{}..{v2}", w.base)]
        ),
        "Alex Alex|Greet the world\n\nAlex Alex|Add a greeting"
    );
    assert_eq!(
        git(trusted, &["diff", "--name-only", &w.base, &v2]),
        "hello.txt"
    );
    assert_eq!(git(&w.src("dev"), &["rev-parse", "HEAD"]), v2);
    assert_eq!(git(&w.src("review"), &["rev-parse", "HEAD"]), v2);
    assert_eq!(
        git(&w.src("review"), &["rev-parse", "origin/alex/abc-1"]),
        v2,
        "the review prompt says the MR is at origin/<branch>"
    );

    // Sessions, transcripts and credentials.
    let implement = w.calls("implement");
    let session = format!("--session-id={}", st.implementer_session);
    assert_eq!(implement.len(), 2);
    assert!(implement.iter().all(|c| c.args.contains(&session)));
    assert!(
        implement[0]
            .args
            .contains(&"--share=/project/logs/abc-1-r1-1.md".to_owned())
    );
    let gh = [("COPILOT_GITHUB_TOKEN".to_owned(), "gh-token".to_owned())];
    assert!(implement.iter().all(|c| c.env == gh));
    assert!(
        implement[0]
            .args
            .windows(2)
            .any(|p| p == ["--env", "COPILOT_GITHUB_TOKEN"])
    );
    let review = w.calls("review");
    assert!(!review[0].args.contains(&"--session".to_owned()));
    assert!(
        review[1]
            .args
            .windows(2)
            .any(|p| p == ["--session", "ses_review"])
    );
    let openai = [("OPENAI_API_KEY".to_owned(), "sk-review".to_owned())];
    assert!(review.iter().all(|c| c.env == openai));
    for call in &w.shared().calls {
        assert!(
            !call
                .args
                .iter()
                .any(|a| a.contains("gh-token") || a.contains("sk-review"))
        );
        for name in ["COPILOT_GITHUB_TOKEN", "OPENAI_API_KEY"] {
            assert!(call.env_remove.iter().any(|n| n == name), "{name} scrubbed");
        }
    }
    let log = std::fs::read_to_string(orch.store().dir("ABC-1").join("log.txt")).expect("log");
    assert!(log.contains("dropped paths: AGENTS.md"), "{log}");
}

#[tokio::test]
async fn telltales_go_back_as_a_ci_failure() {
    let w = World::new();
    w.dev(|_, src| {
        commit(
            src,
            "hello.txt",
            "hello\n# drafted with Copilot\n",
            "Add a greeting",
        );
        copilot("Adds hello.txt.")
    });
    w.dev(|prompt, src| {
        assert!(prompt.contains("CI failed on alex/abc-1"), "{prompt}");
        assert!(prompt.contains("hello.txt:2"), "{prompt}");
        std::fs::write(src.join("hello.txt"), "hello\n").expect("write");
        git(src, &["commit", "-q", "-a", "--amend", "--no-edit"]);
        copilot("Reworded it.")
    });
    w.review(|_, src| {
        assert_eq!(
            std::fs::read_to_string(src.join("hello.txt")).expect("read"),
            "hello\n"
        );
        opencode(r#"{"verdict":"approve","summary":"Fine."}"#)
    });
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), Some("ABC-1")).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    let st = orch.store().load("ABC-1").expect("load").expect("state");
    assert_eq!(
        st.description, "Adds hello.txt.",
        "follow-ups don't replace it"
    );
    assert_eq!(w.scripts_left(), (0, 0));
}

#[tokio::test]
async fn binary_content_is_checked_before_it_crosses() {
    let w = World::new();
    w.dev(|_, src| {
        std::fs::write(src.join("logo.bin"), b"\x00\x01\xffMade with Copilot\x00").expect("write");
        // Text the implementer's own git config marks as binary is no
        // hiding place either.
        std::fs::create_dir_all(src.join(".git/info")).expect("mkdir");
        std::fs::write(src.join(".git/info/attributes"), "notes.txt binary\n").expect("write");
        commit(src, "notes.txt", "drafted by an LLM\n", "Add a logo");
        copilot("Adds the logo.")
    });
    w.dev(|prompt, src| {
        assert!(
            prompt.contains("logo.bin (binary content): banned word \"Copilot\""),
            "{prompt}"
        );
        assert!(
            prompt.contains("notes.txt (binary content): banned word \"LLM\""),
            "{prompt}"
        );
        std::fs::write(src.join("logo.bin"), b"\x00\x01\xffMade by hand\x00").expect("write");
        std::fs::write(src.join("notes.txt"), "drafted by hand\n").expect("write");
        git(src, &["commit", "-q", "-a", "--amend", "--no-edit"]);
        copilot("Fixed.")
    });
    w.review(|_, src| {
        assert_eq!(
            std::fs::read(src.join("logo.bin")).expect("read"),
            b"\x00\x01\xffMade by hand\x00"
        );
        opencode(r#"{"verdict":"approve"}"#)
    });
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    let st = orch.store().load("ABC-1").expect("load").expect("state");
    assert_eq!(st.retries.lint, 1);
    assert_eq!(w.scripts_left(), (0, 0));
}

#[tokio::test]
async fn missing_and_uncommitted_work_is_asked_for() {
    let w = World::new();
    w.dev(|_, _| copilot("Done."));
    w.dev(|prompt, src| {
        assert!(prompt.contains("I don't see any commits"), "{prompt}");
        std::fs::write(src.join("hello.txt"), "hello\n").expect("write");
        copilot("Committed.")
    });
    w.dev(|prompt, src| {
        assert!(prompt.contains("?? hello.txt"), "{prompt}");
        git(src, &["add", "hello.txt"]);
        git(src, &["commit", "-q", "-m", "Add a greeting"]);
        copilot("Now it is.")
    });
    w.review(|_, _| opencode(r#"{"verdict":"approve"}"#));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    assert_eq!(w.scripts_left(), (0, 0));
}

#[tokio::test]
async fn approval_with_open_blockers_escalates_then_reopens() {
    let w = World::new();
    w.dev(implement_hello);
    w.review(|_, _| opencode(CHANGES));
    w.dev(|_, src| {
        commit(src, "hello.txt", "hello world\n", "Greet the world");
        copilot(r#"{"replies":[{"id":"c1","status":"fixed"}]}"#)
    });
    w.review(|_, _| opencode(r#"{"verdict":"approve"}"#));
    w.review(|prompt, _| {
        assert!(
            prompt.contains("blocking comments are still open: c1"),
            "{prompt}"
        );
        opencode(r#"{"verdict":"approve"}"#)
    });
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.escalated.len(), 1);
    assert!(
        summary.escalated[0]
            .1
            .contains("Sam approved with blocking comments still open: c1"),
        "{summary:?}"
    );

    let again = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        again.skipped,
        ["ABC-1"],
        "escalated tickets wait for reopen"
    );

    let resume = orch.reopen("ABC-1").expect("reopen");
    assert_eq!(
        resume,
        Step::Mismatch {
            open: vec!["c1".to_owned()]
        }
    );
    w.review(|_, _| opencode(APPROVE_C1));
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    let review = w.calls("review");
    assert_eq!(review.len(), 4);
    assert!(
        review[3]
            .args
            .windows(2)
            .any(|p| p == ["--session", "ses_review"])
    );
}

#[tokio::test]
async fn agent_timeouts_escalate_and_resume_at_the_same_step() {
    let w = World::new();
    w.fault("dev", "implement", Fault::Timeout);
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "the implementer did not finish within 2700s".to_owned()
        )]
    );
    assert_eq!(
        w.stops(),
        ["dev", "review", "dev"],
        "the timed-out agent is stopped"
    );
    let log = std::fs::read_to_string(orch.store().dir("ABC-1").join("log.txt")).expect("log");
    assert!(log.contains("r1 dev: stopped the timed-out agent"), "{log}");
    assert_eq!(orch.reopen("ABC-1").expect("reopen"), Step::Implement);
    w.dev(implement_hello);
    w.review(|_, _| opencode(r#"{"verdict":"approve"}"#));
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
}

#[tokio::test]
async fn in_workshop_timeouts_escalate_too() {
    let mut w = World::new();
    w.cfg.review.timeout_secs = 0;
    w.dev(implement_hello);
    w.fault("review", "review", Fault::Exit(124));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "the reviewer did not finish within 0s".to_owned()
        )]
    );
    assert_eq!(w.stops(), ["dev", "review", "review"]);
}

#[tokio::test]
async fn a_failed_stop_after_a_timeout_aborts_and_keeps_the_escalation() {
    let w = World::new();
    w.fault("dev", "implement", Fault::Timeout);
    w.fault("dev", "stop", Fault::Pass);
    w.fault("dev", "stop", Fault::Exit(1));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let err = orch.run(&w.tickets(), None).await.unwrap_err();
    assert!(matches!(err, Error::Command { .. }), "{err}");
    let st = orch.store().load("ABC-1").expect("load").expect("state");
    assert_eq!(st.step, Step::Escalated);
    assert_eq!(w.stops(), ["dev", "review", "dev"]);
}

#[tokio::test]
async fn no_work_starts_while_an_old_agent_may_still_run() {
    let w = World::new();
    w.fault("review", "stop", Fault::Exit(1));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let err = orch.run(&w.tickets(), None).await.unwrap_err();
    assert!(matches!(err, Error::Command { .. }), "{err}");
    assert_eq!(w.stops(), ["dev", "review"]);
    assert!(w.calls("start").is_empty());
    assert!(orch.store().load("ABC-1").expect("load").is_none());
}

#[tokio::test]
async fn infrastructure_errors_abort_and_the_next_run_resumes() {
    let w = World::new();
    w.dev(implement_hello);
    w.fault("review", "import-bundle", Fault::Exit(1));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let err = orch.run(&w.tickets(), None).await.unwrap_err();
    assert!(matches!(err, Error::Command { .. }), "{err}");
    let st = orch.store().load("ABC-1").expect("load").expect("state");
    assert_eq!(st.step, Step::Relay);

    w.review(|_, _| opencode(r#"{"verdict":"approve"}"#));
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.done, ["ABC-1"]);
    assert_eq!(
        w.calls("implement").len(),
        1,
        "the implementer is not asked again"
    );
}

#[tokio::test]
async fn saved_agent_output_is_reused_after_a_crash() {
    let w = World::new();
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let ticket = Ticket {
        id: "ABC-1".to_owned(),
        title: "Greet the user".to_owned(),
        description: String::new(),
    };
    let mut st = TicketState::new(&ticket, "alex", w.base.clone(), "u-1".to_owned());
    let prompt = "Please do it.".to_owned();
    let key = format!("dev-r1-{:016x}", fnv1a(prompt.as_bytes()));
    orch.store()
        .write_artifact(
            "ABC-1",
            "001-dev-r1.out.jsonl",
            copilot("From before.").as_bytes(),
        )
        .expect("artifact");
    st.pending = Some(Pending {
        key,
        output: "001-dev-r1.out.jsonl".to_owned(),
    });
    let out = orch
        .agent(&mut st, Which::Dev, prompt)
        .await
        .expect("agent")
        .expect("output");
    assert_eq!(out.final_text(), "From before.");
    assert!(w.calls("implement").is_empty());
    assert_eq!(st.calls, 0);
}

#[tokio::test]
async fn declined_comments_the_reviewer_insists_on_escalate() {
    let w = World::new();
    w.dev(implement_hello);
    w.review(|_, _| opencode(CHANGES));
    w.dev(|_, _| {
        copilot(r#"{"replies":[{"id":"c1","status":"wontfix","note":"Out of scope."},{"id":"c2","status":"wontfix"}]}"#)
    });
    w.review(|prompt, _| {
        assert!(prompt.contains("Alex: won't fix: Out of scope."), "{prompt}");
        opencode(
            r#"{"verdict":"request_changes","comments":[{"id":"c1","body":"It is in scope: the ticket says world."}]}"#,
        )
    });
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "Alex declined c1 and Sam insists".to_owned()
        )]
    );
    assert_eq!(orch.reopen("ABC-1").expect("reopen"), Step::Address);
}

#[tokio::test]
async fn an_address_round_without_changes_escalates() {
    let w = World::new();
    w.dev(implement_hello);
    w.review(|_, _| opencode(CHANGES));
    w.dev(|_, _| copilot(r#"{"replies":[{"id":"c1","status":"fixed"}]}"#));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "round 2 produced an empty diff while blocking comments are open".to_owned()
        )]
    );
}

#[tokio::test]
async fn the_round_limit_escalates_and_reopen_grants_one_more() {
    let mut w = World::new();
    w.cfg.policy.max_rounds = 1;
    w.dev(implement_hello);
    w.review(|_, _| opencode(CHANGES));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "no approval after 1 review rounds".to_owned()
        )]
    );
    assert_eq!(orch.reopen("ABC-1").expect("reopen"), Step::Address);
    w.dev(|_, src| {
        commit(src, "hello.txt", "hello world\n", "Greet the world");
        copilot(r#"{"replies":[{"id":"c1","status":"fixed"}]}"#)
    });
    w.review(|_, _| opencode(CHANGES));
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(summary.escalated.len(), 1, "one extra round only");
}

#[tokio::test]
async fn unreadable_reviews_are_asked_again_then_escalate() {
    let w = World::new();
    w.dev(implement_hello);
    w.review(|_, _| opencode("Looks good to me!"));
    w.review(|prompt, _| {
        assert!(
            prompt.contains("didn't end with the review JSON"),
            "{prompt}"
        );
        opencode("Approved.")
    });
    w.review(|_, _| opencode("Still prose."));
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    let summary = orch.run(&w.tickets(), None).await.expect("runs");
    assert_eq!(
        summary.escalated,
        [(
            "ABC-1".to_owned(),
            "the reviewer's answer could not be read as a review".to_owned()
        )]
    );
}

#[tokio::test]
async fn changed_definitions_stop_everything() {
    let w = World::new();
    let runner = w.runner();
    let orch = w.orchestrator(&runner).await;
    std::fs::write(
        w.cfg.dev.project.join(".workshop/dev.yaml"),
        "name: dev\n# edited\n",
    )
    .expect("write");
    let err = orch.run(&w.tickets(), None).await.unwrap_err();
    assert!(matches!(err, Error::DefinitionsChanged(_)), "{err}");
    assert!(w.shared().calls.is_empty(), "nothing ran in a workshop");
}

#[test]
fn fit_respects_char_boundaries() {
    let p = "é".repeat(100);
    let out = fit(p, 51);
    assert!(out.len() <= 51);
    assert!(out.ends_with("[truncated]"));
    assert_eq!(fit("short".to_owned(), 51), "short");
}
