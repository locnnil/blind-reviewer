//! The review contract: the reviewer's JSON verdict, the implementer's JSON
//! replies, the comment threads built from both, and their deterministic
//! rendering for the other side.

use std::fmt::Write as _;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize};

/// Normalizes an enum string: lowercase ASCII alphanumerics only.
fn normalized<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    Ok(s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect())
}

/// Declares a lenient deserializer accepting several spellings per variant.
macro_rules! lenient_enum {
    ($ty:ident, $what:literal, { $($variant:ident => [$($alias:literal),+]),+ $(,)? }) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = normalized(d)?;
                match s.as_str() {
                    $($($alias)|+ => Ok(Self::$variant),)+
                    _ => Err(D::Error::custom(format!("unknown {} `{s}`", $what))),
                }
            }
        }
    };
}

/// The reviewer's overall decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Ready to merge.
    Approve,
    /// Needs another round.
    RequestChanges,
}
lenient_enum!(Verdict, "verdict", {
    Approve => ["approve", "approved", "accept", "accepted", "lgtm"],
    RequestChanges => ["requestchanges", "requestchange", "changesrequested", "reject", "rejected", "needswork"],
});

/// How much a comment matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Must be addressed before approval.
    #[default]
    Blocking,
    /// Optional improvement.
    Nit,
    /// A question that needs an answer, not necessarily a change.
    Question,
}
lenient_enum!(Severity, "severity", {
    Blocking => ["blocking", "blocker", "block", "critical", "major", "high", "must", "mustfix", "required"],
    Nit => ["nit", "nitpick", "minor", "low", "suggestion", "optional", "style", "info"],
    Question => ["question", "q", "clarification"],
});

/// State of a comment thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    /// Still needs attention.
    Open,
    /// Settled.
    Resolved,
}
lenient_enum!(ThreadStatus, "thread status", {
    Open => ["open", "unresolved", "reopen", "reopened", "pending", "notresolved"],
    Resolved => ["resolved", "resolve", "closed", "done", "fixed", "ok"],
});

/// The implementer's answer to a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStatus {
    /// Changed the code as asked.
    Fixed,
    /// Declined, with a reason.
    Wontfix,
    /// Answered a question without a change.
    Answered,
}
lenient_enum!(ReplyStatus, "reply status", {
    Fixed => ["fixed", "fix", "done", "addressed", "resolved"],
    Wontfix => ["wontfix", "willnotfix", "declined", "decline", "disagree", "rejected", "nofix"],
    Answered => ["answered", "answer", "replied", "ack", "acknowledged", "noted"],
});

/// Accepts `"c3"`, `"C3"`, `"#c3"` or `3` and normalizes to `c3`.
fn norm_id(raw: &str) -> String {
    let id = raw.trim().trim_start_matches('#').to_ascii_lowercase();
    if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
        format!("c{id}")
    } else {
        id
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StrOrNum {
    Str(String),
    Num(u64),
}

fn de_id<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match StrOrNum::deserialize(d)? {
        StrOrNum::Str(s) => norm_id(&s),
        StrOrNum::Num(n) => norm_id(&n.to_string()),
    })
}

fn de_opt_id<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<StrOrNum>::deserialize(d)?.map(|v| match v {
        StrOrNum::Str(s) => norm_id(&s),
        StrOrNum::Num(n) => norm_id(&n.to_string()),
    }))
}

/// Accepts `42`, `"42"`, `"L42"` or `"42-45"` (first number wins).
fn de_opt_line<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    Ok(match Option::<StrOrNum>::deserialize(d)? {
        None => None,
        Some(StrOrNum::Num(n)) => u32::try_from(n).ok().filter(|&n| n > 0),
        Some(StrOrNum::Str(s)) => {
            let digits: String = s
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok().filter(|&n| n > 0)
        }
    })
}

/// The reviewer's JSON.
#[derive(Debug, Clone, Deserialize)]
pub struct Review {
    /// Overall decision.
    pub verdict: Verdict,
    /// Short overall summary.
    #[serde(default)]
    pub summary: Option<String>,
    /// Status updates for existing threads.
    #[serde(default)]
    pub threads: Vec<ThreadUpdate>,
    /// New comments (or follow-ups when the id matches a thread).
    #[serde(default)]
    pub comments: Vec<NewComment>,
}

