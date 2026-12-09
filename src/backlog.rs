//! Splits a Markdown backlog (many tickets in one file) into the `<ID>.md`
//! files that [`MarkdownDir`](crate::ticket::MarkdownDir) reads.
//!
//! A ticket is an ATX heading (`#` to `######`, outside fenced code) whose
//! first word is an id matching the selection's pattern in full, such as
//! `## ABC-12 - Retry failed uploads`. Its section runs to the next
//! heading of the same or a higher level; ticket headings nested in another
//! ticket's section stay part of it. Context sections, such as a shared
//! background, are appended to every ticket so that each file stands alone:
//! the ticket text is all the context the agents are given.

use std::io::ErrorKind;
use std::path::Path;

use regex::Regex;

use crate::error::{Error, Result};
use crate::ticket::valid_id;
use crate::util::write_atomic;

/// What to take from a backlog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Regular expression a ticket id must match in full, e.g. `ABC-\d+`.
    pub id: String,
    /// Headings (matched case-insensitively) whose sections are appended to
    /// every ticket, in this order.
    pub context: Vec<String>,
    /// Ticket ids to leave out; each must be in the backlog.
    pub exclude: Vec<String>,
}

/// One ticket file, ready to be written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketFile {
    /// Ticket id, also the file stem.
    pub id: String,
    /// `# <ID>: <title>`, the ticket's section, then the context sections.
    pub text: String,
}

/// What [`write()`] did with one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The file was new.
    Created,
    /// The file already had this content.
    Unchanged,
    /// The file had other content and was overwritten.
    Replaced,
}

impl Outcome {
    /// Label for the command's output.
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Unchanged => "unchanged",
            Self::Replaced => "replaced",
        }
    }
}

/// An ATX heading outside fenced code; its section ends at line `end`.
#[derive(Debug)]
struct Heading<'a> {
    line: usize,
    end: usize,
    level: usize,
    text: &'a str,
}

/// A ticket heading found in the backlog.
#[derive(Debug)]
struct Found<'a> {
    id: &'a str,
    title: &'a str,
    line: usize,
    end: usize,
}

/// Cuts the selected tickets out of `backlog`, in backlog order.
pub fn split(backlog: &str, sel: &Selection) -> Result<Vec<TicketFile>> {
    let id_re = Regex::new(&format!("^(?:{})$", sel.id))
        .map_err(|e| Error::Ticket(format!("bad id pattern `{}`: {e}", sel.id)))?;
    let lines: Vec<&str> = backlog.lines().collect();
    let heads = headings(&lines);

    let mut found: Vec<Found> = Vec::new();
    let mut inside_until = 0;
    for h in &heads {
        if h.line < inside_until {
            continue;
        }
        let Some((id, title)) = ticket_heading(h.text, &id_re) else {
            continue;
        };
        if !valid_id(id) {
            return Err(Error::Ticket(format!(
                "line {}: `{id}` is not a usable ticket id",
                h.line + 1
            )));
        }
        if title.is_empty() {
            return Err(Error::Ticket(format!(
                "line {}: ticket {id} has no title",
                h.line + 1
            )));
        }
        if found.iter().any(|f| f.id == id) {
            return Err(Error::Ticket(format!(
                "line {}: ticket {id} appears twice",
                h.line + 1
            )));
        }
        found.push(Found {
            id,
            title,
            line: h.line,
            end: h.end,
        });
        inside_until = h.end;
    }
    if found.is_empty() {
        return Err(Error::Ticket(format!(
            "no heading starts with an id matching `{}`",
            sel.id
        )));
    }
    if let Some(missing) = sel
        .exclude
        .iter()
        .find(|x| !found.iter().any(|f| f.id == x.as_str()))
    {
        return Err(Error::Ticket(format!(
            "excluded ticket {missing} is not in the backlog"
        )));
    }

    let mut context = Vec::with_capacity(sel.context.len());
    for name in &sel.context {
        let wanted = name.trim().to_lowercase();
        let mut matching = heads.iter().filter(|h| h.text.to_lowercase() == wanted);
        let h = matching
            .next()
            .ok_or_else(|| Error::Ticket(format!("no heading `{}` in the backlog", name.trim())))?;
        if matching.next().is_some() {
            return Err(Error::Ticket(format!(
                "more than one heading `{}` in the backlog",
                name.trim()
            )));
        }
        if let Some(t) = found.iter().find(|t| t.line < h.end && h.line < t.end) {
            return Err(Error::Ticket(format!(
                "context section `{}` overlaps ticket {}",
                name.trim(),
                t.id
            )));
        }
        context.push(block(lines.get(h.line..h.end).unwrap_or_default()));
    }

    Ok(found
        .iter()
        .filter(|f| !sel.exclude.iter().any(|x| x == f.id))
        .map(|f| {
            let mut text = format!("# {}: {}\n", f.id, f.title);
            let body = block(lines.get(f.line + 1..f.end).unwrap_or_default());
            for part in std::iter::once(&body).chain(&context) {
                if !part.is_empty() {
                    text.push('\n');
                    text.push_str(part);
                    text.push('\n');
                }
            }
            TicketFile {
                id: f.id.to_owned(),
                text,
            }
        })
        .collect())
}

