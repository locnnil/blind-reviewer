//! Every prompt the agents see. Each side is framed as helping its own
//! developer persona; the other party is only ever a teammate.

use crate::ticket::Ticket;

/// JSON the implementer appends so replies can be posted on the MR.
fn replies_format(ids: &[String]) -> String {
    format!(
        "End your message with your replies as JSON so I can post them on the MR:\n\n\
         {{\"replies\": [{{\"id\": \"c1\", \"status\": \"fixed\", \"note\": \"short reply\"}}]}}\n\n\
         status is \"fixed\", \"wontfix\" or \"answered\". One entry per comment: {}.",
        ids.join(", ")
    )
}

/// JSON the reviewer appends so the review can be posted on the MR.
fn review_format(with_threads: bool) -> String {
    let threads = if with_threads {
        "\n \"threads\": [{\"id\": \"c1\", \"status\": \"resolved\" or \"open\", \"body\": \"optional follow-up\"}],"
    } else {
        ""
    };
    let threads_note = if with_threads {
        "\"threads\" updates existing comments by id; \"comments\" starts new ones. "
    } else {
        ""
    };
    format!(
        "End your message with the review as JSON (it gets posted on the MR as-is):\n\n\
         {{\"verdict\": \"approve\" or \"request_changes\",\n \"summary\": \"one or two sentences\",{threads}\n \
         \"comments\": [{{\"path\": \"src/file.rs\", \"line\": 42, \"severity\": \"blocking\" or \"nit\" or \"question\", \"body\": \"...\"}}]}}\n\n\
         {threads_note}Blocking means correctness, security, unmet ticket requirements or missing tests; \
         everything else is a nit or a question and doesn't block approval."
    )
}

fn ticket_block(ticket: &Ticket) -> String {
    let description = ticket.description.trim();
    if description.is_empty() {
        format!("Ticket {}: {}", ticket.id, ticket.title)
    } else {
        format!("Ticket {}: {}\n\n{description}", ticket.id, ticket.title)
    }
}

/// Round 1 for the implementer.
pub fn implement_initial(ticket: &Ticket, branch: &str) -> String {
    format!(
        "{}\n\nWork on branch {branch} and commit when it's ready for review. Don't push, I'll open the MR.\n\n\
         When you're done, finish with a short summary of the change that I can use as the MR description.",
        ticket_block(ticket)
    )
}

/// Round n for the implementer: the rendered review.
pub fn implement_address(reviewer: &str, rendered: &str, branch: &str, ids: &[String]) -> String {
    format!(
        "{reviewer} reviewed the MR and requested changes:\n\n{rendered}\n\n\
         Address them, reply to each comment, and push back where you disagree. \
         Commit on {branch}; don't push.\n\n{}",
        replies_format(ids)
    )
}

/// Follow-up when the address round produced no parseable replies.
pub fn implement_replies(ids: &[String]) -> String {
    format!(
        "Thanks. I still need your replies to the review comments before I can update the MR.\n\n{}",
        replies_format(ids)
    )
}

/// The banned-words check failed.
pub fn implement_lint(branch: &str, report: &str) -> String {
    format!(
        "CI failed on {branch} (banned-words check):\n\n{report}\n\n\
         Please reword these and update the commits on {branch} (amend or rebase as needed). Don't push."
    )
}

/// Uncommitted changes were left behind.
pub fn implement_commit(branch: &str, status: &str) -> String {
    format!(
        "There are uncommitted changes in the working tree (git status --short):\n\n{status}\n\n\
         Please commit what belongs in the MR on {branch} and discard the rest. Don't push."
    )
}

/// Nothing to review yet.
pub fn implement_no_commits(branch: &str) -> String {
    format!(
        "I don't see any commits on {branch} yet. Please commit the change when it's ready for review. Don't push."
    )
}

/// Everything the reviewer needs for the first round.
pub struct ReviewRequest<'a> {
    /// Implementer persona name.
    pub implementer: &'a str,
    /// The ticket.
    pub ticket: &'a Ticket,
    /// MR number.
    pub mr: u32,
    /// Branch under review.
    pub branch: &'a str,
    /// Sanitized MR description (may be empty).
    pub description: &'a str,
}

