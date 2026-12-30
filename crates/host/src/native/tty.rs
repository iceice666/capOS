//! Only capOS accesses the caller's terminal. The CLI gets the slave of
//! a fresh controlling PTY and handles line editing and Ctrl-C there.
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const CHUNK: usize = 8192;
const ESCAPE: u8 = 0x1d; // Ctrl-]

pub(super) struct Terminal {
    host: File,
    master: File,
    slave_path: PathBuf,
    saved: libc::termios,
    size: libc::winsize,
    input: Vec<u8>,
    output: Vec<u8>,
    eof: bool,
}

fn tty_path(fd: RawFd) -> io::Result<PathBuf> {
    let mut name = vec![0; libc::PATH_MAX as usize];
    // SAFETY: ttyname_r writes at most the supplied length, including NUL.
    let error = unsafe { libc::ttyname_r(fd, name.as_mut_ptr().cast(), name.len()) };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error));
    }
    name.truncate(name.iter().position(|c| *c == 0).unwrap_or(name.len()));
    Ok(OsString::from_vec(name).into())
}

fn window(fd: RawFd) -> io::Result<libc::winsize> {
    // SAFETY: TIOCGWINSZ fills a writable winsize on success.
    unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) == -1 {
            return Err(io::Error::last_os_error());
        }
        if size.ws_row == 0 || size.ws_col == 0 {
            (size.ws_row, size.ws_col) = (24, 80);
        }
        Ok(size)
    }
}

impl Terminal {
    pub(super) fn prepare(command: &mut Command) -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() || tty_path(0)? != tty_path(1)?
        {
            return Err(io::Error::other(
                "--tty requires stdin and stdout on the same terminal",
            ));
        }
        // A fresh open file description keeps O_NONBLOCK private, including
        // when the invoking shell shares stdin, stdout and stderr.
        let host = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
            .open(tty_path(0)?)?;
        let fd = host.as_raw_fd();
        let mut size = window(fd)?;
        // SAFETY: all out-pointers are valid. openpty allocates two fresh
        // descriptors on success and copies the original line discipline.
        let (master, slave, saved) = unsafe {
            let mut saved = std::mem::zeroed();
            let (mut master, mut slave) = (-1, -1);
            if libc::tcgetattr(fd, &mut saved) != 0
                || libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    &mut saved,
                    &mut size,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave), saved)
        };
        let slave_path = tty_path(slave.as_raw_fd())?;
        // SAFETY: both descriptors are owned here. The child runs only
        // async-signal-safe operations after fork, after stdio was installed.
        unsafe {
            for file in [&master, &slave] {
                if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            if libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) == -1 {
                return Err(io::Error::last_os_error());
            }
            command
                .stdin(slave.try_clone()?)
                .stdout(slave.try_clone()?)
                .stderr(slave);
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self {
            host,
            master,
            slave_path,
            saved,
            size,
            input: Vec::new(),
            output: Vec::new(),
            eof: false,
        })
    }

    pub(super) fn slave_path(&self) -> &Path {
        &self.slave_path
    }

    /// Report only fresh input or output bytes. Poll wakeups and window
    /// changes alone do not reset the session's idle timer.
    pub(super) fn pump(&mut self) -> io::Result<bool> {
        let mut size = window(self.host.as_raw_fd())?;
        if (size.ws_row, size.ws_col) != (self.size.ws_row, self.size.ws_col) {
            // SAFETY: this ioctl reads one winsize and signals the PTY's foreground group.
            if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &mut size) } == -1 {
                return Err(io::Error::last_os_error());
            }
            self.size = size;
        }
        self.forward(false)
    }

    /// The child has exited. Drain any final PTY output without waiting on
    /// a stuck display or a descendant that still holds an open slave.
    pub(super) fn finish(&mut self) -> io::Result<()> {
        self.input.clear();
        let until = Instant::now() + Duration::from_millis(500);
        while !self.eof || !self.output.is_empty() {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "native terminal output stalled",
                ));
            }
            self.forward(true)?;
        }
        Ok(())
    }

    pub(super) fn reset_display(&self) {
        // One best-effort, nonblocking write on abnormal exit.
        let _ = (&self.host).write(b"\x1b[?2026l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1006l\x1b[?1049l\x1b[?25h\x1b[0m\r\n");
    }

    fn forward(&mut self, finishing: bool) -> io::Result<bool> {
        let mut fds = [
            watch(&self.host, !finishing && !self.eof, !self.output.is_empty()),
            watch(
                &self.master,
                !self.eof && self.output.is_empty(),
                !self.input.is_empty(),
            ),
        ];
        // SAFETY: poll writes revents for exactly these two descriptors.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, 20) } < 0 {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(error)
            };
        }
        let mut activity = false;
        let [host, master] = fds.map(|fd| fd.revents);
        if host & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
            || master & libc::POLLNVAL != 0
        {
            return Err(io::Error::other("native terminal disconnected"));
        }
        if host & libc::POLLOUT != 0 {
            flush(&self.host, &mut self.output)?;
        }
        if master & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 && self.output.is_empty() {
            let mut chunk = [0; CHUNK];
            match available((&self.master).read(&mut chunk)) {
                Ok(Some(0)) => self.eof = true,
                Ok(Some(n)) => {
                    self.output.extend_from_slice(&chunk[..n]);
                    activity = true;
                }
                Ok(None) => {}
                Err(e) if e.raw_os_error() == Some(libc::EIO) => self.eof = true,
                Err(e) => return Err(e),
            }
        }
        if host & libc::POLLIN != 0 {
            let mut chunk = [0; CHUNK];
            if let Some(n) = available((&self.host).read(&mut chunk))? {
                check_input(&chunk[..n])?;
                // Keep reading for Ctrl-] even if the child stops accepting input.
                if self.input.len() + n > 64 * 1024 {
                    return Err(io::Error::other("native terminal input stalled"));
                }
                self.input.extend_from_slice(&chunk[..n]);
                activity = true;
            }
        }
        if self.eof || master & (libc::POLLERR | libc::POLLHUP) != 0 {
            // The slave closed. Drain any remaining display output before
            // interpreting EOF, even when keystrokes were still queued.
            self.input.clear();
        } else if master & libc::POLLOUT != 0 {
            flush(&self.master, &mut self.input)?;
        }
        Ok(activity)
    }
}

