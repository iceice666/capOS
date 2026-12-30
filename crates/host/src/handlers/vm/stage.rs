//! Darwin cannot hand libkrun a directory through /proc/self/fd. Copy from
//! the grant into a fresh sibling of control, never following source links.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use cap_std::fs::Dir;

#[derive(PartialEq)]
pub(super) enum Node {
    Directory(u64, u64, u32),
    Link(PathBuf),
    File(u32, [u8; 32]),
}

pub(super) type Tree = BTreeMap<PathBuf, Node>;

#[cfg(any(target_os = "macos", test))]
pub(super) fn copy(grant: &OwnedFd, target: &Path) -> io::Result<()> {
    walk(grant, Some(target), None)
}

// Capture the exact bytes copied for review. On revalidation, read the
// grant again without creating another copy.
pub(super) fn inspect(grant: &OwnedFd, target: Option<&Path>) -> io::Result<Tree> {
    let mut tree = Tree::new();
    walk(grant, target, Some(&mut tree))?;
    Ok(tree)
}

fn walk(grant: &OwnedFd, target: Option<&Path>, tree: Option<&mut Tree>) -> io::Result<()> {
    let source = Dir::from_std_file(grant.try_clone()?.into());
    let mut budget = Budget {
        entries: 100_000,
        bytes: 2 * 1024 * 1024 * 1024,
        target,
        tree,
    };
    budget.directory(&source, Path::new(""), 128)
}

struct Budget<'a> {
    target: Option<&'a Path>,
    tree: Option<&'a mut Tree>,
    entries: usize,
    bytes: u64,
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
        for entry in source.entries()? {
            let entry = entry?;
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("workspace entry limit exceeded"))?;
            let name = entry.file_name();
            let dest = relative.join(&name);
            let kind = entry.file_type()?;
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
            let name = CString::new(name.as_bytes())?;
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            // SAFETY: source and the terminated name live through openat.
            let fd = unsafe { libc::openat(source.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: openat returned a new descriptor that we own.
            let file = unsafe { File::from_raw_fd(fd) };
            let meta = file.metadata()?;
            if meta.is_dir() {
                self.directory(&Dir::from_std_file(file), &dest, depth - 1)?;
            } else if meta.is_file() {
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
                    self.bytes = self
                        .bytes
                        .checked_sub(n as u64)
                        .ok_or_else(|| io::Error::other("workspace byte limit exceeded"))?;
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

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
        let mut budget = Budget {
            target: Some(&temp.path().join("large")),
            tree: None,
            entries: 2,
            bytes: 2,
        };
        assert!(budget.directory(&dir, Path::new(""), 2).is_err());
        let _socket = UnixListener::bind(input.join("socket")).unwrap();
        assert!(copy(&dir.into_std_file().into(), &temp.path().join("special")).is_err());
    }
}