/// Writes `files` into `dir` as `<ID>.md`. Files whose content differs are
/// only overwritten with `force`; without it nothing is written at all.
pub fn write(dir: &Path, files: &[TicketFile], force: bool) -> Result<Vec<Outcome>> {
    let path = |f: &TicketFile| dir.join(format!("{}.md", f.id));
    let outcomes = files
        .iter()
        .map(|f| match std::fs::read(path(f)) {
            Ok(old) if old == f.text.as_bytes() => Ok(Outcome::Unchanged),
            Ok(_) => Ok(Outcome::Replaced),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Outcome::Created),
            Err(e) => Err(Error::from(e)),
        })
        .collect::<Result<Vec<_>>>()?;
    let changed: Vec<&str> = files
        .iter()
        .zip(&outcomes)
        .filter(|(_, o)| **o == Outcome::Replaced)
        .map(|(f, _)| f.id.as_str())
        .collect();
    if !force && !changed.is_empty() {
        return Err(Error::Ticket(format!(
            "these tickets already exist with other text (overwrite them with --force): {}",
            changed.join(", ")
        )));
    }
    for (f, outcome) in files.iter().zip(&outcomes) {
        if *outcome != Outcome::Unchanged {
            write_atomic(&path(f), f.text.as_bytes())?;
        }
    }
    Ok(outcomes)
}

/// The ATX headings of `lines`, skipping fenced code blocks.
fn headings<'a>(lines: &[&'a str]) -> Vec<Heading<'a>> {
    let mut heads: Vec<Heading<'a>> = Vec::new();
    let mut open: Option<(char, usize)> = None;
    for (i, line) in lines.iter().enumerate() {
        if let Some((ch, n)) = open {
            if fence(line).is_some_and(|(c, m, rest)| c == ch && m >= n && rest.trim().is_empty()) {
                open = None;
            }
            continue;
        }
        if let Some((ch, n, info)) = fence(line)
            && (ch == '~' || !info.contains('`'))
        {
            open = Some((ch, n));
            continue;
        }
        if let Some((level, text)) = atx(line) {
            heads.push(Heading {
                line: i,
                end: lines.len(),
                level,
                text,
            });
        }
    }
    for i in 0..heads.len() {
        let (done, rest) = heads.split_at_mut(i + 1);
        if let Some(h) = done.last_mut()
            && let Some(next) = rest.iter().find(|n| n.level <= h.level)
        {
            h.end = next.line;
        }
    }
    heads
}

/// A fence line (up to three spaces of indent, then at least three
/// backticks or tildes): its character, length and the rest of the line.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let ch = rest.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let n = rest.chars().take_while(|&c| c == ch).count();
    (n >= 3).then(|| (ch, n, rest.get(n..).unwrap_or_default()))
}

/// An ATX heading's level and text, without the optional closing `#`s.
fn atx(line: &str) -> Option<(usize, &str)> {
    let rest = line.trim_start_matches(' ');
    if line.len() - rest.len() > 3 {
        return None;
    }
    let level = rest.bytes().take_while(|&b| b == b'#').count();
    let after = rest.get(level..)?;
    if !(1..=6).contains(&level) || !(after.is_empty() || after.starts_with([' ', '\t'])) {
        return None;
    }
    let text = after.trim();
    let open = text.trim_end_matches('#');
    let text = if open.is_empty() {
        open
    } else if open.len() < text.len() && open.ends_with([' ', '\t']) {
        open.trim_end()
    } else {
        text
    };
    Some((level, text))
}

