//! The sanitizer: turns a parsed patch series into commits that are safe to
//! re-author as the implementer persona, and cleans prose that crosses
//! between the agents.

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::glob::PathMatcher;
use crate::patch::Series;
use crate::scan::{DEFAULT_TELLTALES, Scanner};
use crate::util::{collapse_blank_lines, truncate_chars};

/// Sanitizer settings (all lists are configurable in `config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SanitizerConfig {
    /// Gitignore-style patterns of files that never cross (see [`crate::glob`]).
    pub deny_paths: Vec<String>,
    /// Trailer keys removed from commit messages (case-insensitive).
    pub strip_trailers: Vec<String>,
    /// Regular expressions; matching commit-message lines are removed.
    pub strip_lines: Vec<String>,
    /// Telltale patterns (case-insensitive regular expressions).
    pub telltales: Vec<String>,
    /// Patterns whose matches are exempt from the telltale scan.
    pub allow: Vec<String>,
    /// Patterns stripped from the start of the implementer's reply notes.
    pub filler: Vec<String>,
    /// Cap for the MR description.
    pub max_description_chars: usize,
    /// Cap for each review comment and the review summary.
    pub max_comment_chars: usize,
    /// Cap for each implementer reply note.
    pub max_note_chars: usize,
    /// Maximum findings listed in a lint report.
    pub max_findings: usize,
}

impl Default for SanitizerConfig {
    fn default() -> Self {
        let owned = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
        Self {
            deny_paths: owned(&[
                "AGENTS.md",
                "CLAUDE.md",
                "GEMINI.md",
                "plan.md",
                ".opencode/",
                "opencode.json",
                "opencode.jsonc",
                ".claude/",
                ".copilot/",
                ".github/copilot-instructions.md",
                ".github/instructions/**",
                ".github/copilot/",
                ".github/agents/",
                "copilot-session-*.md",
                ".workshop/",
            ]),
            strip_trailers: owned(&["co-authored-by", "assisted-by", "generated-by", "made-with"]),
            strip_lines: owned(&["^\\s*\u{1F916}", r"^\s*generated (?:with|by)\b"]),
            telltales: owned(DEFAULT_TELLTALES),
            allow: Vec::new(),
            filler: owned(&[
                r"^(?:great|good|nice|excellent|sharp) (?:catch|point|call|eye|suggestion)\b[^.!\n]*[.!]*\s*",
                r"^you['\u{2019}]?re (?:absolutely |totally |completely |quite )?right\b[^.!\n]*[.!]*\s*",
                r"^thanks?(?: you)?(?: (?:so|very) much)?(?: for [^.!\n]*)?[.!]+\s*",
                r"^overall,? (?:this|the (?:change|code|mr|pr|patch))(?: is| looks)? (?:a |an )?(?:very )?(?:solid|good|great|nice|clean|excellent|well[- ]\w+)[^.!\n]*[.!]*\s*",
            ]),
            max_description_chars: 4000,
            max_comment_chars: 2000,
            max_note_chars: 600,
            max_findings: 40,
        }
    }
}

/// One telltale or policy hit, reported back as a lint failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// Where: `path:line`, `path (file name)` or a commit message.
    pub location: String,
    /// What, e.g. `banned word "Copilot"`.
    pub problem: String,
}

/// A commit ready to be re-created in the trusted clone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanCommit {
    /// The implementer's original hash (for logs only).
    pub original: String,
    /// Validated author date.
    pub date: String,
    /// Full normalized message (subject, blank line, body, newline).
    pub message: String,
    /// Concatenated `diff --git` sections that survived the denylist.
    pub diff: Vec<u8>,
    /// Binary sections with a post-image. Their content is only readable
    /// once the commit exists, so it is scanned after the rebuild with
    /// [`Policy::scan_blob`].
    pub binary: Vec<BinaryFile>,
}

/// A binary file changed by a [`CleanCommit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFile {
    /// Path in the parent commit; `None` for created files.
    pub old_path: Option<String>,
    /// Path in the commit itself.
    pub new_path: String,
}

