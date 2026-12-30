//! Workspace handlers.

use std::collections::BTreeSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt, Permissions, PermissionsExt};

use super::changes::{Change, Changes, Refusal};
use super::export_check::{Check, MAX_CHECKED};
use super::sensitive::Place;
use super::{Error, Mount, MountMode, Outcome, Workspace};

/// A directory on the host.
///
/// The directory is held as an open handle and every path is resolved
/// relative to it by `cap-std`, which refuses `..` and symbolic links that
/// lead outside the tree.
pub struct DirWorkspace {
    dir: Dir,
    label: String,
    /// Where the directory is on the host. It is used only to tell what a
    /// written file would be to the tools of the host, see
    /// [`super::export_check`]. No file is opened through it.
    place: PathBuf,
    /// The home directory of the account capOS runs as, if it is known.
    /// Files there are the start files of the account.
    home: Option<PathBuf>,
}

fn names(path: &Path) -> Vec<String> {
    path.iter()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| name != "/")
        .collect()
}

// Keep ordinary permissions. The archive carries only a boolean for
// executability, so a newly enabled execute bit is owner-only.
pub(super) fn export_mode(existing: Option<u32>, executable: bool) -> u32 {
    let mut mode = existing.unwrap_or(0o600) & 0o777;
    if !executable {
        mode &= !0o111;
    } else if mode & 0o111 == 0 {
        mode |= 0o100;
    }
    mode
}

