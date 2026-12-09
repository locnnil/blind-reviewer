//! The loop driver: whose turn it is, what crosses between the workshops,
//! and when to stop for the operator.
//!
//! Each ticket advances one [`Step`] at a time and the state is saved after
//! every step, so a crash or a Ctrl-C resumes where it stopped.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::agent::AgentOutput;
use crate::config::{Config, Side};
use crate::error::{Error, Result};
use crate::exec::{CommandSpec, Output, Runner};
use crate::git::TrustedClone;
use crate::patch;
use crate::pin;
use crate::prompt::{self, ReviewRequest, ReviewUpdate};
use crate::review::{self, Replies, Review, Verdict};
use crate::sanitize::{CleanCommit, Finding, Policy};
use crate::setup;
use crate::state::{Pending, Step, Store, TicketState, VerdictRecord, Version};
use crate::ticket::{Ticket, TicketSource};
use crate::util::{fnv1a, truncate_chars, unix_now, uuid_v4};
use crate::workshop::{Call, Workshop};

/// Time allowed for hashing the definitions.
const PIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Time allowed for one keyring lookup.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(30);

/// Cap on outputs of small actions (`status`, `start`, `import-bundle`,
/// `stop`).
const SMALL_OUTPUT: usize = 1 << 20;

/// Which workshop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Which {
    Dev,
    Review,
}

impl Which {
    fn name(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Review => "review",
        }
    }

    fn role(self) -> &'static str {
        match self {
            Self::Dev => "the implementer",
            Self::Review => "the reviewer",
        }
    }
}

/// How a ticket's run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Approved; ready for the operator to merge.
    Done,
    /// Stopped for the operator, with the reason.
    Escalated(String),
}

/// Result of a `run` over the ticket queue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSummary {
    /// Tickets approved in this run.
    pub done: Vec<String>,
    /// Tickets escalated in this run, with reasons.
    pub escalated: Vec<(String, String)>,
    /// Tickets skipped because they were already finished.
    pub skipped: Vec<String>,
}

/// The orchestrator.
pub struct Orchestrator<'r, R> {
    cfg: Config,
    runner: &'r R,
    policy: Policy,
    store: Store,
    dev: Workshop<'r, R>,
    review: Workshop<'r, R>,
    projects: Vec<PathBuf>,
    scrub: Vec<String>,
    quiet: bool,
}

impl<'r, R: Runner> Orchestrator<'r, R> {
    /// Builds an orchestrator from a validated configuration.
    pub fn new(cfg: Config, runner: &'r R) -> Result<Self> {
        let policy = Policy::new(&cfg.sanitizer)?;
        let scrub: Vec<String> = cfg
            .credential_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let names: Vec<&str> = scrub.iter().map(String::as_str).collect();
        let program = &cfg.programs.workshop;
        let dev = Workshop::new(runner, program, &cfg.dev.project, &cfg.dev.workshop, &names);
        let review = Workshop::new(
            runner,
            program,
            &cfg.review.project,
            &cfg.review.workshop,
            &names,
        );
        Ok(Self {
            store: Store::new(&cfg.state_dir),
            projects: vec![cfg.dev.project.clone(), cfg.review.project.clone()],
            policy,
            dev,
            review,
            scrub,
            runner,
            cfg,
            quiet: false,
        })
    }

    /// Stops progress lines on stderr (the per-ticket log is still written).
    pub fn quiet(mut self, quiet: bool) -> Self {
        self.quiet = quiet;
        self
    }

    /// The state store.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Hashes the current definitions into the pin manifest.
    pub async fn pin(&self) -> Result<pin::Manifest> {
        pin::pin(&self.cfg.pin_manifest, &self.projects, PIN_TIMEOUT).await
    }

    /// Fails unless the definitions match the pin manifest.
    pub async fn verify_pins(&self) -> Result<()> {
        pin::verify(&self.cfg.pin_manifest, &self.projects, PIN_TIMEOUT).await
    }