/// Result of sanitizing a series.
#[derive(Debug, Clone, Default)]
pub struct Sanitized {
    /// Commits to apply, in order.
    pub commits: Vec<CleanCommit>,
    /// Paths dropped by the denylist.
    pub dropped_paths: Vec<String>,
    /// Subjects of commits that became empty.
    pub dropped_commits: Vec<String>,
    /// Number of message lines removed (trailers, routine lines).
    pub stripped_lines: usize,
    /// Telltales that need the implementer's attention.
    pub findings: Vec<Finding>,
}

/// Compiled sanitizer policy.
#[derive(Debug, Clone)]
pub struct Policy {
    deny_paths: PathMatcher,
    trailers: Vec<String>,
    strip_lines: Vec<Regex>,
    scanner: Scanner,
    filler: Vec<Regex>,
    heading: Regex,
    bold: Regex,
    max_findings: usize,
    /// Caps used when cleaning prose.
    pub caps: Caps,
}

/// Length caps for prose crossing the boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// MR description.
    pub description: usize,
    /// Review comment or summary.
    pub comment: usize,
    /// Implementer reply note.
    pub note: usize,
}

impl Policy {
    /// Compiles a policy from configuration.
    pub fn new(cfg: &SanitizerConfig) -> Result<Self> {
        let regexes = |patterns: &[String]| -> Result<Vec<Regex>> {
            patterns
                .iter()
                .map(|p| {
                    Regex::new(&format!("(?i){p}"))
                        .map_err(|e| Error::Config(format!("bad pattern `{p}`: {e}")))
                })
                .collect()
        };
        Ok(Self {
            deny_paths: PathMatcher::new(&cfg.deny_paths)?,
            trailers: cfg
                .strip_trailers
                .iter()
                .map(|t| t.trim().to_ascii_lowercase())
                .collect(),
            strip_lines: regexes(&cfg.strip_lines)?,
            scanner: Scanner::new(&cfg.telltales, &cfg.allow)?,
            filler: regexes(&cfg.filler)?,
            heading: Regex::new(r"^\s{0,3}#{1,6}\s+").map_err(|e| Error::Config(e.to_string()))?,
            bold: Regex::new(r"\*\*([^*\n]+)\*\*").map_err(|e| Error::Config(e.to_string()))?,
            max_findings: cfg.max_findings.max(1),
            caps: Caps {
                description: cfg.max_description_chars,
                comment: cfg.max_comment_chars,
                note: cfg.max_note_chars,
            },
        })
    }

    /// The telltale scanner.
    pub fn scanner(&self) -> &Scanner {
        &self.scanner
    }

    /// True when `path` may be shown to the other side: it is not on the
    /// denylist and contains no telltale.
    pub fn path_ok(&self, path: &str) -> bool {
        self.deny_paths.matches(path).is_none() && self.scanner.first(path).is_none()
    }

