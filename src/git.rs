//! Git plumbing in the host-only trusted clone.
//!
//! Sanitized commits are rebuilt with a temporary index (`read-tree`,
//! `apply --cached`, `write-tree`, `commit-tree`), so the clone's work tree
//! and hooks are never involved and the same input always yields the same
//! commit hashes.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::Persona;
use crate::error::{Error, Result};
use crate::exec::{CommandSpec, Output, Runner};
use crate::sanitize::CleanCommit;

/// Variables that would redirect git away from the trusted clone.
const GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_EDITOR",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "GIT_TRACE",
];

/// The trusted clone, driven through a [`Runner`].
#[derive(Debug)]
pub struct TrustedClone<'r, R> {
    runner: &'r R,
    program: String,
    repo: PathBuf,
    index: PathBuf,
    timeout: Duration,
    env_remove: Vec<String>,
}

impl<'r, R: Runner> TrustedClone<'r, R> {
    /// Wraps the clone at `repo`. `scratch` holds the temporary index;
    /// `env_remove` lists variables (credentials) git must never see.
    pub fn new(
        runner: &'r R,
        program: &str,
        repo: &Path,
        scratch: &Path,
        timeout: Duration,
        env_remove: &[&str],
    ) -> Self {
        Self {
            runner,
            program: program.to_owned(),
            repo: repo.to_path_buf(),
            index: scratch.join("index.tmp"),
            timeout,
            env_remove: GIT_ENV_OVERRIDES
                .iter()
                .chain(env_remove)
                .map(|s| (*s).to_owned())
                .collect(),
        }
    }

    fn spec(&self, args: &[&str]) -> CommandSpec {
        let repo = self.repo.to_string_lossy();
        let mut full = vec![
            "--no-pager",
            "-C",
            &repo,
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "diff.external=",
        ];
        full.extend_from_slice(args);
        CommandSpec::new(&self.program, full)
            .with_timeout(self.timeout)
            .without_env(self.env_remove.iter().map(String::as_str))
            .with_env("GIT_TERMINAL_PROMPT", "0")
            .with_env("LC_ALL", "C")
    }

    async fn run(&self, spec: CommandSpec) -> Result<Output> {
        let out = self.runner.run(&spec).await?;
        if out.success() {
            return Ok(out);
        }
        Err(Error::Git(format!(
            "`{}` failed: {}",
            spec.display(),
            out.stderr_excerpt()
        )))
    }

    async fn line(&self, args: &[&str]) -> Result<String> {
        let out = self.run(self.spec(args)).await?;
        Ok(out.stdout_text().trim().to_owned())
    }

    /// Fails unless `repo` is a git repository.
    pub async fn check(&self) -> Result<()> {
        self.line(&["rev-parse", "--git-dir"]).await.map(drop)
    }

    /// Resolves `rev` to a full commit hash.
    pub async fn resolve_commit(&self, rev: &str) -> Result<String> {
        let spec = format!("{rev}^{{commit}}");
        let sha = self
            .line(&[
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &spec,
            ])
            .await?;
        if !is_sha(&sha) {
            return Err(Error::Git(format!("`{rev}` did not resolve to a commit")));
        }
        Ok(sha)
    }

    /// Hash of the tree of `commit`.
    pub async fn tree_of(&self, commit: &str) -> Result<String> {
        self.resolve(&format!("{commit}^{{tree}}")).await
    }

    async fn resolve(&self, rev: &str) -> Result<String> {
        self.line(&["rev-parse", "--verify", "--end-of-options", rev])
            .await
    }

    /// Abbreviated hash, as a person would quote it.
    pub async fn short(&self, commit: &str) -> Result<String> {
        self.line(&[
            "rev-parse",
            "--short",
            "--verify",
            "--end-of-options",
            commit,
        ])
        .await
    }