    /// Configures both workshops (after launch and after every restore).
    pub async fn setup(&self) -> Result<Vec<String>> {
        self.verify_pins().await?;
        setup::setup(
            &self.cfg,
            &self.dev,
            &self.review,
            self.cfg.limits.step_timeout(),
        )
        .await
    }

    /// Resumes an escalated ticket at the step recorded in its escalation.
    pub fn reopen(&self, ticket_id: &str) -> Result<Step> {
        let mut st = self
            .store
            .load(ticket_id)?
            .ok_or_else(|| Error::Ticket(format!("ticket {ticket_id} has no state")))?;
        let resume = st.reopen(self.cfg.policy.max_rounds)?;
        self.store.save(&mut st)?;
        self.store.log(
            &st.ticket,
            &format!("reopened by the operator at `{}`", resume.label()),
        )?;
        Ok(resume)
    }

    /// Works through the queue (or just `only`), one ticket at a time.
    /// Finished tickets are skipped; an escalation moves on to the next.
    pub async fn run(&self, source: &impl TicketSource, only: Option<&str>) -> Result<RunSummary> {
        self.trusted(None).check().await?;
        let tickets = source.list().await?;
        let selected: Vec<Ticket> = match only {
            Some(id) => {
                let found: Vec<Ticket> = tickets.into_iter().filter(|t| t.id == id).collect();
                if found.is_empty() {
                    return Err(Error::Ticket(format!("no ticket {id}")));
                }
                found
            }
            None => tickets,
        };
        let mut summary = RunSummary::default();
        let mut stopped = false;
        for ticket in &selected {
            if self
                .store
                .load(&ticket.id)?
                .is_some_and(|st| st.step.is_final())
            {
                summary.skipped.push(ticket.id.clone());
                continue;
            }
            if !stopped {
                // An earlier run may have died mid-call; nothing it started
                // may keep working on the tree.
                self.stop_agent(Which::Dev).await?;
                self.stop_agent(Which::Review).await?;
                stopped = true;
            }
            match self.run_ticket(ticket).await? {
                Outcome::Done => summary.done.push(ticket.id.clone()),
                Outcome::Escalated(reason) => summary.escalated.push((ticket.id.clone(), reason)),
            }
        }
        Ok(summary)
    }

    /// Drives one ticket until it is approved or escalated.
    pub async fn run_ticket(&self, ticket: &Ticket) -> Result<Outcome> {
        let mut st = match self.store.load(&ticket.id)? {
            Some(st) => st,
            None => self.start_ticket(ticket).await?,
        };
        while !st.step.is_final() {
            match st.step {
                Step::Start => self.step_start(&mut st).await?,
                Step::Implement
                | Step::Address
                | Step::Replies
                | Step::Lint { .. }
                | Step::Commit { .. }
                | Step::NoCommits => self.step_implement(ticket, &mut st).await?,
                Step::Relay => self.step_relay(&mut st).await?,
                Step::Review | Step::Mismatch { .. } | Step::Reformat { .. } => {
                    self.step_review(ticket, &mut st).await?;
                }
                Step::Done | Step::Escalated => {}
            }
            st.pending = None;
            self.store.save(&mut st)?;
            if let Some(esc) = &st.escalation {
                self.note(&st, &format!("escalated: {}", esc.reason))?;
            }
        }
        Ok(match st.escalation {
            Some(esc) => Outcome::Escalated(esc.reason),
            None => {
                self.note(&st, "approved; ready to merge")?;
                Outcome::Done
            }
        })
    }

    async fn start_ticket(&self, ticket: &Ticket) -> Result<TicketState> {
        let scratch = self.store.dir(&ticket.id);
        std::fs::create_dir_all(&scratch)?;
        let base = self
            .trusted(Some(scratch))
            .resolve_commit(&self.cfg.base_ref)
            .await?;
        if self.cfg.policy.restore_between_tickets {
            self.verify_pins().await?;
            self.dev.restore(self.cfg.limits.step_timeout()).await?;
            self.review.restore(self.cfg.limits.step_timeout()).await?;
            self.setup().await?;
        }
        let mut st = TicketState::new(ticket, &self.cfg.branch_prefix(), base, uuid_v4()?);
        self.store.save(&mut st)?;
        self.note(
            &st,
            &format!(
                "started on {} (MR !{}) at base {}",
                st.branch, st.mr, st.base
            ),
        )?;
        Ok(st)
    }

