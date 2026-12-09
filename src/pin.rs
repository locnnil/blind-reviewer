//! Pinning of the Workshop definitions.
//!
//! Action edits take effect without `workshop refresh`, and the definitions
//! live in the project directory the agent can write. Every regular file
//! under each project's `.workshop/` is hashed when pinned and checked
//! before every workshop call. Symlinks and special files are refused.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::sha256::Sha256;
use crate::util::{hex, write_atomic};

/// Directory holding the definitions inside a Workshop project.
pub const DEFINITIONS_DIR: &str = ".workshop";

const MAX_FILES: usize = 4096;
const MAX_DEPTH: usize = 16;
const MAX_TOTAL_BYTES: u64 = 512 << 20;
const MAX_LISTED_CHANGES: usize = 20;

/// Hashes of every file under the pinned directories, keyed by absolute path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    entries: BTreeMap<PathBuf, String>,
}

impl Manifest {
    /// Hashes `<project>/.workshop/**` for every project.
    pub fn scan(projects: &[PathBuf]) -> Result<Self> {
        let mut walk = Walk::default();
        for project in projects {
            let dir = project.join(DEFINITIONS_DIR);
            let meta = fs::symlink_metadata(&dir)
                .map_err(|e| Error::Config(format!("cannot read {}: {e}", dir.display())))?;
            if !meta.file_type().is_dir() {
                return Err(Error::Config(format!(
                    "{} is not a directory",
                    dir.display()
                )));
            }
            walk.dir(&dir, 0)?;
        }
        if walk.entries.is_empty() {
            return Err(Error::Config("no definition files found".to_owned()));
        }
        Ok(Self {
            entries: walk.entries,
        })
    }

    /// Parses `sha256sum` output (`<hex>  <absolute path>` per line).
    pub fn parse(text: &str) -> Result<Self> {
        let mut entries = BTreeMap::new();
        for (n, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let bad = || Error::Config(format!("pin manifest line {}: `{line}`", n + 1));
            let (hash, rest) = line.split_once(' ').ok_or_else(bad)?;
            let path = rest
                .strip_prefix(' ')
                .or_else(|| rest.strip_prefix('*'))
                .ok_or_else(bad)?;
            let valid_hash =
                hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !valid_hash || !path.starts_with('/') {
                return Err(bad());
            }
            entries.insert(PathBuf::from(path), hash.to_owned());
        }
        if entries.is_empty() {
            return Err(Error::Config("the pin manifest is empty".to_owned()));
        }
        Ok(Self { entries })
    }

    /// Renders in `sha256sum` format, so `sha256sum -c` can check it too.
    pub fn render(&self) -> String {
        let mut out = String::new();
        for (path, hash) in &self.entries {
            let _ = writeln!(out, "{hash}  {}", path.display());
        }
        out
    }

    /// Number of pinned files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing is pinned.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Human-readable differences from `self` (pinned) to `current`.
    pub fn changes(&self, current: &Self) -> Vec<String> {
        let mut out = Vec::new();
        for (path, hash) in &self.entries {
            match current.entries.get(path) {
                None => out.push(format!("removed {}", path.display())),
                Some(h) if h != hash => out.push(format!("modified {}", path.display())),
                Some(_) => {}
            }
        }
        for path in current.entries.keys() {
            if !self.entries.contains_key(path) {
                out.push(format!("added {}", path.display()));
            }
        }
        out
    }
}

#[derive(Default)]
struct Walk {
    entries: BTreeMap<PathBuf, String>,
    bytes: u64,
}

