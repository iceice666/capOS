//! Host-side replay. Only plumbing commands run here, on the host's own
//! objects and a private copy of its index. No guest Git data structures are
//! imported. The only bytes accepted from the review are blobs and messages.
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{Blob, Commit, History};
use crate::codex::tools;
use crate::native;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Base {
    pub branch: String,
    pub head: String,
    device: u64,
    inode: u64,
}

// Git runs at / with an explicit Git directory. Omit the working tree, host
// configuration, hooks, replacement objects, credentials and network.
const POLICY: &str = r#"
(allow file-read* (literal (param "REPO")) (literal (param "HEAD"))
    (literal (param "PACKED")) (literal (param "INDEX")) (literal (param "LOCK"))
    (subpath (param "REFS")) (subpath (param "OBJECTS")))
"#;

const PUBLISH: &str = r#"
(allow file-read* file-write* (subpath (param "OBJECTS"))
    (subpath (param "HEADS")) (subpath (param "LOGS"))
    (literal (param "HEADLOCK")) (literal (param "LOCK")) (literal (param "TMPINDEX")))
"#;

struct Git {
    repo: PathBuf,
    binary: PathBuf,
    policy: String,
}

impl Git {
    fn open(project: &Path, bundle: &Path) -> Result<Self> {
        let repo = project.join(".git");
        ensure!(
            project.is_absolute() && repo.symlink_metadata()?.is_dir(),
            "expected a project root with a local .git directory"
        );
        for name in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "REBASE_HEAD",
            "BISECT_START",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
            "commondir",
            "info/sparse-checkout",
            "objects/info/alternates",
        ] {
            ensure!(
                matches!(repo.join(name).symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound),
                "unsupported Git state or operation in progress"
            );
        }
        for dir in ["objects", "refs", "refs/heads"] {
            ensure!(
                repo.join(dir).symlink_metadata()?.is_dir(),
                "invalid Git directory"
            );
        }
        let mut policy = format!("{}{POLICY}", tools::git_policy(bundle)?);
        // Git checks ancestor directory metadata while creating lockfiles.
        for (i, _) in project.ancestors().enumerate() {
            policy.push_str(&format!(
                "(allow file-read-metadata (literal (param \"P{i}\")))\n"
            ));
        }
        let git = Self {
            repo,
            binary: bundle.join("bin/git").canonicalize()?,
            policy,
        };
        native::isolate_descriptors()?;
        git.check_layout()?;
        Ok(git)
    }

    // Parse layout declarations alone, via stdin with includes disabled.
    // Plumbing commands cannot read this file through their own Git config.
    fn check_layout(&self) -> Result<()> {
        let file = regular(&self.repo.join("config"), 1024 * 1024)?;
        let output = self
            .command(&[
                "config",
                "--file",
                "-",
                "--no-includes",
                "--null",
                "--get-regexp",
                r"^(extensions\..*|core\.(bare|worktree|sparsecheckout))$",
            ])?
            .stdin(file)
            .output()?;
        ensure!(
            (output.status.code() == Some(1) && output.stdout.is_empty())
                || (output.status.success()
                    && output.stdout.eq_ignore_ascii_case(b"core.bare\nfalse\0")),
            "history requires a standard non-bare SHA-1 repository"
        );
        Ok(())
    }

    fn command(&self, args: &[&str]) -> Result<Command> {
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        native::parameter(&mut cmd, "GIT", &self.binary)?;
        native::parameter(&mut cmd, "REPO", &self.repo)?;
        for (i, p) in self.repo.ancestors().skip(1).enumerate() {
            native::parameter(&mut cmd, &format!("P{i}"), p)?;
        }
        for (key, path) in [
            ("HEAD", "HEAD"),
            ("PACKED", "packed-refs"),
            ("INDEX", "index"),
            ("LOCK", "index.lock"),
            ("TMPINDEX", "index.lock.lock"),
            ("REFS", "refs"),
            ("OBJECTS", "objects"),
            ("HEADS", "refs/heads"),
            ("LOGS", "logs"),
            ("HEADLOCK", "HEAD.lock"),
        ] {
            native::parameter(&mut cmd, key, &self.repo.join(path))?;
        }
        cmd.env_clear()
            .current_dir("/")
            .env("GIT_DIR", &self.repo)
            .env("GIT_INDEX_FILE", self.repo.join("index.lock"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_COMMITTER_NAME", "capOS")
            .env("GIT_COMMITTER_EMAIL", "capos@localhost")
            .args(["-p", &self.policy])
            .arg(&self.binary)
            .args([
                "--no-pager",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "maintenance.auto=false",
                "-c",
                "core.logAllRefUpdates=true",
                "-c",
                "commit.gpgSign=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    fn read(&self, args: &[&str]) -> Result<String> {
        let output = self.command(args)?.output()?;
        ensure!(output.status.success(), "Git {} failed", args[0]);
        Ok(String::from_utf8(output.stdout)?)
    }

    fn base(&self) -> Result<Base> {
        let meta = self.repo.symlink_metadata()?;
        ensure!(meta.is_dir(), "Git directory changed");
        let branch = self.read(&["symbolic-ref", "--quiet", "--no-recurse", "HEAD"])?;
        let branch = branch.trim_end_matches('\n');
        ensure!(
            branch.starts_with("refs/heads/") && !branch.chars().any(char::is_control),
            "history requires a local branch"
        );
        let head = oid(self.read(&["rev-parse", "--verify", "HEAD^{commit}"])?)?;
        Ok(Base {
            branch: branch.into(),
            head,
            device: meta.dev(),
            inode: meta.ino(),
        })
    }

    fn blob(&self, blob: &Blob, write: bool) -> Result<String> {
        let mut cmd = self.command(&["hash-object", "--no-filters", "--stdin"])?;
        if write {
            cmd.arg("-w");
        }
        oid(feed(cmd, &blob.data)?)
    }

    fn replay(&self, parent: &str, commit: &Commit) -> Result<String> {
        let mut info = Vec::new();
        for edit in &commit.edits {
            if let Some(after) = &edit.after {
                write!(
                    info,
                    "{} {}\t{}\0",
                    mode(after),
                    self.blob(after, true)?,
                    edit.path
                )?;
            } else {
                write!(info, "0 {}\t{}\0", "0".repeat(40), edit.path)?;
            }
        }
        feed(
            self.command(&["update-index", "-z", "--index-info"])?,
            &info,
        )?;
        let tree = oid(self.read(&["write-tree"])?)?;
        let mut cmd = self.command(&["commit-tree", &tree, "-p", parent])?;
        cmd.env("GIT_AUTHOR_NAME", &commit.author)
            .env("GIT_AUTHOR_EMAIL", &commit.email)
            .env("GIT_AUTHOR_DATE", &commit.date);
        oid(feed(cmd, commit.message.as_bytes())?)
    }

    fn verify_index(&self, history: &History) -> Result<()> {
        ensure!(
            self.read(&["write-tree"])? == self.read(&["rev-parse", "--verify", "HEAD^{tree}"])?,
            "staged changes prevent replaying commits"
        );
        let entries = self
            .command(&["ls-files", "-v", "--stage", "--sparse", "-z"])?
            .output()?;
        ensure!(entries.status.success(), "cannot inspect Git index");
        let mut index = BTreeMap::new();
        for line in entries.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
            let tab = line
                .iter()
                .position(|b| *b == b'\t')
                .context("bad Git index")?;
            let header = std::str::from_utf8(&line[..tab])?;
            ensure!(
                header.starts_with("H ") && header.ends_with(" 0"),
                "unsupported Git index flags"
            );
            index.insert(&line[tab + 1..], header);
        }
        // A sandbox baseline may include uncommitted host edits. Check only
        // the first occurrence per path against the clean, locked index.
        let mut checked = std::collections::BTreeSet::new();
        for edit in history.commits.iter().flat_map(|c| &c.edits) {
            if checked.insert(&edit.path) {
                let expected = match &edit.before {
                    Some(old) => Some(format!("H {} {} 0", mode(old), self.blob(old, false)?)),
                    None => {
                        // --index-info can silently drop a conflicting file or
                        // an entire tracked subtree when adding a new path.
                        // The filtered worktree may omit those index entries.
                        let prefix = format!("{}/", edit.path);
                        let lower = std::ops::Bound::Included(prefix.as_bytes());
                        let mut descendants =
                            index.range::<[u8], _>((lower, std::ops::Bound::Unbounded));
                        ensure!(
                            descendants
                                .next()
                                .is_none_or(|(p, _)| !p.starts_with(prefix.as_bytes()))
                                && edit
                                    .path
                                    .match_indices('/')
                                    .all(|(n, _)| !index.contains_key(&edit.path.as_bytes()[..n])),
                            "new commit path overlaps a tracked file or directory"
                        );
                        None
                    }
                };
                ensure!(
                    index.get(edit.path.as_bytes()).copied() == expected.as_deref(),
                    "a committed path overlaps a host edit or filtered file"
                );
            }
        }
        Ok(())
    }

    // Prepare acquires the HEAD and branch locks and checks the old OID.
    // Recheck the branch name under those locks before touching any files.
    fn publish(
        &self,
        base: &Base,
        tip: &str,
        write_files: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut child = self
            .command(&[
                "update-ref",
                "-m",
                "capOS: apply reviewed commits",
                "--stdin",
            ])?
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let transaction = || -> Result<()> {
            let mut input = child
                .stdin
                .take()
                .context("missing Git transaction input")?;
            let mut output = BufReader::new(
                child
                    .stdout
                    .take()
                    .context("missing Git transaction status")?,
            );
            writeln!(input, "start\nupdate HEAD {tip} {}\nprepare", base.head)?;
            let mut line = String::new();
            for expected in ["start: ok\n", "prepare: ok\n"] {
                line.clear();
                output.read_line(&mut line)?;
                ensure!(line == expected, "could not lock the original Git branch");
            }
            ensure!(
                &self.base()? == base,
                "Git branch or HEAD changed during review"
            );
            write_files()?;
            writeln!(input, "commit")?;
            line.clear();
            output.read_line(&mut line)?;
            ensure!(
                line == "commit: ok\n",
                "could not commit the Git ref transaction"
            );
            Ok(())
        };
        // Closing stdin before commit aborts the prepared transaction and
        // releases its locks. Always reap the process, including on rejection.
        let result = transaction();
        let status = child.wait()?;
        result?;
        ensure!(status.success(), "cannot publish Git history");
        Ok(())
    }
}

fn oid(output: String) -> Result<String> {
    let id = output.trim_end_matches('\n');
    ensure!(
        id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a SHA-1 object ID"
    );
    Ok(id.to_owned())
}

fn mode(blob: &Blob) -> &'static str {
    if blob.executable { "100755" } else { "100644" }
}

fn regular(path: &Path, limit: u64) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= limit,
        "invalid Git metadata file"
    );
    Ok(file)
}

