//! Stage the final Codex files on the same volume as the Git index. Each
//! exchange leaves the original inode in private storage for reverse replay.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use cap_std::fs::{Dir, MetadataExt, OpenOptions, OpenOptionsExt, Permissions, PermissionsExt};

use super::stage::{Node, WorkspaceCopy, open_entry};
use super::{Snapshot, Workspace};
use crate::handlers::changes::{Change, Changes};
use crate::handlers::export_check::MAX_CHECKED;
use crate::handlers::fs::export_mode;

#[derive(Clone, Copy)]
enum Operation {
    Add,
    Replace,
    Remove,
}

// rename changes ctime, but not the file's modification time. Check both
// identity and ordinary in-place changes before replacing or undoing a leaf.
#[derive(PartialEq)]
struct Stamp {
    id: (u64, u64),
    mode: u32,
    size: u64,
    modified: (i64, i64),
}

impl From<cap_std::fs::Metadata> for Stamp {
    fn from(meta: cap_std::fs::Metadata) -> Self {
        Self {
            id: (meta.dev(), meta.ino()),
            mode: meta.mode(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
        }
    }
}

struct Entry {
    path: PathBuf,
    op: Operation,
    original: Option<Stamp>,
    installed: Option<Stamp>,
}

pub struct HistoryFiles<'a> {
    snapshot: &'a Snapshot,
    root: Dir,
    private: &'a Dir,
    entries: Vec<Entry>,
    applied: usize,
    created: BTreeMap<PathBuf, (u64, u64)>,
}

impl Snapshot {
    /// Only individual, visible leaves can occur in a native export. Recheck
    /// policy against the complete set before modifying any host files.
    pub fn prepare_history<'a>(
        &'a self,
        changes: &Changes,
        private: &'a Dir,
    ) -> Result<HistoryFiles<'a>> {
        ensure!(changes.unusable().is_empty(), "invalid history export");
        let root = Dir::from_std_file(self.host.mount()?.dir.into());
        let mut written = BTreeSet::new();
        for change in changes.list() {
            if let Change::File { path, .. } = change {
                for part in Path::new(path)
                    .ancestors()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    written.insert(part.to_string_lossy().into_owned());
                }
            }
        }
        let mut entries = Vec::new();
        changes.replay(|change, content| {
            let path = Path::new(change.path());
            let mut prepare = || -> Result<Entry> {
                WorkspaceCopy::check_codex_root(path)?;
                let before = self.baseline.get(path);
                let (op, mode) = match (change, before) {
                    (Change::File { .. }, Some(Node::File(mode, _))) => {
                        (Operation::Replace, Some(*mode))
                    }
                    (Change::File { .. }, None) => {
                        super::stage::check_addition(root.try_clone()?, &self.baseline, path)?;
                        (Operation::Add, None)
                    }
                    (Change::Remove { .. }, Some(Node::File(..) | Node::Link(_))) => {
                        (Operation::Remove, None)
                    }
                    _ => bail!("unsupported history export"),
                };
                let original = if matches!(op, Operation::Add) {
                    None
                } else {
                    Some(Stamp::from(root.symlink_metadata(path)?))
                };
                let mut installed = None;
                if let Change::File {
                    executable, size, ..
                } = change
                {
                    let mut prefix = Vec::new();
                    content.take(MAX_CHECKED + 1).read_to_end(&mut prefix)?;
                    self.check_commit_file(change.path(), &prefix, &written)?;
                    let mut file = private.open_with(
                        entries.len().to_string(),
                        OpenOptions::new().write(true).create_new(true).mode(0o600),
                    )?;
                    file.write_all(&prefix)?;
                    let len = prefix.len() as u64 + io::copy(content, &mut file)?;
                    ensure!(len == *size, "truncated file");
                    file.set_permissions(Permissions::from_mode(export_mode(mode, *executable)))?;
                    file.sync_all()?;
                    installed = Some(Stamp::from(file.metadata()?));
                }
                Ok(Entry {
                    path: path.to_owned(),
                    op,
                    original,
                    installed,
                })
            };
            let entry =
                prepare().map_err(|e| io::Error::other(format!("preparing {path:?}: {e}")))?;
            entries.push(entry);
            Ok(())
        })?;
        // Retain the slot mapping if the host later refuses a rollback.
        let mut map = private.open_with(
            "paths.json",
            OpenOptions::new().write(true).create_new(true).mode(0o600),
        )?;
        serde_json::to_writer(
            &mut map,
            &entries.iter().map(|e| &e.path).collect::<Vec<_>>(),
        )?;
        Ok(HistoryFiles {
            snapshot: self,
            root,
            private,
            entries,
            applied: 0,
            created: BTreeMap::new(),
        })
    }
}

