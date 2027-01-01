//! Turn a native CLI's untrusted scratch tree into the same bounded archive
//! as a deferred VM export. The live project is never a source of output.
#[cfg(any(target_os = "macos", test))]
use std::collections::BTreeSet;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use cap_std::fs::Dir;
use tar::{Builder, EntryType, Header};

use super::stage::{Node, WorkspaceCopy, open_entry};
use super::{Changes, Snapshot, Workspace};

impl Snapshot {
    /// The first edit to each path must start with the bytes and Git mode of
    /// a visible file, or a genuine addition in the filtered host tree.
    #[cfg(any(target_os = "macos", test))]
    pub fn check_commit_input(
        &self,
        path: &str,
        before: Option<(&[u8], bool)>,
    ) -> anyhow::Result<()> {
        use anyhow::ensure;
        use sha2::{Digest, Sha256};

        ensure!(
            !path.chars().any(crate::handlers::changes::hides)
                && path.split('/').count() <= 128
                && path.split('/').all(|name| !matches!(name, "" | "." | "..")),
            "unsafe commit path: {path:?}"
        );
        let path = Path::new(path);
        WorkspaceCopy::check_codex_root(path)?;
        match (self.baseline.get(path), before) {
            (Some(Node::File(mode, hash)), Some((bytes, executable))) => {
                ensure!(
                    (*mode & 0o100 != 0) == executable && Sha256::digest(bytes)[..] == hash[..],
                    "commit input differs from the project copy: {path:?}"
                );
            }
            (None, None) => {
                let root = Dir::from_std_file(self.host.mount()?.dir.into());
                super::stage::check_addition(root, &self.baseline, path)?;
            }
            _ => anyhow::bail!("commit input is not a visible regular file or addition: {path:?}"),
        }
        Ok(())
    }

    /// Check each new blob against all writes in the reviewed series, even
    /// if it was reverted in a later commit or in the working tree.
    #[cfg(any(target_os = "macos", test))]
    pub fn check_commit_file(
        &self,
        path: &str,
        data: &[u8],
        written: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        self.host
            .check_commit_file(path, data, written)
            .map_err(|why| anyhow::anyhow!("cannot export commit file {path:?}: {why}"))
    }

    pub fn codex_changes(&self) -> anyhow::Result<Changes> {
        self.filtered_changes(self)
    }

    /// Compare a separate private branch with this filtered host snapshot.
    pub fn filtered_changes(&self, branch: &dyn Workspace) -> anyhow::Result<Changes> {
        use anyhow::ensure;

        let grant = branch.mount()?.dir;
        let output = WorkspaceCopy::codex().inspect(&grant, None)?;
        let root = Dir::from_std_file(grant.into());
        let project = Dir::from_std_file(self.host.mount()?.dir.into());
        let mut archive = Builder::new(tempfile::tempfile()?);
        for (path, node) in &output {
            let before = self.baseline.get(path);
            // A modified .gitignore must not turn a visible input into a
            // deletion. Ignored build products are left in scratch.
            if matches!(node, Node::Excluded) {
                ensure!(
                    matches!(before, None | Some(Node::Excluded)),
                    "an ignore rule would hide a reviewed input: {path:?}"
                );
                continue;
            }
            // Check new names on the actual destination filesystem too. A
            // different spelling can alias a hidden entry on macOS.
            if before.is_none() {
                ensure!(
                    matches!(project.symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound),
                    "new path conflicts with an existing workspace entry: {path:?}"
                );
            }
            match (before, node) {
                (Some(Node::Directory(..)) | None, Node::Directory(..)) => (),
                (Some(Node::File(..)), Node::File(..)) if before == Some(node) => (),
                (Some(Node::File(..)) | None, Node::File(mode, _)) => {
                    let file = open_file(&root, path)?;
                    let size = file.metadata()?.len();
                    let mut header = Header::new_ustar();
                    header.set_entry_type(EntryType::Regular);
                    header.set_mode(mode & 0o777);
                    header.set_size(size);
                    // Bound actual output even if the file grows during replay.
                    ensure!(
                        archive.get_mut().stream_position()?.saturating_add(size)
                            <= 256 * 1024 * 1024,
                        "native review exceeds the export limit"
                    );
                    append(&mut archive, header, path, file.take(size))?;
                }
                (Some(Node::Link(..)), Node::Link(..)) if before == Some(node) => (),
                _ => anyhow::bail!("cannot export a link, type change or excluded path: {path:?}"),
            }
        }

        // Only remove individual visible leaves. A recursive whiteout could
        // silently delete the host's ignored descendants of a removed folder.
        for (path, node) in &self.baseline {
            if output.contains_key(path) || matches!(node, Node::Directory(..) | Node::Excluded) {
                continue;
            }
            let mut header = Header::new_ustar();
            header.set_entry_type(EntryType::Char);
            header.set_device_major(0)?;
            header.set_device_minor(0)?;
            header.set_mode(0);
            header.set_size(0);
            append(&mut archive, header, path, io::empty())?;
        }
        let mut file = archive.into_inner()?;
        file.rewind()?;
        Ok(Changes::read_complete(file)?)
    }
}