/// Status change for an existing thread.
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadUpdate {
    /// Thread id, e.g. `c1`.
    #[serde(deserialize_with = "de_id")]
    pub id: String,
    /// New status.
    pub status: ThreadStatus,
    /// Optional follow-up text.
    #[serde(default, alias = "comment", alias = "reply", alias = "note")]
    pub body: Option<String>,
    /// Optional severity change.
    #[serde(default)]
    pub severity: Option<Severity>,
}

/// A new review comment.
#[derive(Debug, Clone, Deserialize)]
pub struct NewComment {
    /// Optional id; ignored unless it names an existing thread.
    #[serde(default, deserialize_with = "de_opt_id")]
    pub id: Option<String>,
    /// File the comment is about.
    #[serde(default, alias = "file")]
    pub path: Option<String>,
    /// Line in the post-image.
    #[serde(default, deserialize_with = "de_opt_line")]
    pub line: Option<u32>,
    /// Severity (blocking when absent).
    #[serde(default)]
    pub severity: Option<Severity>,
    /// Comment text.
    #[serde(alias = "comment", alias = "text", alias = "message")]
    pub body: String,
}

/// The implementer's JSON.
#[derive(Debug, Clone, Deserialize)]
pub struct Replies {
    /// One reply per thread.
    pub replies: Vec<Reply>,
}

/// One reply.
#[derive(Debug, Clone, Deserialize)]
pub struct Reply {
    /// Thread id.
    #[serde(deserialize_with = "de_id")]
    pub id: String,
    /// What was done.
    pub status: ReplyStatus,
    /// Short explanation.
    #[serde(default, alias = "body", alias = "comment", alias = "reply")]
    pub note: Option<String>,
}

/// Finds the last JSON object in `texts` (searched from the end) that
/// deserializes as `T`. Prose and code fences around it are ignored.
pub fn extract_json<T: DeserializeOwned>(texts: &[String]) -> Option<T> {
    texts.iter().rev().find_map(|text| {
        text.match_indices('{').rev().find_map(|(pos, _)| {
            serde_json::Deserializer::from_str(&text[pos..])
                .into_iter::<T>()
                .next()
                .and_then(Result::ok)
        })
    })
}

/// Who wrote a post.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    /// The reviewer persona (Sam).
    Reviewer,
    /// The implementer persona (Alex).
    Implementer,
}

/// One message in a thread (already cleaned).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Post {
    /// Author.
    pub author: Author,
    /// Round in which it was written.
    pub round: u32,
    /// Reply status (implementer posts only).
    pub reply: Option<ReplyStatus>,
    /// Text.
    pub body: String,
}

/// A review comment thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    /// Id assigned by the orchestrator (`c1`, `c2`, ...).
    pub id: String,
    /// File, if any.
    pub path: Option<String>,
    /// Line, if any.
    pub line: Option<u32>,
    /// Current severity.
    pub severity: Severity,
    /// Current status.
    pub status: ThreadStatus,
    /// How many times the reviewer reopened it after a fix or resolution.
    pub reopens: u32,
    /// Round of the last reopen (counted at most once per round).
    pub last_reopened: Option<u32>,
    /// Conversation.
    pub posts: Vec<Post>,
}

impl Thread {
    /// Open and blocking.
    pub fn is_blocking_open(&self) -> bool {
        self.status == ThreadStatus::Open && self.severity == Severity::Blocking
    }

    /// The implementer's most recent post.
    pub fn latest_reply(&self) -> Option<&Post> {
        self.posts
            .iter()
            .rev()
            .find(|p| p.author == Author::Implementer)
    }

    /// The reviewer's most recent post.
    pub fn latest_review(&self) -> Option<&Post> {
        self.posts
            .iter()
            .rev()
            .find(|p| p.author == Author::Reviewer)
    }

    /// `path:line`, `path` or `general`.
    pub fn location(&self) -> String {
        match (&self.path, self.line) {
            (Some(p), Some(l)) => format!("{p}:{l}"),
            (Some(p), None) => p.clone(),
            _ => "general".to_owned(),
        }
    }

    fn set_status(&mut self, status: ThreadStatus, round: u32) {
        if status == ThreadStatus::Open {
            let after_fix = self
                .posts
                .last()
                .is_some_and(|p| p.reply == Some(ReplyStatus::Fixed));
            let reopen = self.status == ThreadStatus::Resolved || after_fix;
            if reopen && self.last_reopened != Some(round) {
                self.reopens += 1;
                self.last_reopened = Some(round);
            }
        }
        self.status = status;
    }

