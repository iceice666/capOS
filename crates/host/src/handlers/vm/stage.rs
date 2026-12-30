//! Darwin cannot hand libkrun a directory through /proc/self/fd. Copy from
//! the grant into a fresh sibling of control, never following source links.

use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

#[derive(PartialEq)]
pub(super) enum Node {
    Directory(u64, u64, u32),
    Link(PathBuf),
    File(u32, [u8; 32]),
    // A filtered snapshot reserves this name, without reading its contents.
    Excluded,
}

pub(super) type Tree = BTreeMap<PathBuf, Node>;

/// VM mounts and VM review use the unfiltered defaults. Native review
/// always reapplies the same fixed policy when revalidating its baseline.
pub struct WorkspaceCopy {
    pub max_entries: usize,
    pub max_bytes: u64,
    pub exclude: BTreeSet<OsString>,
    pub exclude_gitignore: bool,
    pub exclude_credentials: bool,
}

impl Default for WorkspaceCopy {
    fn default() -> Self {
        Self {
            max_entries: 100_000,
            max_bytes: 2 * 1024 * 1024 * 1024,
            exclude: BTreeSet::new(),
            exclude_gitignore: false,
            exclude_credentials: false,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn copy(grant: &OwnedFd, target: &Path) -> io::Result<()> {
    WorkspaceCopy::default().stage(grant, target)
}

impl WorkspaceCopy {
    /// Refuse to use a credentials directory itself as the project, including
    /// when reached through a symlink. Call only with a canonical path.
    #[cfg(any(target_os = "macos", test))]
    pub fn check_codex_root(project: &Path) -> io::Result<()> {
        if project
            .iter()
            .any(|part| private_name(part) || part.eq_ignore_ascii_case(".git"))
        {
            return Err(io::Error::other(
                "Codex project is inside an excluded directory",
            ));
        }
        Ok(())
    }

    pub fn codex() -> Self {
        Self {
            exclude_gitignore: true,
            exclude_credentials: true,
            ..Self::default()
        }
    }

    // Revalidate with the same rules, without creating another copy.
    pub(super) fn inspect(&self, grant: &OwnedFd, target: Option<&Path>) -> io::Result<Tree> {
        let mut tree = Tree::new();
        self.walk(grant, target, Some(&mut tree))?;
        Ok(tree)
    }

    /// Copy an open workspace into a fresh directory without following links.
    #[cfg(any(target_os = "macos", test))]
    pub fn stage(&self, grant: &OwnedFd, target: &Path) -> io::Result<()> {
        self.walk(grant, Some(target), None)
    }

    fn walk(
        &self,
        grant: &OwnedFd,
        target: Option<&Path>,
        tree: Option<&mut Tree>,
    ) -> io::Result<()> {
        let source = Dir::from_std_file(grant.try_clone()?.into());
        let mut budget = Budget {
            entries: self.max_entries,
            bytes: self.max_bytes,
            policy: self,
            rules: Vec::new(),
            target,
            tree,
        };
        budget.directory(&source, Path::new(""), 128)
    }
}

struct Budget<'a> {
    policy: &'a WorkspaceCopy,
    rules: Vec<Gitignore>,
    target: Option<&'a Path>,
    tree: Option<&'a mut Tree>,
    entries: usize,
    bytes: u64,
}

// Both project files and rules must come from the open directory grant.
// Callers supply one directory entry, never a user-provided path.
pub(super) fn open_entry(source: &Dir, name: &CStr) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: source and the terminated name live through openat.
    let fd = unsafe { libc::openat(source.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new descriptor that we own.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn read_rules(source: &Dir, relative: &Path) -> io::Result<Option<Gitignore>> {
    let file = match open_entry(source, c".gitignore") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    // Bound rule input even when .gitignore itself is excluded from the copy.
    const MAX_RULE_BYTES: u64 = 1024 * 1024;
    let mut text = String::new();
    file.take(MAX_RULE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_RULE_BYTES {
        return Err(io::Error::other("rule file exceeds 1 MiB"));
    }
    let mut builder = GitignoreBuilder::new(relative);
    for (line_no, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        builder.add_line(None, line).map_err(|_| {
            io::Error::other(format!("invalid ignore rule on line {}", line_no + 1))
        })?;
    }
    let rules = builder
        .build()
        .map_err(|_| io::Error::other("cannot compile ignore rules"))?;
    Ok((!rules.is_empty()).then_some(rules))
}

fn private_name(name: &OsStr) -> bool {
    const PRIVATE: &[&str] = &[
        ".aws", ".ssh", ".env", ".netrc", ".npmrc", ".kube", ".docker", ".gnupg", ".claude",
        ".codex",
    ];
    PRIVATE.iter().any(|entry| name.eq_ignore_ascii_case(entry))
        || name
            .as_bytes()
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b".env."))
}

fn ignored(rules: &[Gitignore], path: &Path, is_dir: bool) -> bool {
    // The nearest matching rule wins, including a negation. We never
    // enter ignored directories, so a child cannot resurrect its parent.
    rules
        .iter()
        .rev()
        .map(|rules| rules.matched(path, is_dir))
        .find(|matched| !matched.is_none())
        .is_some_and(|matched| matched.is_ignore())
}

/// Check a path that may only exist in an intermediate commit. Use ignore
/// rules from the host grant, including when the guest edited .gitignore.
#[cfg(any(target_os = "macos", test))]
pub(super) fn check_addition(root: Dir, baseline: &Tree, path: &Path) -> anyhow::Result<()> {
    let mut parent = Some(root);
    let mut relative = PathBuf::new();
    let mut rules = Vec::new();
    for name in path {
        if let Some(dir) = &parent
            && let Some(matcher) = read_rules(dir, &relative)?
        {
            rules.push(matcher);
        }
        relative.push(name);
        anyhow::ensure!(
            !ignored(&rules, &relative, relative != path),
            "commit path is ignored by the host: {relative:?}"
        );
        if let Some(dir) = parent.take() {
            match baseline.get(&relative) {
                Some(Node::Directory(dev, ino, _)) if relative != path => {
                    let entry = open_entry(&dir, &CString::new(name.as_bytes())?)?;
                    let meta = entry.metadata()?;
                    anyhow::ensure!(
                        meta.is_dir() && (meta.dev(), meta.ino()) == (*dev, *ino),
                        "commit directory changed: {relative:?}"
                    );
                    parent = Some(Dir::from_std_file(entry));
                }
                // A differently cased name may be absent from the snapshot
                // map but still resolve to an existing file or directory.
                None if matches!(dir.symlink_metadata(name), Err(e) if e.kind() == io::ErrorKind::NotFound) =>
                    {}
                _ => anyhow::bail!("commit path conflicts with a workspace entry: {relative:?}"),
            }
        }
    }
    Ok(())
}

impl Budget<'_> {
    fn directory(&mut self, source: &Dir, relative: &Path, depth: usize) -> io::Result<()> {
        if depth == 0 {
            return Err(io::Error::other("workspace nesting limit exceeded"));
        }
        if let Some(tree) = &mut self.tree {
            let meta = source.try_clone()?.into_std_file().metadata()?;
            tree.insert(
                relative.to_owned(),
                Node::Directory(meta.dev(), meta.ino(), meta.mode()),
            );
        }
        if let Some(root) = self.target {
            fs::create_dir(root.join(relative))?;
        }
        let inherited = self.rules.len();
        if self.policy.exclude_gitignore
            && let Some(rules) = read_rules(source, relative).map_err(|e| {
                io::Error::other(format!(
                    "cannot apply {:?}: {e}",
                    relative.join(".gitignore")
                ))
            })?
        {
            self.rules.push(rules);
        }
        for entry in source.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let dest = relative.join(&name);
            let kind = entry.file_type()?;
            let excluded = self.policy.exclude.contains(&name)
                || (self.policy.exclude_gitignore && name.eq_ignore_ascii_case(".git"))
                || (self.policy.exclude_credentials && private_name(&name))
                || ignored(&self.rules, &dest, kind.is_dir());
            if excluded && self.tree.is_none() {
                continue;
            }
            self.entries = self.entries.checked_sub(1).ok_or_else(|| {
                io::Error::other(format!(
                    "workspace entry limit exceeded ({} entries)",
                    self.policy.max_entries
                ))
            })?;
            if excluded {
                if let Some(tree) = &mut self.tree {
                    tree.insert(dest, Node::Excluded);
                }
                continue;
            }
            if kind.is_symlink() {
                let link = source.read_link_contents(&name)?;
                if let Some(root) = self.target {
                    std::os::unix::fs::symlink(&link, root.join(&dest))?;
                }
                if let Some(tree) = &mut self.tree {
                    tree.insert(dest, Node::Link(link));
                }
                continue;
            }
            if !kind.is_dir() && !kind.is_file() {
                return Err(io::Error::other("unsupported workspace file type"));
            }

            // A directory entry is one component. Refuse links even if the
            // entry changed after enumeration, and avoid blocking on FIFOs.
            let file = open_entry(source, &CString::new(name.as_bytes())?)?;
            let meta = file.metadata()?;
            if self.policy.exclude_gitignore && meta.is_dir() != kind.is_dir() {
                return Err(io::Error::other("project entry type changed while copying"));
            }
            if meta.is_dir() {
                self.directory(&Dir::from_std_file(file), &dest, depth - 1)?;
            } else if meta.is_file() {
                if self.policy.exclude_credentials && meta.nlink() != 1 {
                    return Err(io::Error::other(format!(
                        "refusing hard-linked project file: {dest:?}"
                    )));
                }
                // Reject oversized files before creating output, including sparse
                // files. Still charge actual reads if a file grows during copying.
                let limit = || {
                    io::Error::other(format!(
                        "workspace byte limit exceeded ({} bytes) while copying {dest:?}",
                        self.policy.max_bytes
                    ))
                };
                if meta.len() > self.bytes {
                    return Err(limit());
                }
                let mut output = self
                    .target
                    .map(|root| File::create_new(root.join(&dest)))
                    .transpose()?;
                let mut digest = self.tree.as_ref().map(|_| Sha256::new());
                let mut input = file;
                let mut buffer = vec![0; 32768];
                loop {
                    let n = input.read(&mut buffer)?;
                    if n == 0 {
                        break;
                    }
                    self.bytes = self.bytes.checked_sub(n as u64).ok_or_else(limit)?;
                    if let Some(output) = &mut output {
                        output.write_all(&buffer[..n])?;
                    }
                    if let Some(hash) = &mut digest {
                        hash.update(&buffer[..n]);
                    }
                }
                if let Some(output) = output {
                    output.set_permissions(Permissions::from_mode(meta.mode() & 0o777))?;
                }
                if let (Some(tree), Some(hash)) = (&mut self.tree, digest) {
                    tree.insert(dest, Node::File(meta.mode(), hash.finalize().into()));
                }
            } else {
                return Err(io::Error::other("unsupported workspace file type"));
            }
        }
        self.rules.truncate(inherited);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn gitignore_rules_are_relative_to_their_directory_and_bound_to_the_grant() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        fs::write(temp.path().join(".gitignore"), "visible\n").unwrap();
        fs::create_dir_all(input.join("src/deep")).unwrap();
        fs::create_dir_all(input.join("other/cache")).unwrap();
        fs::write(
            input.join(".gitignore"),
            "\u{feff}/top\r\n# comment\r\ncache/\n**/debug/*.log\n*.key\n\\#secret\n",
        )
        .unwrap();
        fs::write(input.join("src/.gitignore"), "/local\n!ok.key\n").unwrap();
        fs::create_dir(input.join("src/deep/debug")).unwrap();
        let keep = [
            "visible",
            "src/top",
            "src/deep/local",
            "src/ok.key",
            "src/cache",
        ];
        let skip = [
            "top",
            "#secret",
            "src/local",
            "other/ok.key",
            "src/deep/debug/a.log",
        ];
        for name in keep.iter().chain(&skip) {
            fs::write(input.join(name), "data").unwrap();
        }
        // A pruned subtree's rules must never be opened.
        fs::write(input.join("other/cache/.gitignore"), [0xff]).unwrap();
        let grant = File::open(&input).unwrap().into();
        fs::rename(&input, temp.path().join("moved")).unwrap();
        fs::create_dir(&input).unwrap();
        fs::write(input.join(".gitignore"), "*\n").unwrap();
        let staged = temp.path().join("staged");
        WorkspaceCopy {
            exclude_gitignore: true,
            exclude: [OsString::from(".gitignore")].into(),
            ..WorkspaceCopy::default()
        }
        .stage(&grant, &staged)
        .unwrap();
        for name in keep {
            assert!(staged.join(name).is_file(), "missing {name}");
        }
        for name in skip
            .into_iter()
            .chain(["other/cache", ".gitignore", "src/.gitignore"])
        {
            assert!(!staged.join(name).exists(), "unexpected {name}");
        }
    }

    #[test]
    fn unsafe_or_unreadable_rules_stop_the_copy() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        fs::create_dir(&input).unwrap();
        let grant = File::open(&input).unwrap().into();
        let rules = input.join(".gitignore");
        let outside = temp.path().join("outside");
        fs::write(&outside, "ignored\n").unwrap();
        std::os::unix::fs::symlink(&outside, &rules).unwrap();
        let policy = WorkspaceCopy {
            exclude_gitignore: true,
            ..WorkspaceCopy::default()
        };
        let rejects = |dest: &str| {
            let err = policy.stage(&grant, &temp.path().join(dest)).unwrap_err();
            assert!(err.to_string().contains(".gitignore"), "{err}");
        };
        rejects("linked");
        fs::remove_file(&rules).unwrap();
        fs::write(&rules, [0xff]).unwrap();
        rejects("invalid");
        File::create(&rules)
            .unwrap()
            .set_len(1024 * 1024 + 1)
            .unwrap();
        rejects("oversized");
    }

