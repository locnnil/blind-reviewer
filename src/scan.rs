//! The telltale-word scanner: finds words that would reveal which tools are
//! on either side of the loop.

use regex::Regex;

use crate::error::{Error, Result};

/// Default telltale patterns (case-insensitive regular expressions).
pub const DEFAULT_TELLTALES: &[&str] = &[
    r"copilot",
    r"\bopen[-_ ]?code",
    r"claude",
    r"\bopus\b",
    r"anthropic",
    r"openai",
    r"chat[-_ ]?gpt",
    r"\bgpt",
    r"\bllms?\b",
    r"\bas an ai\b",
    r"\b(?:ai|language) model\b",
    r"\bai[- ](?:generated|assisted)\b",
    r"\bgenerated (?:with|by)\b",
    "\u{1F916}",
];

/// Matches telltale words, ignoring hits fully covered by an allow pattern.
#[derive(Debug, Clone)]
pub struct Scanner {
    deny: Vec<Regex>,
    allow: Vec<Regex>,
}

impl Scanner {
    /// Compiles deny and allow patterns (both case-insensitive).
    pub fn new<S: AsRef<str>>(deny: &[S], allow: &[S]) -> Result<Self> {
        Ok(Self {
            deny: compile(deny)?,
            allow: compile(allow)?,
        })
    }

    /// All non-allowed hits in `text`, in order of appearance.
    pub fn hits<'t>(&self, text: &'t str) -> Vec<&'t str> {
        let allowed: Vec<(usize, usize)> = self
            .allow
            .iter()
            .flat_map(|re| re.find_iter(text).map(|m| (m.start(), m.end())))
            .collect();
        let mut hits: Vec<(usize, &'t str)> = self
            .deny
            .iter()
            .flat_map(|re| re.find_iter(text))
            .filter(|m| !allowed.iter().any(|&(s, e)| s <= m.start() && m.end() <= e))
            .map(|m| (m.start(), m.as_str()))
            .collect();
        hits.sort_by_key(|&(start, _)| start);
        hits.dedup_by_key(|&mut (start, _)| start);
        hits.into_iter().map(|(_, s)| s).collect()
    }

    /// First non-allowed hit in `text`.
    pub fn first<'t>(&self, text: &'t str) -> Option<&'t str> {
        self.hits(text).into_iter().next()
    }
}

/// Compiles patterns with a case-insensitive flag.
fn compile<S: AsRef<str>>(patterns: &[S]) -> Result<Vec<Regex>> {
    patterns
        .iter()
        .map(|p| {
            let p = p.as_ref();
            Regex::new(&format!("(?i){p}"))
                .map_err(|e| Error::Config(format!("bad pattern `{p}`: {e}")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defaults() -> Scanner {
        Scanner::new(DEFAULT_TELLTALES, &[]).expect("defaults compile")
    }

    #[test]
    fn finds_tool_names_in_any_case() {
        let s = defaults();
        assert_eq!(s.hits("Fixed per COPILOT hint"), ["COPILOT"]);
        assert_eq!(s.hits("asked Claude and OpenCode"), ["Claude", "OpenCode"]);
        assert_eq!(s.hits("// copilot_token = x"), ["copilot"]);
        assert_eq!(s.first("open code review"), Some("open code"));
        assert_eq!(s.first("GPT-6 Astra"), Some("GPT"));
        assert_eq!(s.first("ChatGPT"), Some("ChatGPT"));
        assert_eq!(
            s.first("\u{1F916} Generated with a tool"),
            Some("\u{1F916}")
        );
        assert_eq!(s.first("As an AI language model"), Some("As an AI"));
    }

    #[test]
    fn ignores_ordinary_words() {
        let s = defaults();
        for text in [
            "reopen code paths",
            "magnum opuses",
            "gpio pins",
            "generated code",
            "fill models",
            "helm chart",
        ] {
            assert!(s.hits(text).is_empty(), "{text}");
        }
    }

    #[test]
    fn allow_patterns_cover_hits() {
        let s =
            Scanner::new(DEFAULT_TELLTALES, &[r"libopus\b", r"\bopus codec"]).expect("compiles");
        assert!(s.hits("link against the opus codec").is_empty());
        assert_eq!(s.hits("opus codec, by Opus"), ["Opus"]);
    }

    #[test]
    fn bad_pattern_is_a_config_error() {
        assert!(matches!(Scanner::new(&["("], &[]), Err(Error::Config(_))));
    }
}
