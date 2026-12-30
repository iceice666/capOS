//! Host-side replay. Only plumbing commands run here, on the host's own
//! objects. Preview reads the host index, while apply works on a locked copy.
//! No guest Git data structures are imported.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use cap_std::fs::Dir;
use capos::handlers::{changes::Changes, review, vm::Snapshot};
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

const INDEX_LIMIT: u64 = 128 * 1024 * 1024;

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

    fn verify_index(&self, history: &History, index: &Path) -> Result<()> {
        // Unlike write-tree, both commands can run under the read-only policy
        // for diff. Apply repeats them against its own locked copy.
        let inspect = |args: &[&str]| -> Result<Vec<u8>> {
            let output = self
                .command(args)?
                .env("GIT_INDEX_FILE", index)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()?;
            ensure!(
                output.status.success(),
                "cannot inspect Git index ({})",
                args[0]
            );
            Ok(output.stdout)
        };
        let staged = inspect(&[
            "diff-index",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            "HEAD",
            "--",
        ])?;
        let entries = inspect(&["ls-files", "-v", "--stage", "--sparse", "-z"])?;
        check_paths(&history.commits, &entries, &staged, |blob| {
            self.blob(blob, false)
        })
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

fn check_paths(
    commits: &[Commit],
    entries: &[u8],
    staged: &[u8],
    hash: impl Fn(&Blob) -> Result<String>,
) -> Result<()> {
    let mut conflicts = BTreeMap::new();
    for path in staged.split(|&b| b == 0).filter(|p| !p.is_empty()) {
        conflicts.insert(path, "staged host change (replay requires a clean index)");
    }
    let mut index = BTreeMap::new();
    for line in entries.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let tab = line
            .iter()
            .position(|b| *b == b'\t')
            .context("bad Git index")?;
        let header = std::str::from_utf8(&line[..tab])?;
        let path = &line[tab + 1..];
        if !header.starts_with("H ") || !header.ends_with(" 0") {
            conflicts.insert(path, "unsupported Git index flags or unmerged entry");
        }
        index.insert(path, header);
    }

    // Only the first input per path comes from the session snapshot. Later
    // inputs were checked against the preceding commit by History::validate.
    let mut checked = BTreeSet::new();
    for edit in commits.iter().flat_map(|c| &c.edits) {
        let path = edit.path.as_bytes();
        if !checked.insert(path) || conflicts.contains_key(path) {
            continue;
        }
        let reason = match (&edit.before, index.get(path).copied()) {
            (Some(_), None) => "untracked host file in the session snapshot",
            (Some(old), Some(header)) => {
                let expected = format!("H {} {} 0", mode(old), hash(old)?);
                if header == expected {
                    continue;
                }
                if header.split_ascii_whitespace().nth(1) == Some(mode(old)) {
                    "tracked host file has uncommitted content changes"
                } else {
                    "tracked host file differs in mode or type from the session snapshot"
                }
            }
            (None, Some(_)) => {
                "tracked host file was deleted or filtered from the session snapshot"
            }
            (None, None) => {
                // --index-info can silently drop a tracked file or a whole
                // subtree when a new path replaces it.
                let prefix = format!("{}/", edit.path);
                if index
                    .range::<&[u8], _>(prefix.as_bytes()..)
                    .next()
                    .is_some_and(|(p, _)| p.starts_with(prefix.as_bytes()))
                {
                    "new file would replace a tracked host directory"
                } else if edit
                    .path
                    .match_indices('/')
                    .any(|(n, _)| index.contains_key(&path[..n]))
                {
                    "new path is underneath a tracked host file"
                } else {
                    continue;
                }
            }
        };
        conflicts.insert(path, reason);
    }
    if !conflicts.is_empty() {
        let mut report = String::from("Git commit replay blocked by conflicts:");
        for (path, reason) in conflicts {
            write!(
                report,
                "\n  {}: {reason}",
                review::shown_name(&String::from_utf8_lossy(path))
            )?;
        }
        anyhow::bail!(report);
    }
    Ok(())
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

fn open_for_replay(project: &Path, bundle: &Path, history: &History) -> Result<Git> {
    let git = Git::open(project, bundle)?;
    ensure!(
        git.base()? == history.base,
        "Git branch or HEAD changed since staging"
    );
    Ok(git)
}

pub(super) fn preflight(project: &Path, bundle: &Path, history: &History) -> Result<()> {
    let git = open_for_replay(project, bundle, history)?;
    let index = git.repo.join("index");
    regular(&index, INDEX_LIMIT).context("cannot read Git index")?;
    git.verify_index(history, &index)
}

pub(super) fn apply(
    project: &Path,
    bundle: &Path,
    history: &History,
    recovery: &str,
    snapshot: &Snapshot,
    changes: &Changes,
    recheck: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let signals = capos::handlers::vm::Interrupts::install()?;
    let blocked = |err: anyhow::Error| anyhow::anyhow!("{err}\n{recovery}");
    let mut git = open_for_replay(project, bundle, history).map_err(blocked)?;
    let lock = git.repo.join("index.lock");
    let mut temp = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&lock)
        .context("cannot lock Git index")?;
    // Keep the real index untouched until every edit has been approved.
    let result = (|| -> Result<()> {
        let mut original = regular(&git.repo.join("index"), INDEX_LIMIT)?;
        io::copy(&mut original, &mut temp)?;
        drop(temp);
        git.verify_index(history, &lock).map_err(blocked)?;
        git.policy.push_str(PUBLISH);
        ensure!(
            git.read(&["write-tree"])? == git.read(&["rev-parse", "--verify", "HEAD^{tree}"])?,
            "staged changes prevent replaying commits"
        );
        let mut tip = history.base.head.clone();
        for commit in &history.commits {
            tip = git.replay(&tip, commit)?;
        }
        regular(&lock, INDEX_LIMIT)?.sync_all()?;
        // A private directory on the repository volume holds prepared files
        // and, once exchanged, their originals. The Git subprocess has no
        // access to it. Keep index.lock until the branch transaction resolves.
        let scratch = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .prefix("capos-apply-")
            .tempdir_in(&git.repo)?;
        let private = Dir::open_ambient_dir(scratch.path(), cap_std::ambient_authority())?;
        let mut files = snapshot.prepare_history(changes, &private)?;
        let index = git.repo.join("index");
        let old = scratch.path().join("original-index");
        let new = scratch.path().join("prepared-index");
        let mut installed = false;
        let mut committing = false;
        let result = git.publish(&history.base, &tip, || {
            ensure!(!signals.interrupted(), "Git replay interrupted");
            recheck()?;
            files.install()?;
            // Use extra links so both index versions stay available without
            // ever releasing the index lock or truncating the live index.
            fs::hard_link(&index, &old).context("cannot back up Git index")?;
            fs::hard_link(&lock, &new).context("cannot stage Git index")?;
            fs::rename(&new, &index).context("cannot install Git index")?;
            installed = true;
            ensure!(!signals.interrupted(), "Git replay interrupted");
            committing = true;
            Ok(())
        });
        let Err(error) = result else { return Ok(()) };
        if committing {
            // A lost reply after sending commit does not imply an abort.
            // Never undo a worktree underneath a successfully updated HEAD.
            let published = Base {
                head: tip,
                ..history.base.clone()
            };
            match git.base() {
                Ok(base) if base == history.base => (),
                Ok(base) if base == published => return Ok(()),
                _ => anyhow::bail!(
                    "{error:#}; cannot confirm Git ref state, inspect HEAD and index before retrying. Recovery files: {:?}",
                    scratch.keep()
                ),
            }
        }
        let index_undo = if installed {
            fs::rename(&old, &index)
        } else {
            Ok(())
        };
        let workspace_undo = files.rollback();
        if index_undo.is_err() || workspace_undo.is_err() {
            let mut report = format!("{error:#}");
            if let Err(e) = index_undo {
                write!(report, "\nGit index rollback failed: {e}")?;
            }
            if let Err(e) = workspace_undo {
                write!(report, "\n{e:#}")?;
            }
            anyhow::bail!("{report}\nRecovery files: {:?}", scratch.keep());
        }
        Err(error)
    })();
    if let Err(e) = fs::remove_file(&lock) {
        eprintln!("capos: could not release Git index lock: {e}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changeset::history::Edit;

    fn commit(edits: &[(&str, Option<&str>)]) -> Commit {
        Commit {
            author: "Tester".into(),
            email: "test@example.invalid".into(),
            date: "1609459200 +0000".into(),
            message: "revision".into(),
            edits: edits
                .iter()
                .map(|&(path, before)| Edit {
                    path: path.into(),
                    before: before.map(|id| Blob {
                        executable: false,
                        data: id.into(),
                    }),
                    after: Some(Blob {
                        executable: false,
                        data: b"updated".to_vec(),
                    }),
                })
                .collect(),
        }
    }

    fn hash(blob: &Blob) -> Result<String> {
        Ok(String::from_utf8(blob.data.clone())?)
    }

    #[test]
    fn checks_only_the_first_version_of_each_path() {
        let commits = [
            commit(&[("file", Some("original")), ("dir/new", None)]),
            commit(&[("file", Some("updated")), ("dir/new", Some("updated"))]),
        ];
        let entries = b"H 100644 original 0\tfile\0H 100644 other 0\tdir/newer\0";
        check_paths(&commits, entries, b"", hash).unwrap();
    }

    #[test]
    fn reports_every_overlap_once_in_path_order_without_file_contents() {
        let commits = [
            commit(&[
                ("untracked file", Some("private")),
                ("edit", Some("private")),
                ("clean", Some("same")),
            ]),
            commit(&[("edit", Some("updated")), ("mode", Some("same"))]),
        ];
        let entries = b"H 100644 same 0\tclean\0H 100644 original 0\tedit\0H 100755 same 0\tmode\0";
        let err = check_paths(&commits, entries, b"staged\0", hash).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Git commit replay blocked by conflicts:
  edit: tracked host file has uncommitted content changes
  mode: tracked host file differs in mode or type from the session snapshot
  staged: staged host change (replay requires a clean index)
  untracked file: untracked host file in the session snapshot"
        );
    }

    #[test]
    fn additions_cannot_replace_filtered_files_or_tracked_subtrees() {
        let commits = [commit(&[
            ("exact", None),
            ("file/sub/new", None),
            ("dir", None),
        ])];
        let entries = b"H 100644 a 0\texact\0H 100644 b 0\tfile\0H 100644 c 0\tdir/hidden\xff\0";
        let err = check_paths(&commits, entries, b"", hash)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exact: tracked host file was deleted or filtered"));
        assert!(err.contains("file/sub/new: new path is underneath a tracked host file"));
        assert!(err.contains("dir: new file would replace a tracked host directory"));
        assert!(!err.contains("hidden"));
    }

    #[test]
    fn unsupported_index_flags_still_block_replay_and_host_names_are_sanitized() {
        let err = check_paths(
            &[],
            b"h 100644 a 0\tbad\nname\0",
            b"file\x1b[2J\xff\0",
            hash,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("bad�name: unsupported Git index flags"));
        assert!(err.contains("file�[2J�: staged host change"));
        assert_eq!(err.lines().count(), 3);
        assert!(check_paths(&[], b"invalid\0", b"", hash).is_err());
    }
}