// The runner pins the root before launch. Reopen every component relative to
// a pinned directory, even if an entry was swapped after the output scan.
fn open_file(root: &Dir, path: &Path) -> io::Result<File> {
    let mut parent = root.try_clone()?;
    let mut components = path.iter().peekable();
    while let Some(name) = components.next() {
        let entry = open_entry(&parent, &CString::new(name.as_bytes())?)?;
        let meta = entry.metadata()?;
        if components.peek().is_none() && meta.is_file() && meta.nlink() == 1 {
            return Ok(entry);
        }
        if !meta.is_dir() {
            break;
        }
        parent = Dir::from_std_file(entry);
    }
    Err(io::Error::other("expected a regular, unlinked output file"))
}

fn append(
    archive: &mut Builder<File>,
    mut header: Header,
    path: &Path,
    data: impl Read,
) -> io::Result<()> {
    // tar's default long-name extension is deliberately refused by Changes.
    if header.set_path(path).is_err() {
        archive.append_pax_extensions([("path", path.as_os_str().as_bytes())])?;
        header.set_path("entry")?;
    }
    header.set_cksum();
    archive.append(&header, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::fs::DirWorkspace;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn stage(project: &Path, work: &Path) -> Snapshot {
        Snapshot::capture_codex(DirWorkspace::open(project).unwrap(), project, Some(work)).unwrap()
    }

    #[test]
    fn commit_inputs_must_match_the_filtered_baseline_and_its_ignore_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let work = tmp.path().join("work");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join(".gitignore"), "*.key\n/cache/\n").unwrap();
        fs::write(project.join("src/.gitignore"), "!allow.key\n/ignored\n").unwrap();
        fs::write(project.join("notes"), "visible").unwrap();
        fs::write(project.join("hidden.key"), "secret").unwrap();
        symlink("src", project.join("alias")).unwrap();
        let snapshot = stage(&project, &work);
        fs::write(work.join(".gitignore"), "").unwrap();
        let check = |path: &str, before| snapshot.check_commit_input(path, before);
        check("notes", Some((b"visible".as_slice(), false))).unwrap();
        assert!(check("notes", Some((b"forged", false))).is_err());
        assert!(check("notes", Some((b"visible", true))).is_err());
        assert!(check("notes", None).is_err());
        assert!(check("hidden.key", Some((b"secret", false))).is_err());
        for path in ["src/allow.key", "src/new/file", "src/deep/ignored"] {
            check(path, None).unwrap();
        }
        for path in [
            "",
            "/abs",
            ".",
            "a//b",
            "a/./b",
            "a/../b",
            "a/",
            "a\nname",
            ".Git/config",
            "nested/.env.local",
            ".ssh/key",
            "cache/new",
            "src/ignored",
            "src/new/secret.key",
            "hidden.key",
            "alias/new",
            "notes/new",
        ] {
            assert!(check(path, None).is_err(), "{path:?}");
        }
        if project.join("NOTES").exists() {
            assert!(check("NOTES", None).is_err());
            assert!(check("SRC/new", None).is_err());
        }
    }

    #[test]
    fn commit_files_also_check_hooks_and_settings_in_intermediate_bare_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir(&project).unwrap();
        let snapshot = stage(&project, &tmp.path().join("work"));
        let written = ["repo/HEAD", "repo/objects", "repo/refs"]
            .map(String::from)
            .into();
        let check = |path, data| snapshot.check_commit_file(path, data, &written);
        check("src/ordinary", b"hello").unwrap();
        assert!(check("repo/hooks/post-checkout", b"#!/bin/sh").is_err());
        assert!(check("repo/config", b"[core]\nfsmonitor=/bin/false\n").is_err());
    }

    #[test]
    fn filtered_review_never_removes_hidden_children() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let work = tmp.path().join("work");
        fs::create_dir_all(project.join("src")).unwrap();
        fs::write(project.join(".gitignore"), "*.key\n/target/\n").unwrap();
        fs::write(project.join("src/hidden.key"), "private").unwrap();
        fs::write(project.join("src/remove"), "old").unwrap();
        fs::write(project.join("keep"), "unchanged").unwrap();
        fs::write(project.join("edit"), "old").unwrap();
        let review = stage(&project, &work);
        assert!(!work.join("src/hidden.key").exists());
        assert!(review.codex_changes().unwrap().is_empty());

        fs::remove_dir_all(work.join("src")).unwrap();
        fs::write(work.join("edit"), "changed").unwrap();
        fs::create_dir(work.join("new")).unwrap();
        fs::write(work.join("new/data"), "new").unwrap();
        fs::create_dir(work.join("target")).unwrap();
        fs::write(work.join("target/build"), "junk").unwrap();
        let changes = review.codex_changes().unwrap();
        assert_eq!(
            changes.list().iter().map(|c| c.path()).collect::<Vec<_>>(),
            ["edit", "new/data", "src/remove"]
        );
        assert_eq!(fs::read(project.join("edit")).unwrap(), b"old");
        assert!(review.export(&changes).unwrap().is_empty());
        assert_eq!(fs::read(project.join("edit")).unwrap(), b"changed");
        assert_eq!(fs::read(project.join("new/data")).unwrap(), b"new");
        assert!(!project.join("src/remove").exists());
        assert!(!project.join("target").exists());
        assert_eq!(
            fs::read(project.join("src/hidden.key")).unwrap(),
            b"private"
        );
    }

    #[test]
    fn output_cannot_change_the_meaning_of_filtered_paths_or_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let work = tmp.path().join("work");
        fs::create_dir(&project).unwrap();
        fs::write(project.join(".gitignore"), "secret\n").unwrap();
        fs::write(project.join("secret"), "private").unwrap();
        fs::write(project.join("shown"), "data").unwrap();
        let review = stage(&project, &work);
        fs::write(work.join(".gitignore"), "shown\n").unwrap();
        assert!(review.codex_changes().is_err());
        fs::write(work.join(".gitignore"), "").unwrap();
        fs::write(work.join("secret"), "collision").unwrap();
        assert!(review.codex_changes().is_err());
        fs::remove_file(work.join("secret")).unwrap();
        symlink(project.join("secret"), work.join("leak")).unwrap();
        assert!(review.codex_changes().is_err());
        fs::remove_file(work.join("leak")).unwrap();
        fs::hard_link(project.join("secret"), work.join("alias")).unwrap();
        assert!(review.codex_changes().is_err());
        assert_eq!(fs::read(project.join("secret")).unwrap(), b"private");
    }

    #[test]
    fn excluded_credentials_are_never_staged_even_with_gitignore_negations() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        let work = tmp.path().join("work");
        let nested = project.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(project.join(".gitignore"), "!**/.aws\n!.env.local\n").unwrap();
        for name in [
            ".AwS", ".ssh", ".kube", ".DoCkEr", ".gnupg", ".git", ".CODEx", ".claude",
        ] {
            fs::create_dir(nested.join(name)).unwrap();
            fs::write(nested.join(name).join("credentials"), "sensitive").unwrap();
        }
        for name in [".ENV", ".env.local", ".EnV.production", ".netrc", ".npmrc"] {
            fs::write(nested.join(name), "sensitive").unwrap();
        }
        fs::write(nested.join(".environment"), "visible").unwrap();
        let snapshot = stage(&project, &work);
        assert_eq!(fs::read_dir(work.join("nested")).unwrap().count(), 1);
        assert_eq!(
            fs::read(work.join("nested/.environment")).unwrap(),
            b"visible"
        );
        assert!(snapshot.codex_changes().unwrap().is_empty());
    }
}