    /// Applies the denylist, cleans messages and scans everything that would
    /// cross. Commits left without changes are dropped.
    pub fn sanitize(&self, series: &Series) -> Sanitized {
        let mut out = Sanitized::default();
        for (n, commit) in series.commits.iter().enumerate() {
            let mut diff = Vec::new();
            let mut binary = Vec::new();
            let mut file_findings = Vec::new();
            for file in &commit.files {
                if let Some(path) = file.paths().find(|p| self.deny_paths.matches(p).is_some()) {
                    out.dropped_paths.push(path.to_owned());
                    continue;
                }
                if file.binary
                    && let Some(new_path) = &file.new_path
                {
                    binary.push(BinaryFile {
                        old_path: file.old_path.clone(),
                        new_path: new_path.clone(),
                    });
                }
                if let Some(path) = &file.new_path {
                    for term in self.scanner.hits(path) {
                        file_findings.push(Finding {
                            location: format!("{path} (file name)"),
                            problem: banned(term),
                        });
                    }
                }
                for added in &file.added {
                    for term in self.scanner.hits(&added.text) {
                        file_findings.push(Finding {
                            location: format!("{}:{}", file.display_path(), added.line),
                            problem: banned(term),
                        });
                    }
                }
                diff.extend_from_slice(&file.raw);
            }
            if diff.is_empty() {
                out.dropped_commits.push(commit.subject.clone());
                continue;
            }
            out.findings.extend(file_findings);

            let (message, stripped) = self.clean_message(&commit.subject, &commit.body);
            out.stripped_lines += stripped;
            let label = format!(
                "commit {} message (\"{}\")",
                n + 1,
                truncate_chars(&commit.subject, 60)
            );
            if commit.subject.trim().is_empty() {
                out.findings.push(Finding {
                    location: label.clone(),
                    problem: "empty subject line".to_owned(),
                });
            }
            for term in self.scanner.hits(&message) {
                out.findings.push(Finding {
                    location: label.clone(),
                    problem: banned(term),
                });
            }
            if let Some(first) = message.lines().nth(2)
                && looks_like_mail_header(first)
            {
                out.findings.push(Finding {
                    location: label.clone(),
                    problem: "body starts with a mail header line".to_owned(),
                });
            }
            out.commits.push(CleanCommit {
                original: commit.original.clone(),
                date: commit.date.clone(),
                message,
                diff,
                binary,
            });
        }
        out
    }

    /// Scans the content of a binary file at `path`. Only printable runs of
    /// at least [`MIN_TEXT_RUN`] characters are read (like `strings`), so a
    /// telltale in a string table, or in a text file that the implementer's
    /// git config marks as binary, is found, while short patterns rarely
    /// match random bytes of compressed data. Only terms that occur more
    /// often than in `old` (the parent version) are reported, so a binary
    /// that already mentioned a term does not fail every round.
    pub fn scan_blob(&self, path: &str, new: &[u8], old: Option<&[u8]>) -> Vec<Finding> {
        let before = old
            .map(|old| self.term_counts(&text_runs(old)))
            .unwrap_or_default();
        self.term_counts(&text_runs(new))
            .into_iter()
            .filter(|(term, n, _)| {
                let had = before
                    .iter()
                    .find(|(t, ..)| t == term)
                    .map_or(0, |&(_, n, _)| n);
                *n > had
            })
            .map(|(_, _, shown)| Finding {
                location: format!("{path} (binary content)"),
                problem: banned(&shown),
            })
            .collect()
    }

    /// A finding for a binary file too large to scan.
    pub fn oversized_blob(&self, path: &str, size: u64, limit: u64) -> Finding {
        Finding {
            location: format!("{path} (binary content)"),
            problem: format!("{size} bytes, over the {limit}-byte limit for binary files"),
        }
    }

    /// Telltale hits grouped case-insensitively: `(term, count, first
    /// spelling)`, in order of first appearance.
    fn term_counts(&self, text: &str) -> Vec<(String, usize, String)> {
        let mut counts: Vec<(String, usize, String)> = Vec::new();
        for hit in self.scanner.hits(text) {
            let term = hit.to_lowercase();
            match counts.iter_mut().find(|(t, ..)| *t == term) {
                Some((_, n, _)) => *n += 1,
                None => counts.push((term, 1, hit.to_owned())),
            }
        }
        counts
    }

    /// Removes configured trailers and routine lines; normalizes whitespace.
    /// Returns the full message and how many lines were removed.
    fn clean_message(&self, subject: &str, body: &str) -> (String, usize) {
        let mut stripped = 0;
        let kept = body.lines().filter(|line| {
            let drop = self.is_stripped_trailer(line)
                || self.strip_lines.iter().any(|re| re.is_match(line));
            stripped += usize::from(drop);
            !drop
        });
        let body = collapse_blank_lines(kept);
        let subject = subject.trim();
        let message = if body.is_empty() {
            format!("{subject}\n")
        } else {
            format!("{subject}\n\n{body}\n")
        };
        (message, stripped)
    }