    // ----- steps -------------------------------------------------------

    async fn step_start(&self, st: &mut TicketState) -> Result<()> {
        self.action(
            Which::Dev,
            "start",
            &[st.branch.clone(), st.base.clone()],
            Call::new(self.cfg.limits.step_timeout(), SMALL_OUTPUT),
        )
        .await?;
        st.step = Step::Implement;
        Ok(())
    }

    async fn step_implement(&self, ticket: &Ticket, st: &mut TicketState) -> Result<()> {
        let reviewer = &self.cfg.reviewer.name;
        let open = review::open_ids(&st.threads);
        let prompt = match &st.step {
            Step::Implement => prompt::implement_initial(ticket, &st.branch),
            Step::Address => {
                let rendered = review::render_for_implementer(&st.threads, &st.summary, reviewer);
                prompt::implement_address(reviewer, &rendered, &st.branch, &open)
            }
            Step::Replies => prompt::implement_replies(&open),
            Step::Lint { report } => prompt::implement_lint(&st.branch, report),
            Step::Commit { status } => prompt::implement_commit(&st.branch, status),
            Step::NoCommits => prompt::implement_no_commits(&st.branch),
            other => {
                return Err(Error::Config(format!(
                    "step `{}` is not an implementer step",
                    other.label()
                )));
            }
        };
        let Some(out) = self.agent(st, Which::Dev, prompt).await? else {
            return Ok(());
        };
        let caps = self.policy.caps;
        if st.step == Step::Implement {
            st.description = self.policy.clean_prose(out.final_text(), caps.description);
        }
        let replies = (st.round > 1)
            .then(|| review::extract_json::<Replies>(&out.messages))
            .flatten();
        match replies {
            Some(replies) => {
                let unknown = review::apply_replies(&mut st.threads, &replies, st.round, |t| {
                    self.policy.clean_note(t, caps.note)
                });
                let ids: Vec<&str> = replies.replies.iter().map(|r| r.id.as_str()).collect();
                self.note(st, &format!("replies on {}", ids.join(", ")))?;
                if !unknown.is_empty() {
                    self.note(
                        st,
                        &format!("ignored replies to unknown ids {}", unknown.join(", ")),
                    )?;
                }
            }
            None if matches!(st.step, Step::Address | Step::Replies) => {
                if st.retries.replies < self.cfg.policy.format_retries {
                    st.retries.replies += 1;
                    self.note(st, "no readable replies; asking again")?;
                    st.step = Step::Replies;
                    return Ok(());
                }
                self.note(st, "no readable replies; continuing without them")?;
            }
            None => {}
        }
        st.step = Step::Relay;
        Ok(())
    }