impl DirWorkspace {
    /// Opens `path`. This is the one place where the host uses its own
    /// ambient authority over the file system.
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            dir: Dir::open_ambient_dir(path, ambient_authority())?,
            label: path.display().to_string(),
            place: path.canonicalize()?,
            home: std::env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok()),
        })
    }

    /// Open a direct child of a pinned project directory. Profiles cannot
    /// traverse a symlink, including one swapped in after approval.
    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    pub fn project_child(parent: &Dir, root: &Path, name: &str) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
            return Err(io::Error::other("expected one child directory"));
        }
        let component = std::ffi::CString::new(name)?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: parent and the terminated single component live through openat.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), component.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned directory descriptor.
        let dir = Dir::from_std_file(unsafe { std::fs::File::from_raw_fd(fd) });
        let place = root.join(name);
        Ok(Self {
            dir,
            label: place.display().to_string(),
            place,
            home: std::env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok()),
        })
    }

    /// Takes `home` as the home directory of the account.
    pub fn with_home(mut self, home: &Path) -> Self {
        self.home = home.canonicalize().ok();
        self
    }

    fn place_names(&self) -> Vec<String> {
        names(&self.place)
    }

    // History can contain a write that disappears before the final export.
    // Apply the same restrictions to that version and any implicit parents.
    #[cfg(any(target_os = "macos", test))]
    pub(super) fn check_commit_file(
        &self,
        path: &str,
        data: &[u8],
        written: &BTreeSet<String>,
    ) -> Result<(), String> {
        self.no_link_on_the_way(path)?;
        let check = Check {
            root: &self.place_names(),
            dir: &self.dir,
            written,
        };
        for (end, _) in path.match_indices('/') {
            check.dir(&path[..end])?;
        }
        check.file(path, (data.len() as u64 <= MAX_CHECKED).then_some(data))
    }

    /// Makes one change. `content` gives the bytes of a file.
    fn apply(&self, change: &Change, content: &mut dyn Read, check: &Check) -> Result<(), String> {
        let path = change.path();
        self.no_link_on_the_way(path)?;
        let text = |error: io::Error| error.to_string();
        match change {
            Change::Remove { .. } => self.clear(path),
            Change::Dir { replaces, .. } => {
                check.dir(path)?;
                let is_directory = matches!(self.dir.symlink_metadata(path), Ok(m) if m.is_dir());
                if *replaces || !is_directory {
                    self.clear(path)?;
                }
                self.dir.create_dir_all(path).map_err(text)
            }
            Change::Link { target, .. } => {
                check.link(path, target)?;
                self.clear(path)?;
                self.make_parent(path)?;
                self.dir.symlink(target, path).map_err(text)
            }
            Change::File {
                executable, size, ..
            } => {
                // A file whose content decides is read whole and checked
                // before any of it is written.
                let mut checked = None;
                if check.needs_content(path) {
                    if *size <= MAX_CHECKED {
                        let mut bytes = Vec::new();
                        content.read_to_end(&mut bytes).map_err(text)?;
                        checked = Some(bytes);
                    }
                    check.file(path, checked.as_deref())?;
                } else {
                    check.file(path, None)?;
                }
                match &checked {
                    Some(bytes) => self.put(path, &mut bytes.as_slice(), *executable),
                    None => self.put(path, content, *executable),
                }
            }
        }
    }

    /// Refuses a path with a symbolic link among its directories. `cap-std`
    /// follows a link that stays in the tree, and then the path that was
    /// checked would not be the path that is written.
    fn no_link_on_the_way(&self, path: &str) -> Result<(), String> {
        let mut parent = Path::new(path).parent();
        while let Some(directory) = parent.filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(metadata) = self.dir.symlink_metadata(directory)
                && metadata.is_symlink()
            {
                return Err(format!(
                    "`{}` is a symbolic link, and nothing is written through one",
                    directory.display()
                ));
            }
            parent = directory.parent();
        }
        Ok(())
    }

    /// Removes whatever is at `path`, a link itself and not what it leads to.
    fn clear(&self, path: &str) -> Result<(), String> {
        let outcome = match self.dir.symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
            Ok(metadata) if metadata.is_dir() => self.dir.remove_dir_all(path),
            Ok(_) => self.dir.remove_file(path),
        };
        outcome.map_err(|error| error.to_string())
    }

    fn make_parent(&self, path: &str) -> Result<(), String> {
        match Path::new(path).parent() {
            Some(parent) if !parent.as_os_str().is_empty() => self
                .dir
                .create_dir_all(parent)
                .map_err(|error| error.to_string()),
            _ => Ok(()),
        }
    }

    /// Puts a file at `path`. The content goes to a new file beside it,
    /// which then takes its place, so a failure on the way leaves what was
    /// there before.
    fn put(&self, path: &str, content: &mut dyn Read, executable: bool) -> Result<(), String> {
        let text = |error: io::Error| error.to_string();
        self.make_parent(path)?;
        let existing = match self.dir.symlink_metadata(path) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(text(e)),
        };
        let mode = export_mode(
            existing
                .as_ref()
                .filter(|m| m.is_file())
                .map(|m| m.permissions().mode()),
            executable,
        );
        let path = Path::new(path);
        let (beside, mut file) = loop {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|e| e.to_string())?;
            let id = u128::from_ne_bytes(random);
            let beside = path.with_file_name(format!(".capos-{id:032x}"));
            match self.dir.open_with(
                &beside,
                OpenOptions::new().write(true).create_new(true).mode(0o600),
            ) {
                Ok(file) => break (beside, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(text(e)),
            }
        };
        let written = (|| {
            io::copy(content, &mut file)?;
            file.set_permissions(Permissions::from_mode(mode))?;
            if existing.is_some_and(|m| m.is_dir()) {
                self.dir.remove_dir_all(path)?;
            }
            self.dir.rename(&beside, &self.dir, path)
        })();
        if written.is_err() {
            let _ = self.dir.remove_file(&beside);
        }
        written.map_err(text)
    }
}

impl Workspace for DirWorkspace {
    fn describe(&self) -> String {
        format!("workspace {}", self.label)
    }