/// `ABC-12 - Title` (or `:` or a dash) as id and title, when the first
/// word matches `id` in full.
fn ticket_heading<'a>(text: &'a str, id: &Regex) -> Option<(&'a str, &'a str)> {
    let (word, rest) = text.split_once([' ', '\t']).unwrap_or((text, ""));
    let word = word.strip_suffix(':').unwrap_or(word);
    id.is_match(word).then(|| {
        let title = rest
            .trim_start()
            .trim_start_matches(['-', ':', '\u{2013}', '\u{2014}'])
            .trim();
        (word, title)
    })
}

/// Joins `lines` without leading blank lines or trailing blank lines and
/// thematic breaks (`---` between tickets).
fn block(lines: &[&str]) -> String {
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty() && !is_break(l))
        .map_or(start, |i| i + 1);
    lines.get(start..end).unwrap_or_default().join("\n")
}

/// A thematic break: three or more `-`, `*` or `_`, optionally spaced.
fn is_break(line: &str) -> bool {
    let rest = line.trim_start_matches(' ');
    let marks: Vec<char> = rest.chars().filter(|c| !matches!(c, ' ' | '\t')).collect();
    match marks.first() {
        Some(&m @ ('-' | '*' | '_')) => {
            line.len() - rest.len() <= 3 && marks.len() >= 3 && marks.iter().all(|&c| c == m)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ticket::parse_ticket;

    const BACKLOG: &str = "\
# Project backlog

Preamble that is not a ticket.

## Background (shared by all tickets)

The tool is written in Rust.

### Rules

- Output is deterministic.

## Ticket overview

| ID | Ticket |
|----|--------|
| ABC-1 | First |

---

## ABC-1 - Retry uploads

**Type:** Story

```text
## ABC-9 - not a heading inside a fence
```

### Subtasks

ABC-2 **Back off.** Wait longer after each failure.

---

## ABC-3: Parse headers ##

Body of three.

### ABC-4 - nested, stays in ABC-3

## Ticket 10 - Not selected

Other work.
";

    fn sel(context: &[&str], exclude: &[&str]) -> Selection {
        Selection {
            id: r"ABC-\d+".to_owned(),
            context: context.iter().map(|s| (*s).to_owned()).collect(),
            exclude: exclude.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn splits_tickets_and_appends_context() {
        let files = split(
            BACKLOG,
            &sel(
                &["background (shared by all tickets)", "Ticket overview"],
                &[],
            ),
        )
        .expect("splits");
        let ids: Vec<&str> = files.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["ABC-1", "ABC-3"]);
        assert_eq!(
            files[0].text,
            "# ABC-1: Retry uploads\n\n**Type:** Story\n\n```text\n\
             ## ABC-9 - not a heading inside a fence\n```\n\n### Subtasks\n\n\
             ABC-2 **Back off.** Wait longer after each failure.\n\n\
             ## Background (shared by all tickets)\n\nThe tool is written in Rust.\n\n\
             ### Rules\n\n- Output is deterministic.\n\n\
             ## Ticket overview\n\n| ID | Ticket |\n|----|--------|\n| ABC-1 | First |\n"
        );
        let t = parse_ticket(&files[1].id, &files[1].text).expect("parses");
        assert_eq!(t.title, "Parse headers");
        assert!(
            t.description
                .starts_with("Body of three.\n\n### ABC-4 - nested")
        );
        assert!(t.description.ends_with("- Output is deterministic.\n\n## Ticket overview\n\n| ID | Ticket |\n|----|--------|\n| ABC-1 | First |"));
        assert!(!t.description.contains("Ticket 10"));
    }

    #[test]
    fn excludes_and_works_without_context() {
        let files = split(BACKLOG, &sel(&[], &["ABC-1"])).expect("splits");
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].text,
            "# ABC-3: Parse headers\n\nBody of three.\n\n### ABC-4 - nested, stays in ABC-3\n"
        );
    }

    #[test]
    fn title_separators() {
        let text = "## A-1 \u{2013} En dash\n## A-2 -- Double\n## A-3: Colon\n## A-4 Plain words\n";
        let sel = Selection {
            id: "A-[0-9]".to_owned(),
            ..Selection::default()
        };
        let titles: Vec<String> = split(text, &sel)
            .expect("splits")
            .into_iter()
            .map(|f| f.text)
            .collect();
        assert_eq!(
            titles,
            [
                "# A-1: En dash\n",
                "# A-2: Double\n",
                "# A-3: Colon\n",
                "# A-4: Plain words\n"
            ]
        );
    }

    #[test]
    fn rejects_bad_backlogs() {
        let err = |text: &str, sel: &Selection| split(text, sel).expect_err("fails").to_string();
        assert!(err(BACKLOG, &sel(&["Missing"], &[])).contains("no heading `Missing`"));
        assert!(err(BACKLOG, &sel(&[], &["ABC-2"])).contains("ABC-2 is not in the backlog"));
        assert!(err(BACKLOG, &sel(&["Project backlog"], &[])).contains("overlaps ticket ABC-1"));
        assert!(err("## ABC-1 - a\n## ABC-1 - b\n", &sel(&[], &[])).contains("appears twice"));
        assert!(err("## ABC-1 -\n", &sel(&[], &[])).contains("has no title"));
        assert!(
            err("## Notes\n## Notes\n## ABC-1 x\n", &sel(&["notes"], &[]))
                .contains("more than one")
        );
        assert!(
            err(
                BACKLOG,
                &Selection {
                    id: "X-\\d+".to_owned(),
                    ..Selection::default()
                }
            )
            .contains("no heading starts with")
        );
        assert!(
            err(
                BACKLOG,
                &Selection {
                    id: "(".to_owned(),
                    ..Selection::default()
                }
            )
            .contains("bad id pattern")
        );
        assert!(
            err(
                "## a/b x\n",
                &Selection {
                    id: ".+".to_owned(),
                    ..Selection::default()
                }
            )
            .contains("not a usable ticket id")
        );
    }

    #[test]
    fn headings_ignore_fences_and_indented_code() {
        let lines = [
            "# Top",
            "~~~~",
            "# fenced",
            "~~~",
            "still fenced",
            "~~~~~",
            "    # indented code",
            "## Sub ##",
            "#hashtag",
            "####### seven",
            "``` not ` a fence",
            "### Deeper",
            "# Next",
        ];
        let heads = headings(&lines);
        let found: Vec<(usize, &str, usize)> =
            heads.iter().map(|h| (h.level, h.text, h.end)).collect();
        assert_eq!(
            found,
            [
                (1, "Top", 12),
                (2, "Sub", 12),
                (3, "Deeper", 12),
                (1, "Next", 13)
            ]
        );
        assert!(is_break(" - - -"));
        assert!(!is_break("--"));
        assert!(!is_break("-*-"));
    }

    #[test]
    fn writes_only_what_changed() {
        let dir = std::env::temp_dir().join(format!("blind-backlog-{}", std::process::id()));
        let file = |id: &str, text: &str| TicketFile {
            id: id.to_owned(),
            text: text.to_owned(),
        };
        let first = [file("T-1", "# T-1: One\n"), file("T-2", "# T-2: Two\n")];
        assert_eq!(
            write(&dir, &first, false).expect("writes"),
            [Outcome::Created, Outcome::Created]
        );
        let second = [
            file("T-1", "# T-1: One\n"),
            file("T-2", "# T-2: Two, edited\n"),
        ];
        let refused = write(&dir, &second, false).expect_err("refuses");
        assert!(refused.to_string().contains("--force): T-2"));
        let on_disk = std::fs::read_to_string(dir.join("T-2.md")).expect("reads");
        assert_eq!(on_disk, "# T-2: Two\n");
        assert_eq!(
            write(&dir, &second, true).expect("writes"),
            [Outcome::Unchanged, Outcome::Replaced]
        );
        let on_disk = std::fs::read_to_string(dir.join("T-2.md")).expect("reads");
        assert_eq!(on_disk, "# T-2: Two, edited\n");
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