    /// Re-creates `commits` on top of `base`, authored and committed by
    /// `who` at each patch's date. Returns the new head (or `base` when
    /// there is nothing to apply).
    pub async fn rebuild(
        &self,
        base: &str,
        commits: &[CleanCommit],
        who: &Persona,
    ) -> Result<String> {
        let index = self.index.to_string_lossy().into_owned();
        let with_index = |spec: CommandSpec| spec.with_env("GIT_INDEX_FILE", &index);
        let mut parent = base.to_owned();
        for (n, commit) in commits.iter().enumerate() {
            match std::fs::remove_file(&self.index) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            self.run(with_index(self.spec(&["read-tree", &parent])))
                .await?;
            let apply = with_index(self.spec(&["apply", "--cached", "--whitespace=nowarn", "-"]))
                .with_stdin(commit.diff.as_slice());
            self.run(apply).await.map_err(|e| {
                Error::Git(format!(
                    "commit {} ({}) does not apply: {e}",
                    n + 1,
                    commit.message.lines().next().unwrap_or_default()
                ))
            })?;
            let tree = self
                .run(with_index(self.spec(&["write-tree"])))
                .await?
                .stdout_text()
                .trim()
                .to_owned();
            let commit_tree = self
                .spec(&[
                    "commit-tree",
                    "--no-gpg-sign",
                    &tree,
                    "-p",
                    &parent,
                    "-F",
                    "-",
                ])
                .with_stdin(commit.message.as_bytes())
                .with_env("GIT_AUTHOR_NAME", &who.name)
                .with_env("GIT_AUTHOR_EMAIL", &who.email)
                .with_env("GIT_AUTHOR_DATE", &commit.date)
                .with_env("GIT_COMMITTER_NAME", &who.name)
                .with_env("GIT_COMMITTER_EMAIL", &who.email)
                .with_env("GIT_COMMITTER_DATE", &commit.date);
            let sha = self.run(commit_tree).await?.stdout_text().trim().to_owned();
            if !is_sha(&sha) {
                return Err(Error::Git(format!("commit-tree printed `{sha}`")));
            }
            parent = sha;
        }
        match std::fs::remove_file(&self.index) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(parent),
        }
    }

    /// The commits of `base..head`, oldest first.
    pub async fn commits(&self, base: &str, head: &str) -> Result<Vec<String>> {
        let range = format!("{base}..{head}");
        let out = self
            .run(self.spec(&["rev-list", "--reverse", "--end-of-options", &range]))
            .await?;
        let commits: Vec<String> = out.stdout_text().lines().map(str::to_owned).collect();
        match commits.iter().find(|c| !is_sha(c)) {
            Some(bad) => Err(Error::Git(format!("rev-list printed `{bad}`"))),
            None => Ok(commits),
        }
    }

    /// Size of the file at `path` in `commit`.
    pub async fn blob_size(&self, commit: &str, path: &str) -> Result<u64> {
        let object = format!("{commit}:{path}");
        let size = self.line(&["cat-file", "-s", &object]).await?;
        size.parse()
            .map_err(|_| Error::Git(format!("cat-file -s printed `{size}`")))
    }

    /// Content of the file at `path` in `commit`, up to `max` bytes (larger
    /// content fails with [`Error::OutputTooLarge`]). No filters or textconv
    /// are applied.
    pub async fn blob(&self, commit: &str, path: &str, max: usize) -> Result<Vec<u8>> {
        let object = format!("{commit}:{path}");
        let spec = self
            .spec(&["cat-file", "blob", &object])
            .with_max_stdout(max);
        Ok(self.run(spec).await?.stdout)
    }

    /// Points `refname` (e.g. `refs/heads/alex/abc-1`) at `commit`.
    pub async fn set_ref(&self, refname: &str, commit: &str) -> Result<()> {
        if !refname.starts_with("refs/") {
            return Err(Error::Git(format!("refusing to update `{refname}`")));
        }
        self.line(&["update-ref", "--no-deref", refname, commit])
            .await
            .map(drop)
    }

    /// A bundle of `base..refs/heads/<branch>`, written to memory.
    pub async fn bundle(&self, base: &str, branch: &str) -> Result<Vec<u8>> {
        let range = format!("{base}..refs/heads/{branch}");
        let out = self
            .run(self.spec(&["bundle", "create", "--quiet", "-", &range]))
            .await?;
        if out.stdout.is_empty() {
            return Err(Error::Git(format!("empty bundle for {range}")));
        }
        Ok(out.stdout)
    }

    /// `git range-diff` between two versions of the branch on `base`.
    pub async fn range_diff(&self, base: &str, old: &str, new: &str) -> Result<String> {
        let old = format!("{base}..{old}");
        let new = format!("{base}..{new}");
        let out = self
            .run(self.spec(&[
                "range-diff",
                "--no-color",
                "--no-notes",
                "--no-ext-diff",
                &old,
                &new,
            ]))
            .await?;
        Ok(out.stdout_text())
    }

    /// `git log` of `base..head` in a compact format (for logs and tests).
    pub async fn log(&self, base: &str, head: &str) -> Result<String> {
        let range = format!("{base}..{head}");
        let out = self
            .run(self.spec(&[
                "log",
                "--no-color",
                "--format=%H%x09%an <%ae>%x09%cn <%ce>%x09%s",
                &range,
            ]))
            .await?;
        Ok(out.stdout_text())
    }
}

