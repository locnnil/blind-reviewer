//! Strict parser for `git format-patch --stdout` output produced inside the
//! (untrusted) dev workshop.
//!
//! Only what is parsed here can cross into the trusted clone: commit subject,
//! body and date, plus the raw bytes of each `diff --git` section, which are
//! later fed to `git apply`. Anything that does not fit the expected shape is
//! rejected (fail closed) rather than guessed at.

use crate::error::{Error, Result};

/// Upper bound on commits in one series.
const MAX_COMMITS: usize = 500;
/// Upper bound on file sections in one commit.
const MAX_FILES: usize = 20_000;

/// A parsed patch series.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Series {
    /// Commits in application order.
    pub commits: Vec<Commit>,
}

/// One commit of the series.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commit {
    /// Hash on the `From <sha>` separator line (the implementer's commit).
    pub original: String,
    /// Author date exactly as in the `Date:` header (validated RFC 2822).
    pub date: String,
    /// Decoded subject without the `[PATCH n/m]` prefix.
    pub subject: String,
    /// Message body (between the headers and the `---` separator).
    pub body: String,
    /// File sections.
    pub files: Vec<FileDiff>,
}

/// One `diff --git` section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileDiff {
    /// Pre-image path; `None` for created files.
    pub old_path: Option<String>,
    /// Post-image path; `None` for deleted files.
    pub new_path: Option<String>,
    /// True for `GIT binary patch` sections (content is not scanned).
    pub binary: bool,
    /// Added lines with their post-image line numbers.
    pub added: Vec<AddedLine>,
    /// The exact bytes of the section, ready for `git apply`.
    pub raw: Vec<u8>,
}

impl FileDiff {
    /// Every path the section touches.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.old_path
            .iter()
            .chain(self.new_path.iter())
            .map(String::as_str)
    }

    /// The path to show in reports (post-image if any).
    pub fn display_path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("?")
    }
}

/// An added line inside a hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddedLine {
    /// 1-based line number in the post-image.
    pub line: u32,
    /// Line content without the leading `+` and line ending (lossy UTF-8).
    pub text: String,
}

/// Parses a whole `format-patch --stdout` stream.
pub fn parse(input: &[u8]) -> Result<Series> {
    let lines: Vec<&[u8]> = input.split_inclusive(|&b| b == b'\n').collect();
    let mut p = Parser { lines, pos: 0 };
    p.skip_blank();
    let mut commits = Vec::new();
    while let Some(line) = p.peek() {
        let original = from_line_sha(line)
            .ok_or_else(|| p.error("expected a `From <sha> Mon Sep 17 00:00:00 2001` line"))?;
        p.pos += 1;
        if commits.len() >= MAX_COMMITS {
            return Err(p.error("too many commits in the series"));
        }
        commits.push(p.commit(original)?);
    }
    Ok(Series { commits })
}

