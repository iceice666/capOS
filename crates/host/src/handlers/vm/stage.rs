//! Darwin cannot hand libkrun a directory through /proc/self/fd. Copy from
//! the grant into a fresh sibling of control, never following source links.

use std::ffi::CString;
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use cap_std::fs::Dir;

pub(super) fn copy(grant: &OwnedFd, target: &Path) -> io::Result<()> {
    let source = Dir::from_std_file(grant.try_clone()?.into());
    let mut budget = Budget {
        entries: 100_000,
        bytes: 2 * 1024 * 1024 * 1024,
    };
    budget.directory(&source, target, 128)
}

struct Budget {
    entries: usize,
    bytes: u64,
}

impl Budget {
    fn directory(&mut self, source: &Dir, target: &Path, depth: usize) -> io::Result<()> {
        if depth == 0 {
            return Err(io::Error::other("workspace nesting limit exceeded"));
        }
        fs::create_dir(target)?;
        for entry in source.entries()? {
            let entry = entry?;
            self.entries = self
                .entries
                .checked_sub(1)
                .ok_or_else(|| io::Error::other("workspace entry limit exceeded"))?;
            let name = entry.file_name();
            let dest = target.join(&name);
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                std::os::unix::fs::symlink(source.read_link_contents(&name)?, dest)?;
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
                let mut output = File::create_new(dest)?;
                let size = io::copy(&mut file.take(self.bytes + 1), &mut output)?;
                self.bytes = self
                    .bytes
                    .checked_sub(size)
                    .ok_or_else(|| io::Error::other("workspace byte limit exceeded"))?;
                output
                    .set_permissions(Permissions::from_mode(meta.permissions().mode() & 0o777))?;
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
            entries: 2,
            bytes: 2,
        };
        assert!(
            budget
                .directory(&dir, &temp.path().join("large"), 2)
                .is_err()
        );
        let _socket = UnixListener::bind(input.join("socket")).unwrap();
        assert!(copy(&dir.into_std_file().into(), &temp.path().join("special")).is_err());
    }
}