/// True for a full 40- or 64-character lowercase hex object name.
pub fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
pub(crate) mod testutil {
    //! Throwaway repositories for tests.

    use std::path::Path;
    use std::process::Command;

    /// Runs git with a fixed identity, panicking on failure.
    pub fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Up Stream")
            .env("GIT_AUTHOR_EMAIL", "up@example.com")
            .env("GIT_COMMITTER_NAME", "Up Stream")
            .env("GIT_COMMITTER_EMAIL", "up@example.com")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A fresh temporary directory removed on drop.
    pub struct TempDir(pub std::path::PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let suffix = crate::util::uuid_v4().expect("random");
            let dir = std::env::temp_dir().join(format!("blind-{tag}-{suffix}"));
            std::fs::create_dir_all(&dir).expect("mkdir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An upstream repository with one commit on `main`; returns its hash.
    pub fn upstream(dir: &Path) -> String {
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("lib.txt"), "one\ntwo\n").expect("write");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "Initial"]);
        git(dir, &["rev-parse", "HEAD"])
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::{TempDir, git, upstream};
    use super::*;
    use crate::exec::ProcessRunner;
    use crate::patch;
    use crate::sanitize::{Policy, SanitizerConfig};

    fn alex() -> Persona {
        Persona {
            name: "Alex".to_owned(),
            email: "alex@example.com".to_owned(),
        }
    }

    /// Makes a dev clone with two commits (one touching AGENTS.md) and
    /// returns the format-patch output.
    fn dev_series(up: &Path, dev: &Path) -> Vec<u8> {
        git(
            up,
            &[
                "clone",
                "-q",
                up.to_str().expect("utf8"),
                dev.to_str().expect("utf8"),
            ],
        );
        std::fs::write(dev.join("lib.txt"), "one\ntwo\nthree\n").expect("write");
        std::fs::write(dev.join("AGENTS.md"), "notes\n").expect("write");
        git(dev, &["add", "."]);
        git(
            dev,
            &[
                "commit",
                "-q",
                "-m",
                "Add three\n\nCo-authored-by: Copilot <c@github.com>",
            ],
        );
        std::fs::write(dev.join("bin.dat"), [0u8, 1, 2, 255]).expect("write");
        git(dev, &["add", "."]);
        git(dev, &["commit", "-q", "-m", "Add data"]);
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dev)
            .args([
                "format-patch",
                "--stdout",
                "--no-encode-email-headers",
                "--no-signature",
                "--default-prefix",
                "--binary",
                "origin/main..HEAD",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("format-patch");
        assert!(out.status.success());
        out.stdout
    }

    #[tokio::test]
    async fn rebuild_is_deterministic_and_reauthored() {
        let tmp = TempDir::new("git");
        let (up, dev, trusted, scratch) = (
            tmp.0.join("up"),
            tmp.0.join("dev"),
            tmp.0.join("trusted"),
            tmp.0.join("scratch"),
        );
        for d in [&up, &scratch] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let base = upstream(&up);
        git(
            &up,
            &[
                "clone",
                "-q",
                up.to_str().expect("utf8"),
                trusted.to_str().expect("utf8"),
            ],
        );
        let raw = dev_series(&up, &dev);

        let series = patch::parse(&raw).expect("parses");
        let clean = Policy::new(&SanitizerConfig::default())
            .expect("policy")
            .sanitize(&series);
        assert_eq!(clean.dropped_paths, ["AGENTS.md"]);

        let runner = ProcessRunner;
        let repo = TrustedClone::new(
            &runner,
            "git",
            &trusted,
            &scratch,
            Duration::from_secs(60),
            &["SECRET"],
        );
        repo.check().await.expect("is a repo");
        assert_eq!(
            repo.resolve_commit("origin/main").await.expect("base"),
            base
        );

        let head = repo
            .rebuild(&base, &clean.commits, &alex())
            .await
            .expect("rebuilds");
        let again = repo
            .rebuild(&base, &clean.commits, &alex())
            .await
            .expect("rebuilds");
        assert_eq!(head, again, "same input, same hashes");
        assert!(!scratch.join("index.tmp").exists());

        let log = repo.log(&base, &head).await.expect("log");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|l| l.contains("Alex <alex@example.com>\tAlex <alex@example.com>"))
        );
        let files = git(&trusted, &["ls-tree", "-r", "--name-only", &head]);
        assert_eq!(files, "bin.dat\nlib.txt");
        let msg = git(
            &trusted,
            &["log", "-1", "--format=%B", &format!("{head}~1")],
        );
        assert_eq!(msg, "Add three");
        let data = git(&trusted, &["cat-file", "-p", &format!("{head}:bin.dat")]);
        assert!(!data.is_empty());