/// Cursor over the input lines (each slice keeps its `\n`).
struct Parser<'a> {
    lines: Vec<&'a [u8]>,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a [u8]> {
        self.lines.get(self.pos).copied()
    }

    fn error(&self, msg: &str) -> Error {
        let shown = self
            .peek()
            .map(|l| {
                String::from_utf8_lossy(&l[..l.len().min(80)])
                    .trim_end()
                    .to_owned()
            })
            .unwrap_or_else(|| "<end of input>".to_owned());
        Error::Sanitize(format!("line {}: {msg} (got `{shown}`)", self.pos + 1))
    }

    fn skip_blank(&mut self) {
        while self.peek().is_some_and(|l| eol_trim(l).is_empty()) {
            self.pos += 1;
        }
    }

    fn commit(&mut self, original: String) -> Result<Commit> {
        let headers = self.headers()?;
        let header = |name: &str| {
            headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.trim())
        };
        if let Some(cte) = header("content-transfer-encoding")
            && !matches!(cte.to_ascii_lowercase().as_str(), "7bit" | "8bit")
        {
            return Err(Error::Sanitize(format!(
                "unsupported Content-Transfer-Encoding `{cte}`"
            )));
        }
        if let Some(ct) = header("content-type") {
            check_content_type(ct)?;
        }
        let date = header("date")
            .ok_or_else(|| Error::Sanitize("patch without a Date header".to_owned()))?;
        if !valid_date(date) {
            return Err(Error::Sanitize(format!("unexpected Date header `{date}`")));
        }
        let raw_subject = header("subject")
            .ok_or_else(|| Error::Sanitize("patch without a Subject header".to_owned()))?;
        let subject = clean_subject(&decode_rfc2047(raw_subject)?);

        // Body: everything up to the `---` separator.
        let mut body = Vec::new();
        let mut has_diff = false;
        while let Some(line) = self.peek() {
            if from_line_sha(line).is_some() {
                break;
            }
            self.pos += 1;
            let text = eol_trim(line);
            if text.starts_with(b"---") && text[3..].iter().all(u8::is_ascii_whitespace) {
                has_diff = true;
                break;
            }
            let text = std::str::from_utf8(text)
                .map_err(|_| Error::Sanitize("commit message is not valid UTF-8".to_owned()))?;
            body.push(text);
        }
        let body = body.join("\n");

        let mut files = Vec::new();
        if has_diff {
            // Diffstat (never forwarded), then the file sections.
            while let Some(line) = self.peek() {
                if line.starts_with(b"diff --git ")
                    || from_line_sha(line).is_some()
                    || is_signature(line)
                {
                    break;
                }
                self.pos += 1;
            }
            while let Some(line) = self.peek() {
                if from_line_sha(line).is_some() {
                    break;
                }
                if is_signature(line) {
                    // Signature and anything after it up to the next patch is
                    // ignored, as `git am` does.
                    while self.peek().is_some_and(|l| from_line_sha(l).is_none()) {
                        self.pos += 1;
                    }
                    break;
                }
                if eol_trim(line).is_empty() {
                    self.pos += 1;
                    continue;
                }
                if !line.starts_with(b"diff --git ") {
                    return Err(self.error("unexpected line between file sections"));
                }
                if files.len() >= MAX_FILES {
                    return Err(self.error("too many files in one commit"));
                }
                files.push(self.file()?);
            }
        }
        Ok(Commit {
            original,
            date: date.to_owned(),
            subject,
            body,
            files,
        })
    }

    /// Reads and unfolds the mail headers, consuming the blank separator line.
    fn headers(&mut self) -> Result<Vec<(String, String)>> {
        let mut headers: Vec<(String, String)> = Vec::new();
        loop {
            let line = self
                .peek()
                .ok_or_else(|| self.error("unexpected end of input in headers"))?;
            let text = std::str::from_utf8(eol_trim(line))
                .map_err(|_| self.error("header is not valid UTF-8"))?;
            self.pos += 1;
            if text.is_empty() {
                return Ok(headers);
            }
            if text.starts_with([' ', '\t']) {
                let last = headers.last_mut().ok_or_else(|| {
                    Error::Sanitize("continuation line before any header".to_owned())
                })?;
                last.1.push_str(text);
            } else {
                let (name, value) = text
                    .split_once(':')
                    .ok_or_else(|| Error::Sanitize(format!("malformed header `{text}`")))?;
                headers.push((
                    name.trim().to_ascii_lowercase(),
                    value.trim_start().to_owned(),
                ));
            }
        }
    }

    /// Parses one `diff --git` section.
    fn file(&mut self) -> Result<FileDiff> {
        let start = self.pos;
        let first = self.peek().unwrap_or_default();
        let git_names = parse_git_header(
            eol_trim(first)
                .strip_prefix(b"diff --git ")
                .unwrap_or_default(),
        );
        self.pos += 1;

        let mut renamed_from = None;
        let mut renamed_to = None;
        let mut created = false;
        let mut deleted = false;
        while let Some(line) = self.peek() {
            let text = eol_trim(line);
            if let Some(mode) = strip_any(
                text,
                &[
                    b"old mode ",
                    b"new mode ",
                    b"deleted file mode ",
                    b"new file mode ",
                ],
            ) {
                check_mode(mode)?;
                created |= text.starts_with(b"new file mode ");
                deleted |= text.starts_with(b"deleted file mode ");
            } else if let Some(p) = strip_any(text, &[b"rename from ", b"copy from "]) {
                renamed_from = Some(header_path(p)?);
            } else if let Some(p) = strip_any(text, &[b"rename to ", b"copy to "]) {
                renamed_to = Some(header_path(p)?);
            } else if !(text.starts_with(b"similarity index ")
                || text.starts_with(b"dissimilarity index ")
                || text.starts_with(b"index "))
            {
                break;
            }
            self.pos += 1;
        }

        let mut fd = FileDiff::default();
        let mut minus_plus = None;
        match self.peek() {
            Some(line) if line.starts_with(b"--- ") => {
                let minus = patch_path(&line[4..], b"a/")?;
                self.pos += 1;
                let plus_line = self
                    .peek()
                    .filter(|l| l.starts_with(b"+++ "))
                    .ok_or_else(|| self.error("expected a `+++` line"))?;
                let plus = patch_path(&plus_line[4..], b"b/")?;
                self.pos += 1;
                let mut hunks = 0usize;
                while self.peek().is_some_and(|l| l.starts_with(b"@@ ")) {
                    self.hunk(&mut fd.added)?;
                    hunks += 1;
                }
                if hunks == 0 {
                    return Err(self.error("text diff without hunks"));
                }
                minus_plus = Some((minus, plus));
            }
            Some(line) if eol_trim(line) == b"GIT binary patch" => {
                self.pos += 1;
                self.binary()?;
                fd.binary = true;
            }
            Some(line) if line.starts_with(b"Binary files ") => {
                return Err(self.error("binary change without data (missing --binary)"));
            }
            _ => {}
        }

        let (old_path, new_path) = match (minus_plus, renamed_from, renamed_to) {
            (Some(paths), _, _) => paths,
            (None, Some(from), Some(to)) => (Some(from), Some(to)),
            (None, None, None) => {
                let (a, b) = git_names.ok_or_else(|| {
                    Error::Sanitize("cannot determine the file name of a diff section".to_owned())
                })?;
                ((!created).then_some(a), (!deleted).then_some(b))
            }
            _ => {
                return Err(Error::Sanitize(
                    "incomplete rename or copy header".to_owned(),
                ));
            }
        };
        if old_path.is_none() && new_path.is_none() {
            return Err(Error::Sanitize("diff section without any path".to_owned()));
        }
        for p in old_path.iter().chain(new_path.iter()) {
            check_path(p)?;
        }
        fd.old_path = old_path;
        fd.new_path = new_path;
        fd.raw = self.lines[start..self.pos].concat();
        Ok(fd)
    }

    /// Walks one hunk using its line counts, recording added lines.
    fn hunk(&mut self, added: &mut Vec<AddedLine>) -> Result<()> {
        let header = self.peek().unwrap_or_default();
        let (mut old_left, mut new_line, mut new_left) = parse_hunk_header(eol_trim(header))
            .ok_or_else(|| self.error("malformed hunk header"))?;
        self.pos += 1;
        while old_left > 0 || new_left > 0 {
            let line = self.peek().ok_or_else(|| self.error("truncated hunk"))?;
            match line.first() {
                Some(b' ') | Some(b'\n') => {
                    if old_left == 0 || new_left == 0 {
                        return Err(self.error("hunk line counts do not match"));
                    }
                    old_left -= 1;
                    new_left -= 1;
                    new_line = new_line.saturating_add(1);
                }
                Some(b'-') => {
                    old_left = old_left
                        .checked_sub(1)
                        .ok_or_else(|| self.error("hunk line counts do not match"))?;
                }
                Some(b'+') => {
                    new_left = new_left
                        .checked_sub(1)
                        .ok_or_else(|| self.error("hunk line counts do not match"))?;
                    let text = String::from_utf8_lossy(eol_trim(&line[1..])).into_owned();
                    added.push(AddedLine {
                        line: new_line,
                        text,
                    });
                    new_line = new_line.saturating_add(1);
                }
                Some(b'\\') => {}
                _ => return Err(self.error("unexpected line inside a hunk")),
            }
            self.pos += 1;
        }
        // "\ No newline at end of file" may follow the last line.
        if self.peek().is_some_and(|l| l.first() == Some(&b'\\')) {
            self.pos += 1;
        }
        Ok(())
    }

    /// Skips the forward and reverse blocks of a `GIT binary patch`.
    fn binary(&mut self) -> Result<()> {
        let mut blocks = 0;
        while blocks < 2 {
            let Some(line) = self.peek() else { break };
            let text = eol_trim(line);
            let size = strip_any(text, &[b"literal ", b"delta "]);
            if !size.is_some_and(|s| !s.is_empty() && s.iter().all(u8::is_ascii_digit)) {
                break;
            }
            self.pos += 1;
            blocks += 1;
            loop {
                let line = self
                    .peek()
                    .ok_or_else(|| self.error("truncated binary patch"))?;
                self.pos += 1;
                let text = eol_trim(line);
                if text.is_empty() {
                    break;
                }
                if !text[0].is_ascii_alphabetic() || !text[1..].iter().all(|&b| is_base85(b)) {
                    return Err(self.error("malformed binary patch data"));
                }
            }
        }
        if blocks == 0 {
            return Err(self.error("binary patch without data"));
        }
        Ok(())
    }
}

