//! Gitignore-style path patterns for the sanitizer's denylist.
//!
//! Rules (all case-insensitive):
//! - `*` and `?` never cross `/`; `**` spans any number of directories.
//! - A pattern without an inner `/` matches any path component (`AGENTS.md`
//!   also drops `docs/AGENTS.md`).
//! - A pattern with an inner `/` is anchored at the repository root.
//! - A trailing `/` matches directories only; a matched directory covers
//!   everything below it.

use regex::Regex;

use crate::error::{Error, Result};

/// A compiled set of path patterns.
#[derive(Debug, Clone)]
pub struct PathMatcher {
    patterns: Vec<(String, Regex)>,
}

impl PathMatcher {
    /// Compiles `patterns`.
    pub fn new<S: AsRef<str>>(patterns: &[S]) -> Result<Self> {
        let patterns = patterns
            .iter()
            .map(|p| {
                let p = p.as_ref();
                let re = Regex::new(&glob_to_regex(p)?)
                    .map_err(|e| Error::Config(format!("bad path pattern `{p}`: {e}")))?;
                Ok((p.to_owned(), re))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { patterns })
    }

    /// Returns the first pattern that matches `path` (relative, `/`-separated).
    pub fn matches(&self, path: &str) -> Option<&str> {
        self.patterns
            .iter()
            .find(|(_, re)| re.is_match(path))
            .map(|(p, _)| p.as_str())
    }
}

/// Translates one glob into an anchored regular expression.
fn glob_to_regex(pattern: &str) -> Result<String> {
    let trimmed = pattern.trim();
    let dir_only = trimmed.ends_with('/');
    let body = trimmed.trim_end_matches('/');
    let anchored = body.contains('/');
    let body = body.trim_start_matches('/');
    if body.is_empty() {
        return Err(Error::Config(format!("empty path pattern `{pattern}`")));
    }

    let mut re = String::from("(?i)^");
    if !anchored {
        re.push_str("(?:.*/)?");
    }
    let comps: Vec<&str> = body.split('/').collect();
    for (i, comp) in comps.iter().enumerate() {
        let last = i + 1 == comps.len();
        if *comp == "**" {
            re.push_str(if last { ".*" } else { "(?:.*/)?" });
            continue;
        }
        let mut buf = [0u8; 4];
        for c in comp.chars() {
            match c {
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                _ => re.push_str(&regex::escape(c.encode_utf8(&mut buf))),
            }
        }
        if !last {
            re.push('/');
        }
    }
    re.push_str(if dir_only { "/.*$" } else { "(?:/.*)?$" });
    Ok(re)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(patterns: &[&str]) -> PathMatcher {
        PathMatcher::new(patterns).expect("valid patterns")
    }

    #[test]
    fn unanchored_names_match_any_component() {
        let pm = m(&["AGENTS.md", "plan.md"]);
        assert_eq!(pm.matches("AGENTS.md"), Some("AGENTS.md"));
        assert_eq!(pm.matches("sub/dir/agents.md"), Some("AGENTS.md"));
        assert_eq!(pm.matches("docs/plan.md"), Some("plan.md"));
        assert_eq!(pm.matches("AGENTS.md.bak"), None);
        assert_eq!(pm.matches("myAGENTS.md"), None);
    }

    #[test]
    fn directory_patterns_cover_subtrees() {
        let pm = m(&[".opencode/", ".workshop/"]);
        assert!(pm.matches(".opencode/agents/review.md").is_some());
        assert!(pm.matches("nested/.workshop/dev.yaml").is_some());
        // A file with the directory's name is not a directory.
        assert!(pm.matches(".opencode").is_none());
    }

    #[test]
    fn anchored_patterns_and_double_star() {
        let pm = m(&[
            ".github/copilot-instructions.md",
            ".github/instructions/**",
            "**/secrets/*.key",
        ]);
        assert!(pm.matches(".github/copilot-instructions.md").is_some());
        assert!(pm.matches("x/.github/copilot-instructions.md").is_none());
        assert!(
            pm.matches(".github/instructions/a/b.instructions.md")
                .is_some()
        );
        assert!(pm.matches("secrets/a.key").is_some());
        assert!(pm.matches("deep/secrets/a.key").is_some());
        assert!(pm.matches("deep/secrets/sub/a.key").is_none());
    }

    #[test]
    fn wildcards_stay_within_components() {
        let pm = m(&["copilot-session-*.md"]);
        assert!(pm.matches("copilot-session-123.md").is_some());
        assert!(pm.matches("logs/Copilot-Session-x.md").is_some());
        assert!(pm.matches("copilot-session-a/b.md").is_none());
    }

    #[test]
    fn regex_metacharacters_are_literal() {
        let pm = m(&["a+b(1).md"]);
        assert!(pm.matches("a+b(1).md").is_some());
        assert!(pm.matches("aab1.md").is_none());
    }

    #[test]
    fn empty_pattern_is_rejected() {
        assert!(PathMatcher::new(&["/"]).is_err());
    }
}