    #[test]
    fn staging_uses_the_grant_and_keeps_links_and_executable_bits() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let original = base.join("input");
        fs::create_dir_all(original.join("sub")).unwrap();
        let script = original.join("sub/run");
        fs::write(&script, "original").unwrap();
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/outside", original.join("link")).unwrap();
        let grant = File::open(&original).unwrap().into();
        fs::rename(&original, base.join("moved")).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("replacement"), "wrong").unwrap();
        let staged = base.join("ws0");
        copy(&grant, &staged).unwrap();
        assert!(!staged.join("replacement").exists());
        assert_eq!(
            fs::read_link(staged.join("link")).unwrap(),
            Path::new("/outside")
        );
        let run = staged.join("sub/run");
        assert_eq!(
            fs::metadata(&run).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::write(base.join("moved/sub/run"), "changed").unwrap();
        assert_eq!(fs::read_to_string(run).unwrap(), "original");
    }

    #[test]
    fn staging_refuses_special_files_and_oversized_inputs() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("input");
        fs::create_dir(&input).unwrap();
        let dir = Dir::from_std_file(File::open(&input).unwrap());
        fs::write(input.join("data"), "abc").unwrap();
        let policy = WorkspaceCopy {
            max_bytes: 2,
            ..WorkspaceCopy::default()
        };
        let grant = dir.into_std_file().into();
        let target = temp.path().join("large");
        assert!(policy.stage(&grant, &target).is_err());
        assert!(!target.join("data").exists());
        let _socket = UnixListener::bind(input.join("socket")).unwrap();
        assert!(copy(&grant, &temp.path().join("special")).is_err());
    }
}