/// Strips one trailing `\n` (and a `\r` before it).
fn eol_trim(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

/// Returns the rest of `text` after the first matching prefix.
fn strip_any<'t>(text: &'t [u8], prefixes: &[&[u8]]) -> Option<&'t [u8]> {
    prefixes.iter().find_map(|p| text.strip_prefix(*p))
}

/// Parses `From <40 or 64 hex> Mon Sep 17 00:00:00 2001`.
fn from_line_sha(line: &[u8]) -> Option<String> {
    let rest = eol_trim(line).strip_prefix(b"From ")?;
    let (sha, tail) = rest.split_at(rest.iter().position(|&b| b == b' ')?);
    if !matches!(sha.len(), 40 | 64) || !sha.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    (tail == b" Mon Sep 17 00:00:00 2001").then(|| String::from_utf8_lossy(sha).into_owned())
}

/// The `-- ` line that starts the signature.
fn is_signature(line: &[u8]) -> bool {
    eol_trim(line) == b"-- "
}

/// Only 7bit/8bit plain text in UTF-8 or ASCII is accepted.
fn check_content_type(ct: &str) -> Result<()> {
    let lower = ct.to_ascii_lowercase();
    let mut parts = lower.split(';').map(str::trim);
    if parts.next() != Some("text/plain") {
        return Err(Error::Sanitize(format!("unsupported Content-Type `{ct}`")));
    }
    for param in parts {
        if let Some(charset) = param.strip_prefix("charset=") {
            let charset = charset.trim_matches('"');
            if !matches!(charset, "utf-8" | "utf8" | "us-ascii") {
                return Err(Error::Sanitize(format!("unsupported charset `{charset}`")));
            }
        }
    }
    Ok(())
}