    fn numeric_id(&self) -> u32 {
        self.id.trim_start_matches('c').parse().unwrap_or(u32::MAX)
    }
}

/// What applying a review changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewEffects {
    /// Thread ids mentioned by the reviewer that do not exist.
    pub unknown: Vec<String>,
    /// Newly created thread ids.
    pub created: Vec<String>,
}

/// Applies a (cleaned) review from round `round` to the threads.
///
/// `clean` sanitizes reviewer prose; `path_ok` vets file paths before they
/// are shown to the implementer.
pub fn apply_review(
    threads: &mut Vec<Thread>,
    next_id: &mut u32,
    review: &Review,
    round: u32,
    clean: impl Fn(&str) -> String,
    path_ok: impl Fn(&str) -> bool,
) -> ReviewEffects {
    let mut effects = ReviewEffects::default();
    for update in &review.threads {
        let Some(thread) = threads.iter_mut().find(|t| t.id == update.id) else {
            effects.unknown.push(update.id.clone());
            continue;
        };
        if let Some(severity) = update.severity {
            thread.severity = severity;
        }
        thread.set_status(update.status, round);
        if let Some(body) = update.body.as_deref().map(&clean).filter(|b| !b.is_empty()) {
            thread.posts.push(Post {
                author: Author::Reviewer,
                round,
                reply: None,
                body,
            });
        }
    }
    for comment in &review.comments {
        let body = clean(&comment.body);
        if body.is_empty() {
            continue;
        }
        let existing = comment
            .id
            .as_deref()
            .and_then(|id| threads.iter_mut().find(|t| t.id == id));
        if let Some(thread) = existing {
            if let Some(severity) = comment.severity {
                thread.severity = severity;
            }
            thread.set_status(ThreadStatus::Open, round);
            thread.posts.push(Post {
                author: Author::Reviewer,
                round,
                reply: None,
                body,
            });
            continue;
        }
        let id = format!("c{next_id}");
        *next_id += 1;
        let path = comment
            .path
            .as_deref()
            .map(|p| p.trim().trim_start_matches("./").to_owned())
            .filter(|p| !p.is_empty() && path_ok(p));
        threads.push(Thread {
            id: id.clone(),
            line: comment.line.filter(|_| path.is_some()),
            path,
            severity: comment.severity.unwrap_or_default(),
            status: ThreadStatus::Open,
            reopens: 0,
            last_reopened: None,
            posts: vec![Post {
                author: Author::Reviewer,
                round,
                reply: None,
                body,
            }],
        });
        effects.created.push(id);
    }
    threads.sort_by_key(Thread::numeric_id);
    effects
}

/// Adds a general blocking thread (used when changes are requested without
/// any open comment).
pub fn add_general_thread(threads: &mut Vec<Thread>, next_id: &mut u32, round: u32, body: String) {
    threads.push(Thread {
        id: format!("c{next_id}"),
        path: None,
        line: None,
        severity: Severity::Blocking,
        status: ThreadStatus::Open,
        reopens: 0,
        last_reopened: None,
        posts: vec![Post {
            author: Author::Reviewer,
            round,
            reply: None,
            body,
        }],
    });
    *next_id += 1;
}

/// Records the implementer's (cleaned) replies for `round`, replacing any
/// earlier reply from the same round. Returns ids that matched no thread.
pub fn apply_replies(
    threads: &mut [Thread],
    replies: &Replies,
    round: u32,
    clean: impl Fn(&str) -> String,
) -> Vec<String> {
    let mut unknown = Vec::new();
    for reply in &replies.replies {
        let Some(thread) = threads.iter_mut().find(|t| t.id == reply.id) else {
            unknown.push(reply.id.clone());
            continue;
        };
        thread
            .posts
            .retain(|p| !(p.author == Author::Implementer && p.round == round));
        thread.posts.push(Post {
            author: Author::Implementer,
            round,
            reply: Some(reply.status),
            body: reply.note.as_deref().map(&clean).unwrap_or_default(),
        });
    }
    unknown
}

/// Open blocking threads whose latest implementer reply (from `round`) was
/// won't-fix: the reviewer kept them open, i.e. insists.
pub fn insisted(threads: &[Thread], round: u32) -> Vec<String> {
    threads
        .iter()
        .filter(|t| t.is_blocking_open())
        .filter(|t| {
            t.latest_reply()
                .is_some_and(|p| p.round == round && p.reply == Some(ReplyStatus::Wontfix))
        })
        .map(|t| t.id.clone())
        .collect()
}