impl Walk {
    fn dir(&mut self, dir: &Path, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(Error::Config(format!(
                "{} is nested too deeply",
                dir.display()
            )));
        }
        let mut children = fs::read_dir(dir)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        children.sort();
        for path in children {
            let meta = fs::symlink_metadata(&path)?;
            let kind = meta.file_type();
            if kind.is_dir() {
                self.dir(&path, depth + 1)?;
            } else if kind.is_file() {
                let shown = path.to_str().filter(|s| !s.contains(['\n', '\\']));
                if shown.is_none() {
                    return Err(Error::Config(format!(
                        "unsupported file name {}",
                        path.display()
                    )));
                }
                self.bytes += meta.len();
                if self.entries.len() >= MAX_FILES || self.bytes > MAX_TOTAL_BYTES {
                    return Err(Error::Config(
                        "too many or too large definition files".to_owned(),
                    ));
                }
                let hash = hash_file(&path, &meta)?;
                self.entries.insert(path, hash);
            } else {
                return Err(Error::Config(format!(
                    "{} is not a regular file or directory",
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

/// Hashes a file, making sure it is the regular file that was listed.
fn hash_file(path: &Path, listed: &Metadata) -> Result<String> {
    let mut file = File::open(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() || opened.dev() != listed.dev() || opened.ino() != listed.ino()
    {
        return Err(Error::Config(format!(
            "{} changed while it was read",
            path.display()
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Scans off the async runtime, giving up after `limit` (a FIFO swapped in
/// at the wrong moment could otherwise block forever).
async fn scan_bounded(projects: &[PathBuf], limit: Duration) -> Result<Manifest> {
    let projects = projects.to_vec();
    let task = tokio::task::spawn_blocking(move || Manifest::scan(&projects));
    match tokio::time::timeout(limit, task).await {
        Ok(Ok(result)) => result,
        Ok(Err(join)) => Err(Error::Io(std::io::Error::other(join.to_string()))),
        Err(_) => Err(Error::Config(format!(
            "reading the definitions took longer than {limit:?}"
        ))),
    }
}

/// Hashes the definitions and writes the manifest.
pub async fn pin(manifest: &Path, projects: &[PathBuf], limit: Duration) -> Result<Manifest> {
    let current = scan_bounded(projects, limit).await?;
    write_atomic(manifest, current.render().as_bytes())?;
    Ok(current)
}

/// Fails with [`Error::DefinitionsChanged`] unless the definitions match
/// the manifest exactly.
pub async fn verify(manifest: &Path, projects: &[PathBuf], limit: Duration) -> Result<()> {
    let text = fs::read_to_string(manifest).map_err(|e| {
        Error::Config(format!(
            "cannot read the pin manifest {} ({e}); run `pin` first",
            manifest.display()
        ))
    })?;
    let pinned = Manifest::parse(&text)?;
    let current = scan_bounded(projects, limit)
        .await
        .map_err(|e| Error::DefinitionsChanged(e.to_string()))?;
    let changes = pinned.changes(&current);
    if changes.is_empty() {
        return Ok(());
    }
    let mut shown: Vec<String> = changes.iter().take(MAX_LISTED_CHANGES).cloned().collect();
    if changes.len() > MAX_LISTED_CHANGES {
        shown.push(format!("and {} more", changes.len() - MAX_LISTED_CHANGES));
    }
    Err(Error::DefinitionsChanged(shown.join("; ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TempDir;

    const LIMIT: Duration = Duration::from_secs(10);

    fn project(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(dir.join(".workshop/sdk")).expect("mkdir");
        fs::write(
            dir.join(".workshop").join(format!("{name}.yaml")),
            "name: x\n",
        )
        .expect("write");
        fs::write(dir.join(".workshop/sdk/hook.sh"), "true\n").expect("write");
        dir
    }

    #[tokio::test]
    async fn pin_then_verify_detects_every_kind_of_change() {
        let tmp = TempDir::new("pin");
        let projects = vec![project(&tmp.0, "dev"), project(&tmp.0, "review")];
        let manifest = tmp.0.join("orch/definitions.sha256");
        assert!(
            verify(&manifest, &projects, LIMIT).await.is_err(),
            "needs pin"
        );

        let pinned = pin(&manifest, &projects, LIMIT).await.expect("pins");
        assert_eq!(pinned.len(), 4);
        verify(&manifest, &projects, LIMIT)
            .await
            .expect("unchanged");

        let yaml = projects[0].join(".workshop/dev.yaml");
        fs::write(&yaml, "name: x\nactions: {}\n").expect("edit");
        let err = verify(&manifest, &projects, LIMIT).await.unwrap_err();
        assert!(
            matches!(&err, Error::DefinitionsChanged(m) if m.contains("modified") && m.contains("dev.yaml")),
            "{err}"
        );
        fs::write(&yaml, "name: x\n").expect("restore");
        verify(&manifest, &projects, LIMIT).await.expect("restored");

        let extra = projects[1].join(".workshop/extra.yaml");
        fs::write(&extra, "x").expect("add");
        let err = verify(&manifest, &projects, LIMIT).await.unwrap_err();
        assert!(err.to_string().contains("added"), "{err}");
        fs::remove_file(&extra).expect("rm");

        std::os::unix::fs::symlink("/etc/passwd", &extra).expect("symlink");
        let err = verify(&manifest, &projects, LIMIT).await.unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn manifest_format_matches_sha256sum() {
        let tmp = TempDir::new("pin-format");
        let dir = project(&tmp.0, "dev");
        let m = Manifest::scan(std::slice::from_ref(&dir)).expect("scans");
        let text = m.render();
        let back = Manifest::parse(&text).expect("parses");
        assert_eq!(back, m);
        let out = std::process::Command::new("sha256sum")
            .arg("-c")
            .arg("--quiet")
            .arg("-")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                child
                    .stdin
                    .take()
                    .expect("stdin")
                    .write_all(text.as_bytes())?;
                child.wait_with_output()
            })
            .expect("sha256sum runs");
        assert!(out.status.success());
        assert!(Manifest::parse("abc  /x").is_err());
        assert!(Manifest::parse(&format!("{}  relative", "a".repeat(64))).is_err());
    }

    #[test]
    fn missing_definitions_dir_is_an_error() {
        let tmp = TempDir::new("pin-missing");
        assert!(Manifest::scan(std::slice::from_ref(&tmp.0)).is_err());
    }
}