/// RFC 2822 date as written by git: `Tue, 1 Dec 2026 12:35:41 -0300`.
fn valid_date(date: &str) -> bool {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let rest = match date.split_once(", ") {
        Some((day, rest)) if DAYS.contains(&day) => rest,
        Some(_) => return false,
        None => date,
    };
    let parts: Vec<&str> = rest.split(' ').collect();
    let [day, month, year, time, zone] = parts.as_slice() else {
        return false;
    };
    let digits = |s: &str, min: usize, max: usize| {
        (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
    };
    let time_ok = {
        let t: Vec<&str> = time.split(':').collect();
        t.len() == 3 && t.iter().all(|p| digits(p, 2, 2))
    };
    let zone_ok = zone.len() == 5 && zone.starts_with(['+', '-']) && digits(&zone[1..], 4, 4);
    digits(day, 1, 2) && MONTHS.contains(month) && digits(year, 4, 4) && time_ok && zone_ok
}

/// Removes the `[PATCH n/m]` prefix and control characters.
fn clean_subject(subject: &str) -> String {
    let mut s = subject.trim_start();
    if s.starts_with('[')
        && let Some(end) = s.find(']')
        && s[..end].contains("PATCH")
    {
        s = s[end + 1..].trim_start();
    }
    let cleaned: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().to_owned()
}

/// Decodes RFC 2047 encoded words (`=?utf-8?q?...?=`, `=?utf-8?b?...?=`).
fn decode_rfc2047(value: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = value;
    let mut after_word = false;
    while let Some(pos) = rest.find("=?") {
        let (before, candidate) = rest.split_at(pos);
        match encoded_word(candidate)? {
            Some((decoded, used)) => {
                // Whitespace between two encoded words is not part of the text.
                if !(after_word && before.trim().is_empty()) {
                    out.push_str(before);
                }
                out.push_str(&decoded);
                rest = &candidate[used..];
                after_word = true;
            }
            None => {
                out.push_str(before);
                out.push_str("=?");
                rest = &candidate[2..];
                after_word = false;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Decodes one encoded word at the start of `s`; returns text and bytes used.
fn encoded_word(s: &str) -> Result<Option<(String, usize)>> {
    let Some(inner) = s.strip_prefix("=?") else {
        return Ok(None);
    };
    let mut fields = inner.splitn(3, '?');
    let (Some(charset), Some(encoding), Some(tail)) = (fields.next(), fields.next(), fields.next())
    else {
        return Ok(None);
    };
    let Some(end) = tail.find("?=") else {
        return Ok(None);
    };
    let text = &tail[..end];
    if text.contains(char::is_whitespace) {
        return Ok(None);
    }
    let used = 2 + charset.len() + 1 + encoding.len() + 1 + end + 2;
    let bytes = match encoding {
        "q" | "Q" => decode_q(text).ok_or_else(|| bad_word(s))?,
        "b" | "B" => decode_base64(text).ok_or_else(|| bad_word(s))?,
        _ => return Ok(None),
    };
    let charset = charset
        .split('*')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let decoded = match charset.as_str() {
        "utf-8" | "utf8" | "us-ascii" => String::from_utf8(bytes).map_err(|_| bad_word(s))?,
        "iso-8859-1" | "latin1" => bytes.iter().map(|&b| char::from(b)).collect(),
        other => {
            return Err(Error::Sanitize(format!(
                "unsupported header charset `{other}`"
            )));
        }
    };
    Ok(Some((decoded, used)))
}

fn bad_word(s: &str) -> Error {
    Error::Sanitize(format!(
        "malformed encoded header word `{}`",
        &s[..s.len().min(60)]
    ))
}

/// Q encoding: `_` is a space, `=XX` a hex byte.
fn decode_q(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'_' => out.push(b' '),
            b'=' => {
                let hi = hex_val(*bytes.get(i + 1)?)?;
                let lo = hex_val(*bytes.get(i + 2)?)?;
                out.push((hi << 4) | lo);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard base64 with optional padding.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(u32::from(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let data = text.trim_end_matches('=').as_bytes();
    if data.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() * 3 / 4);
    for chunk in data.chunks(4) {
        let mut acc = 0u32;
        for &c in chunk {
            acc = (acc << 6) | val(c)?;
        }
        acc <<= 6 * (4 - chunk.len() as u32);
        let bytes = acc.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// Accepts regular files only: no symlinks (120000) or submodules (160000).
fn check_mode(mode: &[u8]) -> Result<()> {
    match mode {
        b"100644" | b"100755" | b"100664" => Ok(()),
        b"120000" => Err(Error::Sanitize("symlinks are not supported".to_owned())),
        b"160000" => Err(Error::Sanitize("submodules are not supported".to_owned())),
        other => Err(Error::Sanitize(format!(
            "unsupported file mode `{}`",
            String::from_utf8_lossy(other)
        ))),
    }
}

/// Rejects paths that could escape the work tree or touch `.git`.
fn check_path(path: &str) -> Result<()> {
    let bad = path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || path.split('/').any(|c| {
            c.is_empty()
                || c == "."
                || c == ".."
                || c.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git")
        });
    if bad {
        return Err(Error::Sanitize(format!("unsafe path `{path}` in patch")));
    }
    Ok(())
}

/// A path from `rename from`/`copy to` style headers (no prefix).
fn header_path(raw: &[u8]) -> Result<String> {
    if raw.first() == Some(&b'"') {
        let (bytes, used) =
            unquote_c(raw).ok_or_else(|| Error::Sanitize("malformed quoted path".to_owned()))?;
        if used != raw.len() {
            return Err(Error::Sanitize(
                "trailing data after quoted path".to_owned(),
            ));
        }
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    Ok(String::from_utf8_lossy(raw).into_owned())
}

/// A path from a `---`/`+++` line; `None` for `/dev/null`.
fn patch_path(rest: &[u8], prefix: &[u8]) -> Result<Option<String>> {
    let text = eol_trim(rest);
    // git appends a TAB when the name contains a space.
    let text = text.strip_suffix(b"\t").unwrap_or(text);
    if text == b"/dev/null" {
        return Ok(None);
    }
    let bytes = if text.first() == Some(&b'"') {
        let (bytes, used) =
            unquote_c(text).ok_or_else(|| Error::Sanitize("malformed quoted path".to_owned()))?;
        if used != text.len() {
            return Err(Error::Sanitize(
                "trailing data after quoted path".to_owned(),
            ));
        }
        bytes
    } else {
        text.to_vec()
    };
    let stripped = bytes.strip_prefix(prefix).ok_or_else(|| {
        Error::Sanitize(format!(
            "path without the `{}` prefix",
            String::from_utf8_lossy(prefix)
        ))
    })?;
    Ok(Some(String::from_utf8_lossy(stripped).into_owned()))
}

/// Names from `diff --git a/X b/Y`, if they can be determined unambiguously.
fn parse_git_header(rest: &[u8]) -> Option<(String, String)> {
    let (a, b) = if rest.first() == Some(&b'"') {
        let (a, used) = unquote_c(rest)?;
        let tail = rest.get(used..)?.strip_prefix(b" ")?;
        let b = if tail.first() == Some(&b'"') {
            let (b, used) = unquote_c(tail)?;
            (used == tail.len()).then_some(b)?
        } else {
            tail.to_vec()
        };
        (a, b)
    } else if let Some(q) = rest.windows(2).position(|w| w == b" \"") {
        let (b, used) = unquote_c(&rest[q + 1..])?;
        (used == rest.len() - q - 1).then_some(())?;
        (rest[..q].to_vec(), b)
    } else {
        // Unquoted names: the two halves are identical unless renamed, and
        // renames carry explicit headers, so split in the middle.
        let n = rest.len().checked_sub(5)?;
        if n % 2 != 0 {
            return None;
        }
        let half = n / 2;
        let (a, b) = (&rest[..2 + half], &rest[2 + half + 1..]);
        if rest.get(2 + half) != Some(&b' ') || a[2..] != b[2..] {
            return None;
        }
        (a.to_vec(), b.to_vec())
    };
    let a = a.strip_prefix(b"a/")?;
    let b = b.strip_prefix(b"b/")?;
    Some((
        String::from_utf8_lossy(a).into_owned(),
        String::from_utf8_lossy(b).into_owned(),
    ))
}

/// Unquotes a C-style quoted string starting at `s[0] == '"'`. Returns the
/// bytes and how many input bytes were consumed (including both quotes).
fn unquote_c(s: &[u8]) -> Option<(Vec<u8>, usize)> {
    if s.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut i = 1;
    while i < s.len() {
        match s[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                let c = *s.get(i + 1)?;
                i += 2;
                match c {
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b't' => out.push(b'\t'),
                    b'n' => out.push(b'\n'),
                    b'v' => out.push(11),
                    b'f' => out.push(12),
                    b'r' => out.push(b'\r'),
                    b'"' | b'\\' => out.push(c),
                    b'0'..=b'3' => {
                        let d1 = *s.get(i)?;
                        let d2 = *s.get(i + 1)?;
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        out.push(((c - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0'));
                        i += 2;
                    }
                    _ => return None,
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    None
}

/// Parses `@@ -a[,b] +c[,d] @@...` into (old count, new start, new count).
fn parse_hunk_header(line: &[u8]) -> Option<(u32, u32, u32)> {
    let text = std::str::from_utf8(line).ok()?;
    let rest = text.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (_, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some((old_count, new_start, new_count))
}

/// Characters of git's base85 alphabet.
fn is_base85(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&()*+-;<=>?@^_`{|}~".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "c9686ec616cc3bca5f5caac480ae9af7357b7db5";

    fn patch(subject: &str, body: &str, diff: &str) -> String {
        format!(
            "From {SHA} Mon Sep 17 00:00:00 2001\nFrom: Dev <dev@x>\nDate: Tue, 1 Dec 2026 12:35:41 -0300\nSubject: {subject}\n\n{body}---\n a | 2 +-\n 1 file changed\n\n{diff}-- \n2.53.0\n\n"
        )
    }

    const SIMPLE_DIFF: &str = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,3 @@\n a\n-b\n+B\n+c\n";

    #[test]
    fn parses_a_simple_commit() {
        let input = patch("[PATCH 1/2] Change f", "Body line\n\n", SIMPLE_DIFF);
        let series = parse(input.as_bytes()).expect("parses");
        assert_eq!(series.commits.len(), 1);
        let c = &series.commits[0];
        assert_eq!(c.original, SHA);
        assert_eq!(c.subject, "Change f");
        assert_eq!(c.body, "Body line\n");
        assert_eq!(c.date, "Tue, 1 Dec 2026 12:35:41 -0300");
        assert_eq!(c.files.len(), 1);
        let f = &c.files[0];
        assert_eq!(f.old_path.as_deref(), Some("f.txt"));
        assert_eq!(f.new_path.as_deref(), Some("f.txt"));
        assert_eq!(
            f.added,
            vec![
                AddedLine {
                    line: 2,
                    text: "B".into()
                },
                AddedLine {
                    line: 3,
                    text: "c".into()
                },
            ]
        );
        assert_eq!(f.raw, SIMPLE_DIFF.as_bytes());
    }

    #[test]
    fn unfolds_and_decodes_subjects() {
        let input = patch(
            "[PATCH] =?UTF-8?q?Caf=C3=A9?= =?UTF-8?q?_menu?= and a\n very long tail",
            "",
            SIMPLE_DIFF,
        );
        let series = parse(input.as_bytes()).expect("parses");
        assert_eq!(series.commits[0].subject, "Café menu and a very long tail");
        assert_eq!(decode_rfc2047("=?utf-8?b?w6k=?=").expect("b"), "é");
        assert_eq!(decode_rfc2047("no =? word").expect("plain"), "no =? word");
    }

    #[test]
    fn keeps_non_patch_brackets() {
        assert_eq!(clean_subject("[PATCH v2 3/4] [docs] Fix"), "[docs] Fix");
        assert_eq!(clean_subject("[docs] Fix"), "[docs] Fix");
    }

    #[test]
    fn handles_renames_binaries_and_new_files() {
        let diff = "diff --git a/bin.dat b/bin.dat\nnew file mode 100644\nindex 0000000..8876800\nGIT binary patch\nliteral 5\nMcmZQzOv=my00M6TI{*Lx\n\nliteral 0\nHcmV?d00001\n\ndiff --git a/d/y b/d/z\nsimilarity index 100%\nrename from d/y\nrename to d/z\ndiff --git a/empty b/empty\nnew file mode 100644\nindex 0000000..e69de29\ndiff --git \"a/sp ace\" \"b/sp ace\"\nnew file mode 100755\nindex 0000000..1\n--- /dev/null\n+++ \"b/sp ace\"\n@@ -0,0 +1 @@\n+x\n\\ No newline at end of file\n";
        let series = parse(patch("[PATCH] Mixed", "", diff).as_bytes()).expect("parses");
        let files = &series.commits[0].files;
        assert_eq!(files.len(), 4);
        assert!(files[0].binary);
        assert_eq!(files[0].new_path.as_deref(), Some("bin.dat"));
        assert_eq!(files[1].old_path.as_deref(), Some("d/y"));
        assert_eq!(files[1].new_path.as_deref(), Some("d/z"));
        assert_eq!(files[2].old_path, None);
        assert_eq!(files[2].new_path.as_deref(), Some("empty"));
        assert_eq!(files[3].old_path, None);
        assert_eq!(files[3].new_path.as_deref(), Some("sp ace"));
        let joined: Vec<u8> = files.iter().flat_map(|f| f.raw.clone()).collect();
        assert_eq!(joined, diff.as_bytes());
    }

    #[test]
    fn quoted_octal_paths_are_decoded() {
        assert_eq!(
            unquote_c(b"\"a/caf\\303\\251.md\" rest"),
            Some(("a/café.md".as_bytes().to_vec(), 18))
        );
        assert_eq!(
            parse_git_header(b"a/x y b/x y"),
            Some(("x y".to_owned(), "x y".to_owned()))
        );
        assert_eq!(parse_git_header(b"a/x b/y"), None);
    }

    #[test]
    fn hunk_lines_that_look_like_separators_stay_in_the_hunk() {
        let diff = "diff --git a/l.md b/l.md\n--- a/l.md\n+++ b/l.md\n@@ -1,2 +1,2 @@\n-- \n--- \n+-- \n++++ x\n";
        let series = parse(patch("[PATCH] Odd", "", diff).as_bytes()).expect("parses");
        let f = &series.commits[0].files[0];
        assert_eq!(f.added.len(), 2);
        assert_eq!(f.added[1].text, "+++ x");
    }

    #[test]
    fn multiple_commits_and_empty_commits() {
        let one = patch("[PATCH 1/2] One", "", SIMPLE_DIFF);
        let two = format!(
            "From {SHA} Mon Sep 17 00:00:00 2001\nFrom: Dev <dev@x>\nDate: Tue, 1 Dec 2026 12:35:41 -0300\nSubject: [PATCH 2/2] Empty\n\nNothing here\n"
        );
        let series = parse(format!("{one}{two}").as_bytes()).expect("parses");
        assert_eq!(series.commits.len(), 2);
        assert!(series.commits[1].files.is_empty());
        assert_eq!(series.commits[1].body, "Nothing here");
    }

    #[test]
    fn rejects_unsafe_or_unexpected_input() {
        let cases = [
            "diff --git a/../x b/../x\n--- a/../x\n+++ b/../x\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/.git/config b/.git/config\n--- a/.git/config\n+++ b/.git/config\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/l b/l\nnew file mode 120000\n--- /dev/null\n+++ b/l\n@@ -0,0 +1 @@\n+/etc\n",
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,2 +1,2 @@\n-a\n+b\n",
            "diff --git a/f b/f\n--- f\n+++ f\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/f b/f\nBinary files a/f and b/f differ\n",
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-a\n+b\nsmuggled text\n",
        ];
        for diff in cases {
            let input = patch("[PATCH] Bad", "", diff);
            assert!(
                matches!(parse(input.as_bytes()), Err(Error::Sanitize(_))),
                "accepted: {diff}"
            );
        }
        assert!(parse(b"garbage\n").is_err());
        let qp = patch("[PATCH] X", "", SIMPLE_DIFF).replace(
            "Subject:",
            "Content-Transfer-Encoding: quoted-printable\nSubject:",
        );
        assert!(parse(qp.as_bytes()).is_err());
    }

    #[test]
    fn real_git_format_patch_round_trips() {
        // Build a small repository and parse genuine format-patch output.
        let dir = std::env::temp_dir().join(format!("blind-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@x",
                    "-c",
                    "commit.gpgSign=false",
                ])
                .args(args)
                .current_dir(&dir)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").expect("write");
        git(&["add", "."]);
        git(&["commit", "-qm", "init"]);
        std::fs::write(dir.join("a.txt"), "one\n2\nthree\n").expect("write");
        std::fs::write(dir.join("ünï code.txt"), "x").expect("write");
        git(&["add", "."]);
        git(&[
            "commit",
            "-qm",
            "A rather long subject line that git will fold when it writes the mail headers\n\nBody\n\nCo-authored-by: X <x@y>",
        ]);
        let out = git(&[
            "format-patch",
            "--stdout",
            "--no-encode-email-headers",
            "--no-signature",
            "--default-prefix",
            "--binary",
            "main~1..main",
        ]);
        let series = parse(&out).expect("parses real output");
        let c = &series.commits[0];
        assert_eq!(
            c.subject,
            "A rather long subject line that git will fold when it writes the mail headers"
        );
        assert!(c.body.contains("Co-authored-by: X <x@y>"));
        let paths: Vec<&str> = c.files.iter().map(FileDiff::display_path).collect();
        assert_eq!(paths, ["a.txt", "ünï code.txt"]);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