/// Open blocking threads reopened at least `limit` times.
pub fn reopened(threads: &[Thread], limit: u32) -> Vec<String> {
    threads
        .iter()
        .filter(|t| t.is_blocking_open() && t.reopens >= limit)
        .map(|t| t.id.clone())
        .collect()
}

/// Ids of open threads.
pub fn open_ids(threads: &[Thread]) -> Vec<String> {
    threads
        .iter()
        .filter(|t| t.status == ThreadStatus::Open)
        .map(|t| t.id.clone())
        .collect()
}

fn severity_word(s: Severity) -> &'static str {
    match s {
        Severity::Blocking => "blocking",
        Severity::Nit => "nit",
        Severity::Question => "question",
    }
}

fn reply_word(s: ReplyStatus) -> &'static str {
    match s {
        ReplyStatus::Fixed => "fixed",
        ReplyStatus::Wontfix => "won't fix",
        ReplyStatus::Answered => "answered",
    }
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("  {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders the open threads for the implementer, as the reviewer's review.
pub fn render_for_implementer(threads: &[Thread], summary: &str, reviewer: &str) -> String {
    let mut out = String::new();
    if !summary.is_empty() {
        let _ = writeln!(out, "{summary}\n");
    }
    for t in threads.iter().filter(|t| t.status == ThreadStatus::Open) {
        let reopened = if t.reopens > 0 { ", reopened" } else { "" };
        let _ = writeln!(
            out,
            "{} ({}{reopened}) {}",
            t.id,
            severity_word(t.severity),
            t.location()
        );
        if let Some(reply) = t.latest_reply() {
            let status = reply.reply.map_or("replied", reply_word);
            if reply.body.is_empty() {
                let _ = writeln!(out, "  You: {status}");
            } else {
                let _ = writeln!(out, "  You: {status}: {}", reply.body);
            }
        }
        if let Some(post) = t.latest_review() {
            let _ = writeln!(out, "  {reviewer}:\n{}", indent(&indent(&post.body)));
        }
        out.push('\n');
    }
    out.trim_end().to_owned()
}

/// Renders the implementer's replies on the threads that were open after
/// the previous review, for the reviewer.
pub fn render_replies_for_reviewer(threads: &[Thread], round: u32, implementer: &str) -> String {
    let mut out = String::new();
    for t in threads.iter().filter(|t| t.status == ThreadStatus::Open) {
        let reply = t.latest_reply().filter(|p| p.round == round);
        let what = match reply {
            Some(p) => {
                let status = p.reply.map_or("replied", reply_word);
                if p.body.is_empty() {
                    status.to_owned()
                } else {
                    format!("{status}: {}", p.body)
                }
            }
            None => "no reply".to_owned(),
        };
        let _ = writeln!(
            out,
            "{} ({}) {} | {implementer}: {what}",
            t.id,
            severity_word(t.severity),
            t.location()
        );
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review(json: &str) -> Review {
        serde_json::from_str(json).expect("valid review")
    }

    fn same(s: &str) -> String {
        s.trim().to_owned()
    }

    #[test]
    fn lenient_enums_and_ids() {
        let r = review(
            r#"{"verdict":"Request Changes","comments":[
                {"path":"a.rs","line":"L12","severity":"MAJOR","body":"x"},
                {"id":3,"comment":"y","severity":null,"line":null}]}"#,
        );
        assert_eq!(r.verdict, Verdict::RequestChanges);
        assert_eq!(r.comments[0].line, Some(12));
        assert_eq!(r.comments[0].severity, Some(Severity::Blocking));
        assert_eq!(r.comments[1].id.as_deref(), Some("c3"));
        assert_eq!(r.comments[1].body, "y");
        assert!(serde_json::from_str::<Review>(r#"{"verdict":"maybe"}"#).is_err());
    }

    #[test]
    fn extracts_last_matching_object_from_prose() {
        let texts = vec![
            "Earlier: {\"verdict\":\"approve\"}".to_owned(),
            "Here you go:\n```json\n{\"verdict\": \"request_changes\", \"summary\": \"s\", \"comments\": [{\"body\": \"{nested}\"}]}\n```\nThanks!".to_owned(),
        ];
        let r: Review = extract_json(&texts).expect("found");
        assert_eq!(r.verdict, Verdict::RequestChanges);
        assert_eq!(r.comments[0].body, "{nested}");
        let none: Option<Replies> = extract_json(&["no json here {".to_owned()]);
        assert!(none.is_none());
    }

    #[test]
    fn thread_lifecycle_with_reopen_and_insist() {
        let mut threads = Vec::new();
        let mut next = 1;
        let r1 = review(
            r#"{"verdict":"request_changes","summary":"s","comments":[
                {"path":"src/a.rs","line":4,"body":"Off by one."},
                {"path":"src/b.rs","severity":"nit","body":"Rename."},
                {"path":"secret/copilot.rs","body":"Hidden path."}]}"#,
        );
        let fx = apply_review(&mut threads, &mut next, &r1, 1, same, |p| {
            !p.contains("copilot")
        });
        assert_eq!(fx.created, ["c1", "c2", "c3"]);
        assert_eq!(threads[2].path, None);
        assert_eq!(next, 4);

        let replies: Replies = serde_json::from_str(
            r#"{"replies":[{"id":"c1","status":"fixed","note":"Done."},
                           {"id":"C2","status":"won't fix","note":"Kept."},
                           {"id":"c9","status":"answered"}]}"#,
        )
        .expect("valid replies");
        let unknown = apply_replies(&mut threads, &replies, 2, same);
        assert_eq!(unknown, ["c9"]);

        let r2 = review(
            r#"{"verdict":"request_changes","threads":[
                {"id":"c1","status":"open","body":"Still off."},
                {"id":"c2","status":"resolved"},
                {"id":"c3","status":"open","severity":"blocking"}]}"#,
        );
        apply_review(&mut threads, &mut next, &r2, 2, same, |_| true);
        assert_eq!(threads[0].reopens, 1);
        assert_eq!(threads[1].status, ThreadStatus::Resolved);
        assert!(insisted(&threads, 2).is_empty());

        // Round 3: fixed again, reopened again -> second reopen.
        let again: Replies =
            serde_json::from_str(r#"{"replies":[{"id":"c1","status":"fixed"},{"id":"c3","status":"wontfix","note":"No."}]}"#)
                .expect("valid");
        apply_replies(&mut threads, &again, 3, same);
        let r3 = review(r#"{"verdict":"request_changes","threads":[{"id":"c1","status":"open"}]}"#);
        apply_review(&mut threads, &mut next, &r3, 3, same, |_| true);
        assert_eq!(reopened(&threads, 2), ["c1"]);
        assert_eq!(insisted(&threads, 3), ["c3"]);
    }

    #[test]
    fn follow_up_comment_on_existing_thread() {
        let mut threads = Vec::new();
        let mut next = 1;
        let r1 = review(r#"{"verdict":"request_changes","comments":[{"body":"General."}]}"#);
        apply_review(&mut threads, &mut next, &r1, 1, same, |_| true);
        let r2 = review(r#"{"verdict":"request_changes","comments":[{"id":"c1","body":"More."}]}"#);
        let fx = apply_review(&mut threads, &mut next, &r2, 2, same, |_| true);
        assert!(fx.created.is_empty());
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].posts.len(), 2);
    }

    #[test]
    fn renders_both_sides() {
        let mut threads = Vec::new();
        let mut next = 1;
        let r1 = review(
            r#"{"verdict":"request_changes","comments":[
                {"path":"src/a.rs","line":4,"body":"Off by one.\nSee loop."},
                {"severity":"question","body":"Why?"}]}"#,
        );
        apply_review(&mut threads, &mut next, &r1, 1, same, |_| true);
        assert_eq!(
            render_for_implementer(&threads, "Two things.", "Sam"),
            "Two things.\n\nc1 (blocking) src/a.rs:4\n  Sam:\n    Off by one.\n    See loop.\n\nc2 (question) general\n  Sam:\n    Why?"
        );
        let replies: Replies =
            serde_json::from_str(r#"{"replies":[{"id":"c1","status":"fixed","note":"Done."}]}"#)
                .expect("valid");
        apply_replies(&mut threads, &replies, 2, same);
        assert_eq!(
            render_replies_for_reviewer(&threads, 2, "Alex"),
            "c1 (blocking) src/a.rs:4 | Alex: fixed: Done.\nc2 (question) general | Alex: no reply"
        );
    }
}