/// Round 1 for the reviewer.
pub fn review_initial(req: &ReviewRequest<'_>) -> String {
    let description = if req.description.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nMR description from {}:\n\n{}",
            req.implementer, req.description
        )
    };
    format!(
        "{} opened MR !{} for {} (ticket below). It's checked out at origin/{}.\n\n{}{description}\n\n\
         Review it.\n\n{}",
        req.implementer,
        req.mr,
        req.ticket.id,
        req.branch,
        ticket_block(req.ticket),
        review_format(false)
    )
}

/// Round n for the reviewer.
pub struct ReviewUpdate<'a> {
    /// Implementer persona name.
    pub implementer: &'a str,
    /// MR number.
    pub mr: u32,
    /// Branch under review.
    pub branch: &'a str,
    /// Abbreviated new head.
    pub head: &'a str,
    /// Rendered replies on open threads.
    pub replies: &'a str,
    /// `git range-diff` since the last review (possibly truncated).
    pub range_diff: &'a str,
}

/// Round n for the reviewer.
pub fn review_update(req: &ReviewUpdate<'_>) -> String {
    let replies = if req.replies.is_empty() {
        String::new()
    } else {
        format!("Replies on the open comments:\n\n{}\n\n", req.replies)
    };
    format!(
        "{} updated MR !{} after your review. origin/{} is now at {} and checked out.\n\n{replies}\
         Changes since your last review (git range-diff of the old and new series):\n\n{}\n\n\
         Review the update: mark each open comment resolved or still open, and add comments for anything new.\n\n{}",
        req.implementer,
        req.mr,
        req.branch,
        req.head,
        req.range_diff,
        review_format(true)
    )
}

/// The reviewer approved with blocking threads still open.
pub fn review_mismatch(open: &[String]) -> String {
    format!(
        "You approved, but these blocking comments are still open: {}. \
         If they're addressed, mark them resolved; otherwise request changes.\n\n{}",
        open.join(", "),
        review_format(true)
    )
}

/// The review could not be read.
pub fn review_reformat(problem: &str, first_round: bool) -> String {
    format!(
        "I couldn't post that review: {problem}. Please send it again.\n\n{}",
        review_format(!first_round)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket() -> Ticket {
        Ticket {
            id: "ABC-123".into(),
            title: "Add retries".into(),
            description: "Retry failed uploads.".into(),
        }
    }

    #[test]
    fn initial_prompts_follow_the_framing() {
        let p = implement_initial(&ticket(), "alex/abc-123");
        assert!(p.starts_with("Ticket ABC-123: Add retries\n\nRetry failed uploads."));
        assert!(p.contains("Work on branch alex/abc-123 and commit when it's ready for review. Don't push, I'll open the MR."));

        let r = review_initial(&ReviewRequest {
            implementer: "Alex",
            ticket: &ticket(),
            mr: 42,
            branch: "alex/abc-123",
            description: "",
        });
        assert!(r.starts_with(
            "Alex opened MR !42 for ABC-123 (ticket below). It's checked out at origin/alex/abc-123."
        ));
        assert!(!r.contains("MR description"));
        assert!(!r.contains("\"threads\""));
    }

    #[test]
    fn update_prompts_mention_threads_and_ids() {
        let p = implement_address(
            "Sam",
            "c1 (blocking) a.rs:1",
            "alex/x",
            &["c1".into(), "c2".into()],
        );
        assert!(p.starts_with("Sam reviewed the MR and requested changes:"));
        assert!(p.contains("One entry per comment: c1, c2."));
        let r = review_update(&ReviewUpdate {
            implementer: "Alex",
            mr: 7,
            branch: "alex/x",
            head: "3f2a1c4",
            replies: "c1 ...",
            range_diff: "1: a = 1: a",
        });
        assert!(r.contains("\"threads\""));
        assert!(r.contains("origin/alex/x is now at 3f2a1c4"));
    }

    #[test]
    fn prompts_never_mention_tools() {
        let scanner = crate::scan::Scanner::new(crate::scan::DEFAULT_TELLTALES, &[])
            .expect("defaults compile");
        let ids = ["c1".to_owned()];
        for text in [
            implement_initial(&ticket(), "b"),
            implement_address("Sam", "x", "b", &ids),
            implement_replies(&ids),
            implement_lint("b", "x"),
            implement_commit("b", "x"),
            implement_no_commits("b"),
            review_mismatch(&ids),
            review_reformat("no JSON found", true),
            review_reformat("no JSON found", false),
        ] {
            assert!(scanner.hits(&text).is_empty(), "{text}");
        }
    }
}
