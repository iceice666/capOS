//! Resolve the host Codex home separately from the disposable child home.
use std::env;
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

pub(super) fn path() -> Result<PathBuf> {
    Ok(match env::var_os("CODEX_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var_os("HOME").context("missing HOME")?).join(".codex"),
    })
}

// Open only a fixed filename relative to the verified directory. The caller
// checks file permissions and size according to the sensitivity of the input.
pub(super) fn open(path: &Path, project: Option<&Path>, name: &CStr) -> Result<File> {
    ensure!(path.is_absolute(), "CODEX_HOME must be absolute");
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)?;
    let root = path.canonicalize()?;
    let pinned = dir.metadata()?;
    let resolved = fs::metadata(&root)?;
    ensure!(
        (pinned.dev(), pinned.ino()) == (resolved.dev(), resolved.ino()),
        "Codex home directory changed"
    );
    if let Some(project) = project {
        let project = project.canonicalize()?;
        ensure!(
            !root.starts_with(&project) && !project.starts_with(&root),
            "Codex home directory and project must be separate"
        );
    }
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: the pinned directory and fixed filename live through openat.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a fresh descriptor owned by this file.
    Ok(unsafe { File::from_raw_fd(fd) })
}