fn feed(mut cmd: Command, data: &[u8]) -> Result<String> {
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
    let sent = child
        .stdin
        .take()
        .context("missing Git input")?
        .write_all(data);
    let output = child.wait_with_output()?;
    sent?;
    ensure!(output.status.success(), "Git object or index update failed");
    Ok(String::from_utf8(output.stdout)?)
}

pub(crate) fn base(project: &Path, bundle: &Path) -> Result<Base> {
    Git::open(project, bundle)?.base()
}

pub(super) fn apply(
    project: &Path,
    bundle: &Path,
    history: &History,
    write_files: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut git = Git::open(project, bundle)?;
    ensure!(
        git.base()? == history.base,
        "Git branch or HEAD changed since staging"
    );
    git.policy.push_str(PUBLISH);
    let lock = git.repo.join("index.lock");
    let mut temp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock)
        .context("cannot lock Git index")?;
    // Keep the real index untouched until every edit has been approved.
    let result = (|| -> Result<()> {
        let mut original = regular(&git.repo.join("index"), 128 * 1024 * 1024)?;
        io::copy(&mut original, &mut temp)?;
        drop(temp);
        git.verify_index(history)?;
        let mut tip = history.base.head.clone();
        for commit in &history.commits {
            tip = git.replay(&tip, commit)?;
        }
        regular(&lock, 128 * 1024 * 1024)?.sync_all()?;
        git.publish(&history.base, &tip, write_files)?;
        fs::rename(&lock, git.repo.join("index"))
            .context("Git history updated but could not install the new index")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(lock);
    }
    result
}