    async fn step_relay(&self, st: &mut TicketState) -> Result<()> {
        let policy = self.cfg.policy;
        let limits = self.cfg.limits;
        let small = Call::new(limits.step_timeout(), SMALL_OUTPUT);

        if policy.check_dirty {
            let status = self
                .action(Which::Dev, "status", &[], small)
                .await?
                .stdout_text();
            let status = status.trim_end();
            if !status.trim().is_empty() {
                if st.retries.commit < policy.commit_retries {
                    st.retries.commit += 1;
                    self.note(st, "uncommitted changes; asking to commit")?;
                    st.step = Step::Commit {
                        status: truncate_chars(status, limits.max_status_chars),
                    };
                    return Ok(());
                }
                self.note(
                    st,
                    "uncommitted changes left behind; relaying the commits only",
                )?;
            }
        }

        let raw = self
            .action(
                Which::Dev,
                "export-patches",
                std::slice::from_ref(&st.base),
                Call::new(limits.step_timeout(), limits.max_patch_bytes),
            )
            .await?
            .stdout;
        let name = format!("r{}-{:03}.patch", st.round, st.calls);
        self.store.write_artifact(&st.ticket, &name, &raw)?;

        let series = match patch::parse(&raw) {
            Ok(series) => series,
            Err(e) => {
                st.escalate(
                    format!("the exported patches could not be read ({name}): {e}"),
                    Step::Relay,
                );
                return Ok(());
            }
        };
        if series.commits.is_empty() {
            if st.round == 1 && st.retries.no_commits < policy.commit_retries.max(1) {
                st.retries.no_commits += 1;
                self.note(st, "no commits yet; asking for them")?;
                st.step = Step::NoCommits;
            } else {
                st.escalate(
                    format!("{} has no commits on top of the base", st.branch),
                    Step::Relay,
                );
            }
            return Ok(());
        }

        let clean = self.policy.sanitize(&series);
        if !clean.dropped_paths.is_empty() {
            self.note(
                st,
                &format!("dropped paths: {}", clean.dropped_paths.join(", ")),
            )?;
        }
        if !clean.dropped_commits.is_empty() {
            self.note(
                st,
                &format!(
                    "dropped empty commits: {}",
                    clean.dropped_commits.join(" | ")
                ),
            )?;
        }
        if clean.stripped_lines > 0 {
            self.note(
                st,
                &format!("stripped {} message lines", clean.stripped_lines),
            )?;
        }
        if !clean.findings.is_empty() {
            return self.lint(st, &clean.findings);
        }
        if clean.commits.is_empty() {
            st.escalate(
                format!(
                    "every change touched files that never cross: {}",
                    clean.dropped_paths.join(", ")
                ),
                Step::Relay,
            );
            return Ok(());
        }

        let scratch = self.store.dir(&st.ticket);
        let git = self.trusted(Some(scratch));
        let head = match git
            .rebuild(&st.base, &clean.commits, &self.cfg.implementer)
            .await
        {
            Ok(head) => head,
            Err(Error::Git(msg)) => {
                st.escalate(
                    format!("the patches do not apply to the base: {msg}"),
                    Step::Relay,
                );
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        // Binary content only exists once the commits do; nothing has
        // crossed yet, as no ref points at them.
        let findings = self
            .scan_binaries(&git, &st.base, &head, &clean.commits)
            .await?;
        if !findings.is_empty() {
            return self.lint(st, &findings);
        }
        let tag = format!("{}-v{}", st.slug, st.round);
        git.set_ref(&format!("refs/heads/{}", st.branch), &head)
            .await?;
        git.set_ref(&format!("refs/tags/{tag}"), &head).await?;
        let bundle = git.bundle(&st.base, &st.branch).await?;
        let branch = std::slice::from_ref(&st.branch);
        let deliver = Call::new(limits.step_timeout(), SMALL_OUTPUT).stdin(&bundle);
        self.action(Which::Review, "import-bundle", branch, deliver)
            .await?;
        self.action(Which::Dev, "import-bundle", branch, deliver)
            .await?;
        self.note(
            st,
            &format!(
                "delivered {tag} ({} commit(s), head {})",
                clean.commits.len(),
                git.short(&head).await?
            ),
        )?;
        st.delivered = Some(Version {
            round: st.round,
            head: head.clone(),
            tag,
        });
        st.step = Step::Review;

        if let Some(prev) = &st.reviewed {
            let unchanged = git.tree_of(&prev.head).await? == git.tree_of(&head).await?;
            if unchanged && !all_declined(st) {
                st.escalate(
                    format!(
                        "round {} produced an empty diff while blocking comments are open",
                        st.round
                    ),
                    Step::Review,
                );
            }
        }
        Ok(())
    }

    /// Sends `findings` back as a CI failure, or escalates once the
    /// implementer has used up its retries.
    fn lint(&self, st: &mut TicketState, findings: &[Finding]) -> Result<()> {
        let retries = self.cfg.policy.lint_retries;
        let report = self.policy.lint_report(findings);
        if st.retries.lint < retries {
            st.retries.lint += 1;
            self.note(st, &format!("banned-words check failed:\n{report}"))?;
            st.step = Step::Lint { report };
        } else {
            st.escalate(
                format!("banned words remain after {retries} reports:\n{report}"),
                Step::Relay,
            );
        }
        Ok(())
    }

    /// Scans the binary files of the rebuilt commits `base..head`, which
    /// match `commits` one to one.
    async fn scan_binaries(
        &self,
        git: &TrustedClone<'r, R>,
        base: &str,
        head: &str,
        commits: &[CleanCommit],
    ) -> Result<Vec<Finding>> {
        if commits.iter().all(|c| c.binary.is_empty()) {
            return Ok(Vec::new());
        }
        let rebuilt = git.commits(base, head).await?;
        if rebuilt.len() != commits.len() {
            return Err(Error::Git(format!(
                "rebuilt {} commit(s) from {} patch(es)",
                rebuilt.len(),
                commits.len()
            )));
        }
        let limit = self.cfg.limits.max_binary_bytes;
        let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
        let mut findings = Vec::new();
        for (sha, commit) in rebuilt.iter().zip(commits) {
            let parent = format!("{sha}^");
            for file in &commit.binary {
                let size = git.blob_size(sha, &file.new_path).await?;
                if size > limit_u64 {
                    findings.push(self.policy.oversized_blob(&file.new_path, size, limit_u64));
                    continue;
                }
                let new = git.blob(sha, &file.new_path, limit).await?;
                // An unreadably large parent version counts as empty, which
                // reports every term in the new one.
                let old = match &file.old_path {
                    Some(path) if git.blob_size(&parent, path).await? <= limit_u64 => {
                        Some(git.blob(&parent, path, limit).await?)
                    }
                    _ => None,
                };
                findings.extend(self.policy.scan_blob(&file.new_path, &new, old.as_deref()));
            }
        }
        Ok(findings)
    }

    async fn step_review(&self, ticket: &Ticket, st: &mut TicketState) -> Result<()> {
        let delivered = st
            .delivered
            .clone()
            .ok_or_else(|| Error::Config("nothing has been delivered for review".to_owned()))?;
        let implementer = &self.cfg.implementer.name;
        let prompt = match (&st.step, &st.reviewed) {
            (Step::Review, None) => prompt::review_initial(&ReviewRequest {
                implementer,
                ticket,
                mr: st.mr,
                branch: &st.branch,
                description: &st.description,
            }),
            (Step::Review, Some(prev)) => {
                let git = self.trusted(Some(self.store.dir(&st.ticket)));
                let range_diff = git
                    .range_diff(&st.base, &prev.head, &delivered.head)
                    .await?;
                let range_diff =
                    truncate_chars(range_diff.trim_end(), self.cfg.limits.max_range_diff_chars);
                let replies =
                    review::render_replies_for_reviewer(&st.threads, st.round, implementer);
                prompt::review_update(&ReviewUpdate {
                    implementer,
                    mr: st.mr,
                    branch: &st.branch,
                    head: &git.short(&delivered.head).await?,
                    replies: &replies,
                    range_diff: &range_diff,
                })
            }
            (Step::Mismatch { open }, _) => prompt::review_mismatch(open),
            (Step::Reformat { problem }, reviewed) => {
                prompt::review_reformat(problem, reviewed.is_none())
            }
            (other, _) => {
                return Err(Error::Config(format!(
                    "step `{}` is not a reviewer step",
                    other.label()
                )));
            }
        };
        let Some(out) = self.agent(st, Which::Review, prompt).await? else {
            return Ok(());
        };
        if st.reviewer_session.is_none() {
            st.reviewer_session = out.session.clone();
        }

        let Some(verdict) = review::extract_json::<Review>(&out.messages) else {
            if st.retries.reformat < self.cfg.policy.format_retries {
                st.retries.reformat += 1;
                self.note(st, "review JSON missing or unreadable; asking again")?;
                st.step = Step::Reformat {
                    problem: "it didn't end with the review JSON (verdict, summary, comments)"
                        .to_owned(),
                };
            } else {
                st.escalate(
                    "the reviewer's answer could not be read as a review",
                    st.step.clone(),
                );
            }
            return Ok(());
        };
        self.apply_verdict(st, &verdict, delivered)
    }

    fn apply_verdict(
        &self,
        st: &mut TicketState,
        verdict: &Review,
        delivered: Version,
    ) -> Result<()> {
        let policy = self.cfg.policy;
        let caps = self.policy.caps;
        let full_review = st.step == Step::Review;
        let effects = review::apply_review(
            &mut st.threads,
            &mut st.next_comment,
            verdict,
            st.round,
            |t| self.policy.clean_prose(t, caps.comment),
            |p| self.policy.path_ok(p),
        );
        if !effects.unknown.is_empty() {
            self.note(
                st,
                &format!(
                    "ignored updates to unknown threads {}",
                    effects.unknown.join(", ")
                ),
            )?;
        }
        let summary = verdict
            .summary
            .as_deref()
            .map(|s| self.policy.clean_prose(s, caps.comment))
            .unwrap_or_default();
        if full_review || !summary.is_empty() {
            st.summary = summary;
        }
        st.reviewed = Some(delivered);
        let open: Vec<String> = st
            .threads
            .iter()
            .filter(|t| t.is_blocking_open())
            .map(|t| t.id.clone())
            .collect();
        st.verdicts.push(VerdictRecord {
            round: st.round,
            verdict: verdict.verdict,
            open_blocking: open.clone(),
            at: unix_now(),
        });
        self.note(
            st,
            &format!(
                "review: {} (new comments: {}; open blocking: {})",
                match verdict.verdict {
                    Verdict::Approve => "approve",
                    Verdict::RequestChanges => "request changes",
                },
                none_if_empty(&effects.created),
                none_if_empty(&open)
            ),
        )?;

        let (implementer, reviewer) = (&self.cfg.implementer.name, &self.cfg.reviewer.name);
        match verdict.verdict {
            Verdict::Approve if !open.is_empty() => {
                if st.retries.mismatch < policy.mismatch_retries {
                    st.retries.mismatch += 1;
                    st.step = Step::Mismatch { open };
                } else {
                    st.escalate(
                        format!(
                            "{reviewer} approved with blocking comments still open: {}",
                            open.join(", ")
                        ),
                        Step::Mismatch { open },
                    );
                }
            }
            Verdict::Approve if policy.fresh_final_review && !st.fresh_review_done => {
                self.note(st, "approved; confirming with a review in a fresh session")?;
                st.fresh_review_done = true;
                st.reviewer_session = None;
                st.reviewed = None;
                st.step = Step::Review;
            }
            Verdict::Approve => st.step = Step::Done,
            Verdict::RequestChanges => {
                if review::open_ids(&st.threads).is_empty() {
                    let body = if st.summary.is_empty() {
                        "Changes requested.".to_owned()
                    } else {
                        st.summary.clone()
                    };
                    review::add_general_thread(
                        &mut st.threads,
                        &mut st.next_comment,
                        st.round,
                        body,
                    );
                }
                let reopened = review::reopened(&st.threads, policy.max_reopens);
                let insisted = review::insisted(&st.threads, st.round);
                let reviews = st.round;
                st.next_round();
                st.step = Step::Address;
                if !reopened.is_empty() {
                    st.escalate(
                        format!(
                            "blocking comment(s) {} reopened {} times",
                            reopened.join(", "),
                            policy.max_reopens
                        ),
                        Step::Address,
                    );
                } else if !insisted.is_empty() {
                    st.escalate(
                        format!(
                            "{implementer} declined {} and {reviewer} insists",
                            insisted.join(", ")
                        ),
                        Step::Address,
                    );
                } else if st.round > st.round_limit(policy.max_rounds) {
                    st.escalate(
                        format!("no approval after {reviews} review rounds"),
                        Step::Address,
                    );
                }
            }
        }
        Ok(())
    }

    // ----- plumbing ----------------------------------------------------

    fn trusted(&self, scratch: Option<PathBuf>) -> TrustedClone<'r, R> {
        let scratch = scratch.unwrap_or_else(|| self.cfg.state_dir.clone());
        let names: Vec<&str> = self.scrub.iter().map(String::as_str).collect();
        TrustedClone::new(
            self.runner,
            &self.cfg.programs.git,
            &self.cfg.trusted_clone,
            &scratch,
            self.cfg.limits.step_timeout(),
            &names,
        )
    }

    fn workshop(&self, which: Which) -> &Workshop<'r, R> {
        match which {
            Which::Dev => &self.dev,
            Which::Review => &self.review,
        }
    }