impl HistoryFiles<'_> {
    pub fn install(&mut self) -> Result<()> {
        ensure!(self.applied == 0, "history already installed");
        self.snapshot.recheck()?;
        for (slot, entry) in self.entries.iter().enumerate() {
            let dir = parent(
                &self.root,
                self.snapshot,
                &mut self.created,
                &entry.path,
                Some(self.private),
            )?;
            entry
                .exchange(&dir, self.private, slot, false)
                .with_context(|| format!("cannot install {:?} in workspace", entry.path))?;
            self.applied += 1;
            // Account for the exchange before checking what actually moved.
            // A writer could have replaced the file after the first stat.
            entry.check_displaced(self.private, slot, false)?;
        }
        Ok(())
    }

    pub fn rollback(mut self) -> Result<()> {
        let mut failures = Vec::new();
        for (slot, entry) in self.entries[..self.applied].iter().enumerate().rev() {
            let result = parent(
                &self.root,
                self.snapshot,
                &mut self.created,
                &entry.path,
                None,
            )
            .and_then(|dir| entry.exchange(&dir, self.private, slot, true))
            .and_then(|()| entry.check_displaced(self.private, slot, true));
            if let Err(e) = result {
                failures.push(format!("{:?}: {e}", entry.path));
            }
        }
        // Child directories sort after their ancestors. Never remove contents
        // added by another writer, even if the directory was ours.
        for (path, id) in self.created.iter().rev() {
            let remove = || -> io::Result<()> {
                let meta = self.root.symlink_metadata(path)?;
                if (meta.dev(), meta.ino()) != *id {
                    return Err(io::Error::other("directory changed"));
                }
                self.root.remove_dir(path)
            };
            if let Err(e) = remove() {
                failures.push(format!("{path:?}: {e}"));
            }
        }
        ensure!(
            failures.is_empty(),
            "workspace rollback failed: {}",
            failures.join(", ")
        );
        Ok(())
    }
}

// Resolve only single names through pinned directories, including on undo.
fn parent(
    root: &Dir,
    snapshot: &Snapshot,
    created: &mut BTreeMap<PathBuf, (u64, u64)>,
    path: &Path,
    staging: Option<&Dir>,
) -> Result<Dir> {
    let mut dir = root.try_clone()?;
    let mut relative = PathBuf::new();
    for name in path.parent().context("missing parent")? {
        relative.push(name);
        let expected = match snapshot.baseline.get(&relative) {
            Some(Node::Directory(dev, ino, _)) => (*dev, *ino),
            None => match created.get(&relative) {
                Some(id) => *id,
                None => {
                    // Record the directory's identity before we need to open
                    // it on the host. Even an open failure must be reversible.
                    let staging = staging.context("missing installed directory")?;
                    staging.create_dir("parent")?;
                    let meta = staging.symlink_metadata("parent")?;
                    let id = (meta.dev(), meta.ino());
                    exchange(&dir, name, staging, "parent", Operation::Add, false)
                        .with_context(|| format!("cannot create {relative:?}"))?;
                    created.insert(relative.clone(), id);
                    id
                }
            },
            _ => bail!("invalid parent {relative:?}"),
        };
        let child = open_entry(&dir, &CString::new(name.as_bytes())?)?;
        let meta = child.metadata()?;
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.is_dir() && expected == (meta.dev(), meta.ino()),
            "directory changed: {relative:?}"
        );
        dir = Dir::from_std_file(child);
    }
    Ok(dir)
}

impl Entry {
    fn exchange(&self, dir: &Dir, private: &Dir, slot: usize, undo: bool) -> Result<()> {
        let name = self.path.file_name().context("missing file name")?;
        if let Some(expected) = if undo {
            &self.installed
        } else {
            &self.original
        } {
            ensure!(
                Stamp::from(dir.symlink_metadata(name)?) == *expected,
                "file changed during apply"
            );
        }
        exchange(dir, name, private, &slot.to_string(), self.op, undo)
    }

    fn check_displaced(&self, private: &Dir, slot: usize, undo: bool) -> Result<()> {
        let expected = if undo {
            &self.installed
        } else {
            &self.original
        };
        if let Some(expected) = expected {
            ensure!(
                Stamp::from(private.symlink_metadata(slot.to_string())?) == *expected,
                "file changed during exchange: {:?}",
                self.path
            );
        }
        Ok(())
    }
}

fn exchange(
    dir: &Dir,
    name: &OsStr,
    private: &Dir,
    slot: &str,
    op: Operation,
    undo: bool,
) -> Result<()> {
    let name = CString::new(name.as_bytes())?;
    let backup = CString::new(slot)?;
    let dest = (dir.as_raw_fd(), name.as_ptr());
    let stage = (private.as_raw_fd(), backup.as_ptr());
    let (from, to) = if matches!(op, Operation::Remove) ^ undo {
        (dest, stage)
    } else {
        (stage, dest)
    };
    let flags = if matches!(op, Operation::Replace) {
        libc::RENAME_SWAP
    } else {
        libc::RENAME_EXCL
    };
    // SAFETY: both C strings and pinned directory descriptors remain live.
    // Neither name can include a slash or refer to a parent directory.
    if unsafe { libc::renameatx_np(from.0, from.1, to.0, to.1, flags) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::fs::DirWorkspace;
    use std::fs;

    #[test]
    fn rollback_keeps_a_late_host_edit_and_restores_other_files() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let project = tmp.path().join("project");
        let work = tmp.path().join("work");
        fs::create_dir(&project)?;
        for name in ["a", "b"] {
            fs::write(project.join(name), "host")?;
        }
        let session =
            Snapshot::capture_codex(DirWorkspace::open(&project)?, &project, Some(&work))?;
        fs::write(work.join("a"), "session")?;
        fs::write(work.join("b"), "session")?;
        let changes = session.codex_changes()?;
        let private = Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority())?;
        let replay = Snapshot::capture_codex(DirWorkspace::open(&project)?, &project, None)?;
        let mut files = replay.prepare_history(&changes, &private)?;
        files.install()?;
        fs::write(project.join("b"), "later host edit")?;
        let error = files.rollback().unwrap_err();
        assert!(
            error.to_string().contains("file changed during apply"),
            "{error}"
        );
        assert_eq!(fs::read(project.join("a"))?, b"host");
        assert_eq!(fs::read(project.join("b"))?, b"later host edit");
        assert_eq!(private.read("1")?, b"host");
        Ok(())
    }
}
