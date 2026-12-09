//! Ticket sources. v1 reads Markdown files from a directory.

use std::cmp::Ordering;
use std::future::Future;
use std::path::PathBuf;

use crate::error::{Error, Result};

/// A unit of work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ticket {
    /// Identifier such as `ABC-123`.
    pub id: String,
    /// One-line title.
    pub title: String,
    /// Free-form description (Markdown).
    pub description: String,
}

/// Where tickets come from.
pub trait TicketSource: Send + Sync {
    /// All tickets, in processing order.
    fn list(&self) -> impl Future<Output = Result<Vec<Ticket>>> + Send;
}

/// `<ID>.md` files in a directory. The first `# ` heading is the title (a
/// leading `ID:` is dropped); everything after it is the description.
#[derive(Debug, Clone)]
pub struct MarkdownDir {
    dir: PathBuf,
}

impl MarkdownDir {
    /// Source reading from `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
}

impl TicketSource for MarkdownDir {
    async fn list(&self) -> Result<Vec<Ticket>> {
        let mut entries = tokio::fs::read_dir(&self.dir)
            .await
            .map_err(|e| Error::Ticket(format!("cannot read {}: {e}", self.dir.display())))?;
        let mut tickets = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if !tokio::fs::metadata(&path).await?.is_file() {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if id.eq_ignore_ascii_case("readme") {
                continue;
            }
            let text = tokio::fs::read_to_string(&path).await?;
            tickets.push(parse_ticket(id, &text)?);
        }
        tickets.sort_by(|a, b| natural_cmp(&a.id, &b.id));
        Ok(tickets)
    }
}

/// Checks a ticket id: `[A-Za-z0-9][A-Za-z0-9._-]*`, at most 64 characters.
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    id.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Parses a ticket file's content.
pub fn parse_ticket(id: &str, text: &str) -> Result<Ticket> {
    if !valid_id(id) {
        return Err(Error::Ticket(format!("invalid ticket id `{id}`")));
    }
    let mut lines = text.lines().skip_while(|l| l.trim().is_empty());
    let first = lines
        .next()
        .ok_or_else(|| Error::Ticket(format!("ticket {id} is empty")))?;
    let mut title = first.trim().trim_start_matches('#').trim();
    if let Some(rest) = strip_prefix_ci(title, id) {
        let rest = rest.trim_start();
        if let Some(rest) = rest.strip_prefix([':', '-']) {
            title = rest.trim();
        } else if rest.is_empty() {
            title = rest;
        }
    }
    if title.is_empty() {
        return Err(Error::Ticket(format!("ticket {id} has no title")));
    }
    let description = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
    Ok(Ticket {
        id: id.to_owned(),
        title: title.to_owned(),
        description,
    })
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// Orders `ABC-9` before `ABC-10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (trim_zeros(&a[..na]), trim_zeros(&b[..nb]));
                let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let start = digits
        .iter()
        .position(|&d| d != b'0')
        .unwrap_or(digits.len());
    &digits[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_heading_and_description() {
        let t = parse_ticket(
            "ABC-123",
            "\n# ABC-123: Add retries\n\nRetry failed uploads.\n\n- up to 3 times\n",
        )
        .expect("parses");
        assert_eq!(t.title, "Add retries");
        assert_eq!(t.description, "Retry failed uploads.\n\n- up to 3 times");
        let t = parse_ticket("X-1", "Plain title\nbody").expect("parses");
        assert_eq!(
            (t.title.as_str(), t.description.as_str()),
            ("Plain title", "body")
        );
        let t = parse_ticket("X-1", "# X-10 is different").expect("parses");
        assert_eq!(t.title, "X-10 is different");
    }

    #[test]
    fn rejects_bad_tickets() {
        assert!(parse_ticket("../x", "# t").is_err());
        assert!(parse_ticket("X-1", "\n\n").is_err());
        assert!(parse_ticket("X-1", "# X-1:").is_err());
    }

    #[test]
    fn natural_order() {
        let mut ids = vec!["ABC-10", "abc-9", "ABC-009a", "ABC-1", "B-1"];
        ids.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(ids, ["ABC-1", "abc-9", "ABC-009a", "ABC-10", "B-1"]);
    }

    #[tokio::test]
    async fn lists_markdown_files() {
        let dir = std::env::temp_dir().join(format!("blind-tickets-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("T-2.md"), "# Second").expect("write");
        std::fs::write(dir.join("T-10.md"), "# Tenth").expect("write");
        std::fs::write(dir.join("README.md"), "# Not a ticket").expect("write");
        std::fs::write(dir.join("notes.txt"), "ignored").expect("write");
        let tickets = MarkdownDir::new(&dir).list().await.expect("lists");
        let ids: Vec<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["T-2", "T-10"]);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