    fn side(&self, which: Which) -> &Side {
        match which {
            Which::Dev => &self.cfg.dev,
            Which::Review => &self.cfg.review,
        }
    }

    /// Runs a non-agent action after checking the pinned definitions.
    async fn action(
        &self,
        which: Which,
        action: &str,
        args: &[String],
        call: Call<'_>,
    ) -> Result<Output> {
        self.verify_pins().await?;
        self.workshop(which).run(action, args, call).await
    }

    /// Runs the `stop` action, which ends the agent and everything it
    /// started: `workshop run --timeout` ends only the top process.
    async fn stop_agent(&self, which: Which) -> Result<()> {
        self.action(
            which,
            "stop",
            &[],
            Call::new(self.cfg.limits.step_timeout(), SMALL_OUTPUT),
        )
        .await
        .map(drop)
    }

    /// Calls an agent, saving its prompt and output. Returns `None` when the
    /// call timed out and the ticket was escalated.
    async fn agent(
        &self,
        st: &mut TicketState,
        which: Which,
        prompt: String,
    ) -> Result<Option<AgentOutput>> {
        let side = self.side(which);
        let kind = side.agent;
        let prompt = fit(prompt, self.cfg.limits.max_prompt_bytes);
        let key = format!(
            "{}-r{}-{:016x}",
            which.name(),
            st.round,
            fnv1a(prompt.as_bytes())
        );

        if let Some(pending) = st.pending.as_ref().filter(|p| p.key == key)
            && let Ok(raw) = self.store.read_artifact(&st.ticket, &pending.output)
        {
            self.note(
                st,
                &format!("{}: reusing saved output {}", which.name(), pending.output),
            )?;
            return kind.parse(&String::from_utf8_lossy(&raw)).map(Some);
        }

        st.calls += 1;
        let stem = format!("{:03}-{}-r{}", st.calls, which.name(), st.round);
        self.store
            .write_artifact(&st.ticket, &format!("{stem}.prompt.md"), prompt.as_bytes())?;
        self.store.save(st)?;

        let session = match which {
            Which::Dev => Some(st.implementer_session.as_str()),
            Which::Review => st.reviewer_session.as_deref(),
        };
        let mut args = kind.session_args(session);
        if let Some(dir) = &side.transcript_dir {
            args.push(format!(
                "--share={dir}/{}-r{}-{}.md",
                st.slug, st.round, st.calls
            ));
        }
        args.extend(side.agent_args.iter().cloned());
        let env = self.credentials(side).await?;
        let action = match which {
            Which::Dev => "implement",
            Which::Review => "review",
        };
        self.note(
            st,
            &format!("{}: {action} ({})", which.name(), st.step.label()),
        )?;
        self.verify_pins().await?;
        let call = Call::new(side.timeout(), self.cfg.limits.max_agent_output_bytes)
            .stdin(prompt.as_bytes())
            .env(&env);
        let started = Instant::now();
        let out = match self.workshop(which).run_raw(action, &args, call).await {
            Ok(out) => out,
            Err(Error::Timeout { .. }) => return self.timed_out(st, which, side).await,
            Err(e) => return Err(e),
        };
        let output = format!("{stem}.out.jsonl");
        self.store
            .write_artifact(&st.ticket, &output, &out.stdout)?;
        if !out.stderr.is_empty() {
            self.store
                .write_artifact(&st.ticket, &format!("{stem}.stderr.txt"), &out.stderr)?;
        }
        if !out.success() {
            // The in-workshop `--timeout` ends the command with a failure
            // status rather than our own process timeout.
            if started.elapsed() >= side.timeout() {
                return self.timed_out(st, which, side).await;
            }
            return Err(Error::Agent(format!(
                "{action} in {} exited with {}: {}",
                self.workshop(which).name(),
                out.status
                    .map_or_else(|| "a signal".to_owned(), |c| c.to_string()),
                out.stderr_excerpt()
            )));
        }
        st.pending = Some(Pending { key, output });
        self.store.save(st)?;
        kind.parse(&out.stdout_text()).map(Some)
    }