        let commits = repo.commits(&base, &head).await.expect("rev-list");
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[1], head);
        let binary: Vec<&str> = clean
            .commits
            .iter()
            .flat_map(|c| &c.binary)
            .map(|b| b.new_path.as_str())
            .collect();
        assert_eq!(binary, ["bin.dat"]);
        assert_eq!(repo.blob_size(&head, "bin.dat").await.expect("size"), 4);
        assert_eq!(
            repo.blob(&head, "bin.dat", 4).await.expect("blob"),
            [0u8, 1, 2, 255]
        );
        assert!(matches!(
            repo.blob(&head, "bin.dat", 3).await,
            Err(Error::OutputTooLarge { .. })
        ));

        repo.set_ref("refs/heads/alex/t-1", &head)
            .await
            .expect("branch");
        repo.set_ref("refs/tags/t-1-v1", &head).await.expect("tag");
        assert!(repo.set_ref("HEAD", &head).await.is_err());
        assert_eq!(repo.tree_of(&head).await.expect("tree").len(), 40);
        assert!(repo.short(&head).await.expect("short").len() >= 7);

        let bundle = repo.bundle(&base, "alex/t-1").await.expect("bundle");
        assert!(bundle.starts_with(b"# v2 git bundle\n"));

        let diff = repo
            .range_diff(&base, &head, &head)
            .await
            .expect("range-diff");
        assert_eq!(diff.lines().count(), 2);
    }

    #[tokio::test]
    async fn conflicting_commit_is_reported() {
        let tmp = TempDir::new("git-conflict");
        let up = tmp.0.join("up");
        std::fs::create_dir_all(&up).expect("mkdir");
        let base = upstream(&up);
        let bad = CleanCommit {
            original: "0".repeat(40),
            date: "Mon, 3 Feb 2025 10:00:00 +0000".to_owned(),
            message: "Edit\n".to_owned(),
            diff: b"diff --git a/lib.txt b/lib.txt\n--- a/lib.txt\n+++ b/lib.txt\n@@ -1 +1 @@\n-nope\n+yes\n".to_vec(),
            binary: Vec::new(),
        };
        let runner = ProcessRunner;
        let repo = TrustedClone::new(&runner, "git", &up, &tmp.0, Duration::from_secs(60), &[]);
        let err = repo.rebuild(&base, &[bad], &alex()).await.unwrap_err();
        assert!(
            err.to_string().contains("commit 1 (Edit) does not apply"),
            "{err}"
        );
        assert!(repo.resolve_commit("no-such-ref").await.is_err());
    }

    #[test]
    fn sha_shape() {
        assert!(is_sha(&"a".repeat(40)));
        assert!(is_sha(&"0".repeat(64)));
        assert!(!is_sha("abc"));
        assert!(!is_sha(&"A".repeat(40)));
    }
}