    fn is_stripped_trailer(&self, line: &str) -> bool {
        line.split_once(':').is_some_and(|(key, _)| {
            let key = key.trim().to_ascii_lowercase();
            !key.is_empty() && !key.contains(char::is_whitespace) && self.trailers.contains(&key)
        })
    }

    /// Cleans prose that crosses the boundary: removes emoji, drops lines
    /// with telltales, strips Markdown headings and bold, caps the length.
    pub fn clean_prose(&self, text: &str, max_chars: usize) -> String {
        let lines: Vec<String> = text
            .lines()
            .map(strip_emoji)
            .filter(|line| self.scanner.first(line).is_none())
            .map(|line| {
                let line = self.heading.replace(&line, "");
                self.bold.replace_all(&line, "$1").into_owned()
            })
            .collect();
        let joined = collapse_blank_lines(lines.iter().map(String::as_str));
        truncate_chars(&joined, max_chars)
    }

    /// Like [`Policy::clean_prose`], first removing leading filler such as
    /// "Great catch!".
    pub fn clean_note(&self, text: &str, max_chars: usize) -> String {
        let mut rest = text.trim();
        loop {
            let before = rest.len();
            for re in &self.filler {
                if let Some(m) = re.find(rest) {
                    rest = rest[m.end()..].trim_start();
                }
            }
            if rest.len() == before {
                break;
            }
        }
        self.clean_prose(rest, max_chars)
    }

    /// Renders findings as a CI-style report.
    pub fn lint_report(&self, findings: &[Finding]) -> String {
        let mut lines: Vec<String> = findings
            .iter()
            .take(self.max_findings)
            .map(|f| format!("  {}: {}", f.location, f.problem))
            .collect();
        if findings.len() > self.max_findings {
            lines.push(format!(
                "  ... and {} more",
                findings.len() - self.max_findings
            ));
        }
        lines.join("\n")
    }
}

fn banned(term: &str) -> String {
    format!("banned word \"{term}\"")
}

/// Shortest run of printable characters scanned in binary content.
pub const MIN_TEXT_RUN: usize = 8;

/// The printable runs of `bytes` that are at least [`MIN_TEXT_RUN`]
/// characters long, one per line. Tabs and line breaks count as printable,
/// so a text file comes back whole.
fn text_runs(bytes: &[u8]) -> String {
    let mut out = String::new();
    let mut run = String::new();
    let mut len = 0;
    for c in String::from_utf8_lossy(bytes).chars() {
        let printable = c != char::REPLACEMENT_CHARACTER
            && (!c.is_control() || matches!(c, '\t' | '\n' | '\r'));
        if printable {
            run.push(c);
            len += 1;
            continue;
        }
        if len >= MIN_TEXT_RUN {
            out.push_str(&run);
            out.push('\n');
        }
        run.clear();
        len = 0;
    }
    if len >= MIN_TEXT_RUN {
        out.push_str(&run);
    }
    out
}

/// In-body `From:`/`Subject:`/`Date:` lines would confuse mail-based tools.
fn looks_like_mail_header(line: &str) -> bool {
    line.split_once(':').is_some_and(|(key, _)| {
        matches!(
            key.to_ascii_lowercase().as_str(),
            "from" | "subject" | "date"
        )
    })
}

/// True for pictographic emoji and their joiners/modifiers.
fn is_emoji(c: char) -> bool {
    matches!(
        u32::from(c),
        0x1F000..=0x1FAFF
            | 0x2600..=0x27BF
            | 0x2B00..=0x2BFF
            | 0xFE00..=0xFE0F
            | 0x200D
            | 0x20E3
            | 0xE0020..=0xE007F
    )
}