    /// Escalates a timed-out agent call and stops what it left running.
    /// The escalation is saved first: if `stop` fails, the run aborts
    /// before anything else touches the workshop, and nothing is lost.
    async fn timed_out(
        &self,
        st: &mut TicketState,
        which: Which,
        side: &Side,
    ) -> Result<Option<AgentOutput>> {
        let resume = st.step.clone();
        st.escalate(
            format!(
                "{} did not finish within {}s",
                which.role(),
                side.timeout().as_secs()
            ),
            resume,
        );
        self.store.save(st)?;
        self.stop_agent(which).await?;
        self.note(
            st,
            &format!("{}: stopped the timed-out agent", which.name()),
        )?;
        Ok(None)
    }

    /// Looks up a side's credentials: keyring first, then the environment.
    async fn credentials(&self, side: &Side) -> Result<Vec<(String, String)>> {
        let mut out = Vec::with_capacity(side.credentials.len());
        for cred in &side.credentials {
            let mut value = None;
            if !cred.keyring.is_empty() {
                let mut args = vec!["lookup".to_owned()];
                for (k, v) in &cred.keyring {
                    args.push(k.clone());
                    args.push(v.clone());
                }
                let spec = CommandSpec::new(&self.cfg.programs.secret_tool, args)
                    .with_timeout(KEYRING_TIMEOUT)
                    .without_env(self.scrub.iter().map(String::as_str));
                if let Ok(found) = self.runner.run(&spec).await {
                    let text = found.stdout_text();
                    let text = text.strip_suffix('\n').unwrap_or(&text);
                    if found.success() && !text.is_empty() {
                        value = Some(text.to_owned());
                    }
                }
            }
            let value = value
                .or_else(|| std::env::var(&cred.env).ok().filter(|v| !v.is_empty()))
                .ok_or_else(|| Error::MissingEnv(cred.env.clone()))?;
            out.push((cred.env.clone(), value));
        }
        Ok(out)
    }

    fn note(&self, st: &TicketState, msg: &str) -> Result<()> {
        if !self.quiet {
            eprintln!("[{} r{}] {msg}", st.ticket, st.round);
        }
        self.store.log(&st.ticket, &format!("r{} {msg}", st.round))
    }
}

/// Every open blocking thread got a won't-fix or an answer this round, so
/// an unchanged tree is a legitimate response.
fn all_declined(st: &TicketState) -> bool {
    st.threads.iter().filter(|t| t.is_blocking_open()).all(|t| {
        t.latest_reply().is_some_and(|p| {
            p.round == st.round
                && matches!(
                    p.reply,
                    Some(review::ReplyStatus::Wontfix | review::ReplyStatus::Answered)
                )
        })
    })
}

/// Trims a prompt to `max` bytes at a character boundary.
fn fit(prompt: String, max: usize) -> String {
    if prompt.len() <= max {
        return prompt;
    }
    let marker = "\n[truncated]";
    let mut end = max.saturating_sub(marker.len());
    while !prompt.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &prompt[..end])
}

fn none_if_empty(ids: &[String]) -> String {
    if ids.is_empty() {
        "none".to_owned()
    } else {
        ids.join(", ")
    }
}

#[cfg(test)]
mod tests;