fn check_input(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Err(io::Error::other("native terminal disconnected"));
    }
    if bytes.contains(&ESCAPE) {
        return Err(io::Error::other(super::Aborted));
    }
    Ok(())
}

fn watch(file: &File, read: bool, write: bool) -> libc::pollfd {
    let events = if read { libc::POLLIN } else { 0 } | if write { libc::POLLOUT } else { 0 };
    libc::pollfd {
        fd: if events == 0 { -1 } else { file.as_raw_fd() },
        events,
        revents: 0,
    }
}

fn available(result: io::Result<usize>) -> io::Result<Option<usize>> {
    if let Err(e) = &result
        && matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
    {
        return Ok(None);
    }
    result.map(Some)
}

fn flush(mut file: &File, pending: &mut Vec<u8>) -> io::Result<()> {
    if let Some(n) = available(file.write(pending))? {
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        pending.drain(..n);
    }
    Ok(())
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: restore the same device before flushing. Darwin marks
        // pending input for reprocessing when canonical mode is restored.
        unsafe {
            let fd = self.host.as_raw_fd();
            while libc::tcsetattr(fd, libc::TCSANOW, &self.saved) != 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
            libc::tcflush(fd, libc::TCIFLUSH);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::was_aborted;

    #[test]
    fn only_the_escape_key_marks_an_explicit_abort() {
        check_input(b"abc\x03").unwrap();
        let abort = anyhow::Error::from(check_input(b"abc\x1d").unwrap_err());
        assert_eq!(abort.to_string(), "native terminal interrupted");
        assert!(was_aborted(&abort.context("relay failed")));
        let eof = anyhow::Error::from(check_input(b"").unwrap_err());
        assert!(!was_aborted(&eof));
        assert!(!was_aborted(&anyhow::anyhow!(
            "native terminal interrupted"
        )));
    }
}