/// Removes emoji together with one space that follows them, so
/// "\u{2705} Done" becomes "Done" while indentation is preserved.
fn strip_emoji(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut after_emoji = false;
    for c in line.chars() {
        if is_emoji(c) {
            after_emoji = true;
        } else if after_emoji && c == ' ' {
            after_emoji = false;
        } else {
            after_emoji = false;
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch::parse;

    fn policy() -> Policy {
        Policy::new(&SanitizerConfig::default()).expect("defaults compile")
    }

    fn series(body: &str, diff: &str) -> Series {
        let input = format!(
            "From c9686ec616cc3bca5f5caac480ae9af7357b7db5 Mon Sep 17 00:00:00 2001\nFrom: Dev <dev@x>\nDate: Tue, 1 Dec 2026 12:35:41 -0300\nSubject: [PATCH] Add parser\n\n{body}---\n stat\n\n{diff}"
        );
        parse(input.as_bytes()).expect("test patch parses")
    }

    const CODE: &str = "diff --git a/src/p.rs b/src/p.rs\n--- a/src/p.rs\n+++ b/src/p.rs\n@@ -1 +1,2 @@\n a\n+fn parse() {}\n";
    const AGENTS: &str = "diff --git a/AGENTS.md b/AGENTS.md\nnew file mode 100644\n--- /dev/null\n+++ b/AGENTS.md\n@@ -0,0 +1 @@\n+Use Copilot\n";

    #[test]
    fn strips_trailers_and_denylisted_files() {
        let s = series(
            "Explain why.\n\n\n\u{1F916} Generated with a tool\nCo-authored-by: Copilot <c@x>\nSigned-off-by: Alex <a@x>\n",
            &format!("{CODE}{AGENTS}"),
        );
        let out = policy().sanitize(&s);
        assert!(out.findings.is_empty(), "{:?}", out.findings);
        assert_eq!(out.dropped_paths, ["AGENTS.md"]);
        assert_eq!(out.stripped_lines, 2);
        let c = &out.commits[0];
        assert_eq!(
            c.message,
            "Add parser\n\nExplain why.\n\nSigned-off-by: Alex <a@x>\n"
        );
        assert_eq!(c.diff, CODE.as_bytes());
    }

    #[test]
    fn commits_left_empty_are_dropped() {
        let out = policy().sanitize(&series("", AGENTS));
        assert!(out.commits.is_empty());
        assert_eq!(out.dropped_commits, ["Add parser"]);
        // The denylisted file's content is not scanned.
        assert!(out.findings.is_empty());
    }

    #[test]
    fn telltales_become_findings() {
        let diff = "diff --git a/src/claude.rs b/src/claude.rs\nnew file mode 100644\n--- /dev/null\n+++ b/src/claude.rs\n@@ -0,0 +1,2 @@\n+// suggested by ChatGPT\n+fn ok() {}\n";
        let out = policy().sanitize(&series("Written with OpenCode help.\n", diff));
        let shown: Vec<String> = out
            .findings
            .iter()
            .map(|f| format!("{}: {}", f.location, f.problem))
            .collect();
        assert_eq!(
            shown,
            [
                "src/claude.rs (file name): banned word \"claude\"",
                "src/claude.rs:1: banned word \"ChatGPT\"",
                "commit 1 message (\"Add parser\"): banned word \"OpenCode\"",
            ]
        );
        assert!(
            policy()
                .lint_report(&out.findings)
                .contains("src/claude.rs:1")
        );
    }

    #[test]
    fn in_body_mail_headers_are_flagged() {
        let out = policy().sanitize(&series("From: Someone <s@x>\n", CODE));
        assert_eq!(out.findings.len(), 1);
        assert!(out.findings[0].problem.contains("mail header"));
    }

    #[test]
    fn prose_is_cleaned() {
        let p = policy();
        let text = "## Summary\n\n\u{2705} **Looks good** overall.\nAs an AI, I noticed nothing.\n\n\n- item \u{1F680}\n";
        assert_eq!(
            p.clean_prose(text, 1000),
            "Summary\n\nLooks good overall.\n\n- item"
        );
        assert_eq!(p.clean_prose("abcdef", 4), "abc…");
        assert_eq!(
            p.clean_prose("    let x = 1; \u{2705}", 100),
            "    let x = 1;"
        );
    }

    #[test]
    fn notes_lose_filler() {
        let p = policy();
        assert_eq!(
            p.clean_note(
                "Great catch! You're absolutely right. Fixed the bounds check.",
                100
            ),
            "Fixed the bounds check."
        );
        assert_eq!(
            p.clean_note(
                "Thanks for the review! Kept as is: callers rely on it.",
                100
            ),
            "Kept as is: callers rely on it."
        );
        assert_eq!(
            p.clean_note("Overall this is a solid change. One nit below.", 100),
            "One nit below."
        );
        assert_eq!(p.clean_note("Fixed.", 100), "Fixed.");
        assert_eq!(p.clean_note("You\u{2019}re right, fixed.", 100), "");
    }

    #[test]
    fn lint_report_is_capped() {
        let cfg = SanitizerConfig {
            max_findings: 1,
            ..SanitizerConfig::default()
        };
        let p = Policy::new(&cfg).expect("compiles");
        let f = Finding {
            location: "a:1".into(),
            problem: "x".into(),
        };
        assert_eq!(p.lint_report(&[f.clone(), f]), "  a:1: x\n  ... and 1 more");
    }

    #[test]
    fn path_ok_rejects_denied_and_telltale_paths() {
        let p = policy();
        assert!(p.path_ok("src/parse.rs"));
        assert!(!p.path_ok("AGENTS.md"));
        assert!(!p.path_ok("docs/.claude/notes.md"));
        assert!(!p.path_ok("src/copilot_helper.rs"));
    }

    #[test]
    fn binary_sections_are_listed_for_a_content_scan() {
        let diff = "diff --git a/logo.png b/logo.png\nnew file mode 100644\nindex 0000000..8876800\nGIT binary patch\nliteral 5\nMcmZQzOv=my00M6TI{*Lx\n\nliteral 0\nHcmV?d00001\n\n";
        let out = policy().sanitize(&series("", &format!("{CODE}{diff}")));
        assert!(out.findings.is_empty(), "{:?}", out.findings);
        assert_eq!(
            out.commits[0].binary,
            [BinaryFile {
                old_path: None,
                new_path: "logo.png".to_owned()
            }]
        );
    }

    #[test]
    fn binary_content_is_scanned_for_new_telltales() {
        let p = policy();
        let blob = b"\x89PNG\x00\x01tEXtSoftware\x00Drawn by Copilot\x00\xff\xfe";
        let shown: Vec<String> = p
            .scan_blob("logo.png", blob, None)
            .iter()
            .map(|f| format!("{}: {}", f.location, f.problem))
            .collect();
        assert_eq!(
            shown,
            ["logo.png (binary content): banned word \"Copilot\""]
        );

        // Terms the parent version already had are not reported again,
        // but a further occurrence is.
        assert!(p.scan_blob("logo.png", blob, Some(blob)).is_empty());
        let more = [&blob[..], b"\x00copilot again\x00"].concat();
        assert_eq!(p.scan_blob("logo.png", &more, Some(blob)).len(), 1);

        // Short runs are noise in compressed data; text marked binary is
        // scanned whole.
        assert!(
            p.scan_blob("x.bin", b"\x00\x01gpt\x02\xff", None)
                .is_empty()
        );
        let text = b"fn main() {}\n// LLM wrote this\n";
        assert_eq!(p.scan_blob("main.rs", text, None).len(), 1);
    }

    #[test]
    fn text_runs_keep_long_printable_stretches() {
        assert_eq!(
            text_runs(b"\x00abc\x01long enough\x02\tline\none\n"),
            "long enough\n\tline\none\n"
        );
        assert_eq!(text_runs("ünï code here".as_bytes()), "ünï code here");
        assert_eq!(text_runs(b""), "");
    }
}