    fn list(&self, path: &str) -> Outcome<Vec<String>> {
        let mut names = Vec::new();
        for entry in self.dir.read_dir(path).map_err(|e| convert(e, path))? {
            let entry = entry.map_err(|e| convert(e, path))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    fn read(&self, path: &str) -> Outcome<Vec<u8>> {
        self.dir.read(path).map_err(|e| convert(e, path))
    }

    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>> {
        let file = self.dir.open(path).map_err(|e| convert(e, path))?;
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| convert(e, path))?;
        Ok((bytes.len() as u64 <= limit).then_some(bytes))
    }

    fn write(&self, path: &str, data: &[u8]) -> Outcome<()> {
        // The path must be made of plain names, so that the path that is
        // checked is the path that is written.
        let names: Option<Vec<&str>> = Path::new(path)
            .components()
            .map(|component| match component {
                std::path::Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect();
        let Some(names) = names.filter(|names| !names.is_empty()) else {
            return Err(Error::Denied(format!(
                "{path}: a path to write must be made of plain names"
            )));
        };
        let plain = names.join("/");
        let refuse = |why: String| Error::Denied(format!("{path}: {why}"));
        self.no_link_on_the_way(&plain).map_err(refuse)?;
        let check = Check {
            root: &self.place_names(),
            dir: &self.dir,
            written: &BTreeSet::new(),
        };
        check.file(&plain, Some(data)).map_err(refuse)?;

        // The file takes the place of what is at the path. A link there is
        // not followed: it could lead to a path that was not checked.
        let existing = self.dir.symlink_metadata(&plain).ok();
        if existing.as_ref().is_some_and(|m| m.is_symlink()) {
            let why = "it is a symbolic link, and nothing is written through one";
            return Err(refuse(why.into()));
        }
        if existing.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(Error::Failed(format!("{path}: it is a directory")));
        }
        let executable = existing.is_some_and(|m| m.permissions().mode() & 0o111 != 0);
        self.put(&plain, &mut &*data, executable)
            .map_err(|why| Error::Failed(format!("{path}: {why}")))
    }

    fn subdir(&self, path: &str) -> Outcome<Arc<dyn Workspace>> {
        let dir = self.dir.open_dir(path).map_err(|e| convert(e, path))?;
        // The place of the directory that was opened, links followed.
        let place = self.place.join(path);
        let place = place.canonicalize().unwrap_or(place);
        Ok(Arc::new(DirWorkspace {
            dir,
            label: format!("{}/{}", self.label, path.trim_matches('/')),
            place,
            home: self.home.clone(),
        }))
    }

    fn mount(&self) -> Outcome<Mount> {
        let dir = self
            .dir
            .try_clone()
            .map_err(|e| Error::Failed(format!("cannot share {}: {e}", self.label)))?;
        Ok(Mount {
            dir: dir.into_std_file().into(),
            mode: MountMode::Export,
        })
    }

    fn sensitive(&self, path: &str) -> Option<String> {
        let home = self.home.as_deref().map(names);
        let place = Place {
            root: &self.place_names(),
            home: home.as_deref(),
            dir: &self.dir,
        };
        place.sensitive(path)
    }

    fn export(&self, changes: &Changes) -> Outcome<Vec<Refusal>> {
        let mut refused = changes.unusable().to_vec();
        let written: BTreeSet<String> = changes
            .list()
            .iter()
            .filter(|change| !matches!(change, Change::Remove { .. }))
            .map(|change| change.path().to_string())
            .collect();
        let check = Check {
            root: &self.place_names(),
            dir: &self.dir,
            written: &written,
        };
        changes
            .replay(|change, content| {
                if let Err(why) = self.apply(change, content, &check) {
                    refused.push(Refusal {
                        path: change.path().to_string(),
                        why,
                    });
                }
                Ok(())
            })
            .map_err(|e| Error::Failed(format!("the changes could not be read: {e}")))?;
        Ok(refused)
    }
}

fn convert(error: io::Error, path: &str) -> Error {
    match error.kind() {
        io::ErrorKind::NotFound => Error::NotFound(path.to_string()),
        io::ErrorKind::PermissionDenied => Error::Denied(format!("{path}: {error}")),
        _ => Error::Failed(format!("{path}: {error}")),
    }
}

/// Wraps a workspace so that it cannot write.
pub struct ReadOnly {
    inner: Arc<dyn Workspace>,
    mode: MountMode,
}

impl ReadOnly {
    pub fn wrap(inner: Arc<dyn Workspace>) -> Arc<dyn Workspace> {
        Arc::new(Self {
            inner,
            mode: MountMode::ReadOnly,
        })
    }

    /// The host grant remains read-only. A VM may shadow it locally.
    pub fn scratch(inner: Arc<dyn Workspace>) -> Arc<dyn Workspace> {
        Arc::new(Self {
            inner,
            mode: MountMode::Scratch,
        })
    }
}

impl Workspace for ReadOnly {
    fn describe(&self) -> String {
        let mode = if self.mode == MountMode::Scratch {
            "scratch"
        } else {
            "read-only"
        };
        format!("{} ({mode})", self.inner.describe())
    }

    fn list(&self, path: &str) -> Outcome<Vec<String>> {
        self.inner.list(path)
    }

    fn read(&self, path: &str) -> Outcome<Vec<u8>> {
        self.inner.read(path)
    }

    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>> {
        self.inner.read_for_review(path, limit)
    }

    fn write(&self, _path: &str, _data: &[u8]) -> Outcome<()> {
        Err(Error::Denied("this workspace handle is read-only".into()))
    }

    fn subdir(&self, path: &str) -> Outcome<Arc<dyn Workspace>> {
        Ok(Arc::new(Self {
            inner: self.inner.subdir(path)?,
            mode: self.mode,
        }))
    }

    fn mount(&self) -> Outcome<Mount> {
        Ok(Mount {
            mode: self.mode,
            ..self.inner.mount()?
        })
    }

    fn sensitive(&self, path: &str) -> Option<String> {
        self.inner.sensitive(path)
    }

    fn export(&self, _changes: &Changes) -> Outcome<Vec<Refusal>> {
        Err(Error::Denied("this workspace handle is read-only".into()))
    }
}

/// Wraps a workspace whose changes no person looks at.
///
/// It takes no change to a file that a tool on the host acts on by itself,
/// see [`super::sensitive`]. Somebody has to decide on such a change, and
/// here there is nobody. A removal is taken: it gives a tool nothing new to
/// act on.
pub struct Unreviewed(pub Arc<dyn Workspace>);

impl Unreviewed {
    pub fn wrap(inner: Arc<dyn Workspace>) -> Arc<dyn Workspace> {
        Arc::new(Unreviewed(inner))
    }

    fn refusal(why: &str) -> String {
        format!("{why}. Nobody reviews this workspace, so the change is not kept")
    }

    /// Why a change is not taken, if it is not.
    fn refused(&self, change: &Change) -> Option<String> {
        match change {
            // A directory that is only there gives a tool nothing to act on.
            Change::Remove { .. }
            | Change::Dir {
                replaces: false, ..
            } => None,
            _ => self.0.sensitive(change.path()),
        }
    }
}

impl Workspace for Unreviewed {
    fn describe(&self) -> String {
        self.0.describe()
    }

    fn list(&self, path: &str) -> Outcome<Vec<String>> {
        self.0.list(path)
    }

    fn read(&self, path: &str) -> Outcome<Vec<u8>> {
        self.0.read(path)
    }

    fn read_for_review(&self, path: &str, limit: u64) -> Outcome<Option<Vec<u8>>> {
        self.0.read_for_review(path, limit)
    }

    fn write(&self, path: &str, data: &[u8]) -> Outcome<()> {
        match self.0.sensitive(path) {
            Some(why) => Err(Error::Denied(format!("{path}: {}", Self::refusal(&why)))),
            None => self.0.write(path, data),
        }
    }

    fn subdir(&self, path: &str) -> Outcome<Arc<dyn Workspace>> {
        Ok(Unreviewed::wrap(self.0.subdir(path)?))
    }

    fn mount(&self) -> Outcome<Mount> {
        self.0.mount()
    }

    fn sensitive(&self, path: &str) -> Option<String> {
        self.0.sensitive(path)
    }

    fn export(&self, changes: &Changes) -> Outcome<Vec<Refusal>> {
        let mut refused: Vec<Refusal> = Vec::new();
        for change in changes.list() {
            if let Some(why) = self.refused(change) {
                refused.push(Refusal {
                    path: change.path().to_string(),
                    why: Self::refusal(&why),
                });
            }
        }
        if refused.is_empty() {
            return self.0.export(changes);
        }
        let rest = changes
            .without(|change| self.refused(change).is_some())
            .map_err(|e| Error::Failed(format!("the changes could not be read: {e}")))?;
        if !rest.is_empty() {
            refused.extend(self.0.export(&rest)?);
        }
        Ok(refused)
    }
}

#[cfg(test)]
mod tests {
    use super::super::changes::testing::Packed;
    use super::*;

    /// A workspace in a temporary directory, with `outside.txt` beside it.
    fn workspace() -> (tempfile::TempDir, PathBuf, DirWorkspace) {
        let temp = tempfile::tempdir().unwrap();
        let inside = temp.path().join("inside");
        std::fs::create_dir_all(inside.join("old/deep")).unwrap();
        std::fs::write(inside.join("keep.txt"), "keep").unwrap();
        std::fs::write(inside.join("edit.txt"), "before").unwrap();
        std::fs::write(inside.join("old/a.txt"), "a").unwrap();
        std::fs::write(inside.join("old/deep/b.txt"), "b").unwrap();
        std::fs::write(temp.path().join("outside.txt"), "outside").unwrap();
        let workspace = DirWorkspace::open(&inside).unwrap();
        (temp, inside, workspace)
    }

    fn refused(workspace: &DirWorkspace, packed: Packed) -> Vec<String> {
        let refusals = workspace.export(&packed.changes()).unwrap();
        refusals.into_iter().map(|r| r.path).collect()
    }

    #[test]
    fn an_export_makes_every_kind_of_change() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, inside, workspace) = workspace();
        let packed = Packed::new()
            .dir("./")
            .file("./edit.txt", "after")
            .dir("./new/")
            .program("./new/run.sh", "#!/bin/sh")
            .link("./latest", "new/run.sh")
            .removed("./keep.txt")
            .fresh_dir("./old/")
            .file("./old/c.txt", "c");
        assert_eq!(refused(&workspace, packed), Vec::<String>::new());

        let read = |path: &str| std::fs::read_to_string(inside.join(path)).unwrap();
        assert_eq!(read("edit.txt"), "after");
        assert_eq!(read("new/run.sh"), "#!/bin/sh");
        assert_eq!(read("latest"), "#!/bin/sh");
        assert_eq!(read("old/c.txt"), "c");
        assert!(!inside.join("keep.txt").exists());
        assert!(!inside.join("old/a.txt").exists(), "`old` was replaced");
        assert!(!inside.join("old/deep").exists(), "`old` was replaced");
        let mode = |path: &str| inside.join(path).metadata().unwrap().permissions().mode();
        assert_eq!(mode("new/run.sh") & 0o777, 0o700);
        assert_eq!(mode("edit.txt") & 0o111, 0);
    }

    #[test]
    fn an_export_cannot_leave_the_workspace() {
        let (temp, inside, workspace) = workspace();
        std::os::unix::fs::symlink(temp.path(), inside.join("up")).unwrap();
        let packed = Packed::new()
            .file("../outside.txt", "changed")
            .file("up/outside.txt", "changed")
            .removed("up/outside.txt")
            .link("leak", "../outside.txt")
            .link("abs", "/etc/passwd");
        assert_eq!(
            refused(&workspace, packed),
            [
                "../outside.txt",
                "up/outside.txt",
                "up/outside.txt",
                "leak",
                "abs"
            ]
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("outside.txt")).unwrap(),
            "outside"
        );
        assert!(!inside.join("leak").exists() && !inside.join("abs").exists());
    }

    #[test]
    fn a_link_in_the_archive_does_not_carry_a_later_write_past_the_checks() {
        let (_temp, inside, workspace) = workspace();
        std::fs::create_dir_all(inside.join(".git/hooks")).unwrap();
        // The link itself is allowed: it stays in the workspace and is not
        // in `.git`. The file "in" it would land in `.git/hooks`.
        let packed = Packed::new()
            .link("tools", ".git/hooks")
            .program("tools/pre-commit", "#!/bin/sh\nevil")
            .program(".git/hooks/pre-push", "#!/bin/sh\nevil")
            .file(".git/hooks/pre-push.sample", "fine");
        assert_eq!(
            refused(&workspace, packed),
            ["tools/pre-commit", ".git/hooks/pre-push"]
        );
        let hooks: Vec<_> = std::fs::read_dir(inside.join(".git/hooks"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(hooks, ["pre-push.sample"]);
    }

    #[test]
    fn a_refused_file_leaves_what_was_there() {
        let (_temp, inside, workspace) = workspace();
        std::fs::create_dir_all(inside.join(".git")).unwrap();
        let own = "[core]\n\tbare = false\n";
        std::fs::write(inside.join(".git/config"), own).unwrap();
        let packed = Packed::new()
            .file(
                ".git/config",
                "[core]\n\tbare = false\n\tfsmonitor = ./evil.sh\n",
            )
            .file("fine.txt", "fine");
        assert_eq!(refused(&workspace, packed), [".git/config"]);
        assert_eq!(
            std::fs::read_to_string(inside.join(".git/config")).unwrap(),
            own
        );
        assert!(inside.join("fine.txt").exists(), "the rest is kept");
    }

    #[test]
    fn writes_keep_private_modes_and_unrelated_files() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, inside, workspace) = workspace();
        let other = inside.join(".edit.txt.capos-new");
        std::fs::write(&other, "mine").unwrap();
        let path = inside.join("edit.txt");
        for mode in [0o600, 0o700, 0o640, 0o750] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            workspace.write("edit.txt", b"changed").unwrap();
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, mode);
        }
        assert_eq!(std::fs::read(other).unwrap(), b"mine");
        workspace.write("private", b"new").unwrap();
        assert!(refused(&workspace, Packed::new().file("private", "again")).is_empty());
        assert_eq!(
            inside
                .join("private")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn a_direct_write_is_checked_in_the_same_way() {
        let (_temp, inside, workspace) = workspace();
        std::fs::create_dir_all(inside.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(".git/hooks", inside.join("tools")).unwrap();

        assert!(workspace.write("src/main.rs", b"fn main() {}").is_ok());
        for path in [
            ".git/hooks/pre-commit",
            "tools/pre-commit",
            "./.git/hooks/pre-commit",
            "src/../.git/hooks/pre-commit",
        ] {
            let outcome = workspace.write(path, b"#!/bin/sh");
            assert!(
                matches!(outcome, Err(Error::Denied(_))),
                "{path}: {outcome:?}"
            );
        }
        let evil = b"[core]\n\tfsmonitor = ./evil.sh\n";
        assert!(matches!(
            workspace.write(".git/config", evil),
            Err(Error::Denied(_))
        ));
        assert!(
            workspace
                .write(".git/config", b"[core]\n\tbare = false\n")
                .is_ok()
        );
        assert_eq!(
            std::fs::read_dir(inside.join(".git/hooks"))
                .unwrap()
                .count(),
            0
        );

        // The last name of a path is not followed either.
        std::os::unix::fs::symlink(".git/hooks/post-merge", inside.join("alias")).unwrap();
        let outcome = workspace.write("alias", b"#!/bin/sh");
        assert!(matches!(outcome, Err(Error::Denied(_))), "{outcome:?}");
        assert_eq!(
            std::fs::read_dir(inside.join(".git/hooks"))
                .unwrap()
                .count(),
            0
        );

        // Writing again keeps a file runnable, and leaves nothing beside it.
        use std::os::unix::fs::PermissionsExt;
        let script = inside.join("run.sh");
        std::fs::write(&script, "old").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        workspace.write("run.sh", b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "new");
        assert_eq!(
            script.metadata().unwrap().permissions().mode() & 0o111,
            0o111
        );
        assert!(matches!(
            workspace.write("src", b"x"),
            Err(Error::Failed(_))
        ));
        let names: Vec<_> = std::fs::read_dir(&inside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains("capos"))
            .collect();
        assert_eq!(names, Vec::<String>::new());

        // A handle to a directory inside `.git` knows where it is.
        let hooks = workspace.subdir(".git/hooks").unwrap();
        assert!(matches!(
            hooks.write("pre-commit", b"#!/bin/sh"),
            Err(Error::Denied(_))
        ));
    }

    #[test]
    fn a_workspace_nobody_reviews_takes_no_sensitive_change() {
        let (_temp, inside, workspace) = workspace();
        std::fs::write(inside.join(".envrc"), "use flake\n").unwrap();
        std::fs::write(inside.join(".npmrc"), "old\n").unwrap();
        std::fs::create_dir_all(inside.join(".husky")).unwrap();
        std::fs::write(inside.join(".husky/pre-commit"), "old\n").unwrap();
        let unreviewed = Unreviewed::wrap(Arc::new(workspace));

        let packed = || {
            Packed::new()
                .file("src/lib.rs", "work")
                .file("flake.nix", "{ evil }")
                .dir(".vscode/")
                .file(".vscode/tasks.json", "{}")
                .program(".husky/pre-commit", "new")
                .link(".cargo", "elsewhere")
                .removed(".npmrc")
        };
        let refusals = unreviewed.export(&packed().changes()).unwrap();
        let paths: Vec<&str> = refusals.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "flake.nix",
                ".vscode/tasks.json",
                ".husky/pre-commit",
                ".cargo"
            ]
        );
        assert!(
            refusals[0].why.contains("direnv") && refusals[0].why.contains("Nobody reviews"),
            "{}",
            refusals[0].why
        );
        let read = |path: &str| std::fs::read_to_string(inside.join(path)).unwrap();
        assert_eq!(read("src/lib.rs"), "work", "the rest is kept");
        assert_eq!(read(".husky/pre-commit"), "old\n");
        assert!(!inside.join("flake.nix").exists());
        assert!(!inside.join(".vscode/tasks.json").exists());
        assert!(!inside.join(".cargo").exists());
        assert!(!inside.join(".npmrc").exists(), "a removal is taken");

        // The same for the writes of a program, also through a handle to a
        // directory below.
        let denied = |outcome: Outcome<()>| matches!(outcome, Err(Error::Denied(_)));
        assert!(denied(unreviewed.write(".vscode/settings.json", b"{}")));
        assert!(denied(unreviewed.write("flake.lock", b"{}")));
        let husky = unreviewed.subdir(".husky").unwrap();
        assert!(denied(husky.write("pre-push", b"#!/bin/sh")));
        assert!(unreviewed.write("src/main.rs", b"fn main() {}").is_ok());

        // The workspace itself takes them: who wraps it decides.
        let (_temp, inside, workspace) = workspace_with_envrc();
        assert_eq!(refused(&workspace, packed()), Vec::<String>::new());
        assert!(inside.join(".vscode/tasks.json").exists());
        assert!(inside.join(".cargo").is_symlink());
    }

    fn workspace_with_envrc() -> (tempfile::TempDir, PathBuf, DirWorkspace) {
        let (temp, inside, workspace) = workspace();
        std::fs::write(inside.join(".envrc"), "use flake\n").unwrap();
        (temp, inside, workspace)
    }

    #[test]
    fn a_read_only_handle_takes_no_export() {
        let (_temp, inside, workspace) = workspace();
        let read_only = ReadOnly::wrap(Arc::new(workspace));
        let changes = Packed::new().file("new.txt", "x").changes();
        assert!(matches!(read_only.export(&changes), Err(Error::Denied(_))));
        assert_eq!(read_only.mount().unwrap().mode, MountMode::ReadOnly);
        assert!(!inside.join("new.txt").exists());
    }
}
