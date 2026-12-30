//! Raw mode belongs to the CLI for one foreground invocation. The guest's
//! PTY handles line editing and signals. Never parse guest output as input.
use std::io::{self, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub(super) struct Terminal {
    saved: libc::termios,
    handlers: Vec<(libc::c_int, libc::sigaction)>,
    size: Option<(u16, u16)>,
    pending: Vec<u8>,
}

impl Terminal {
    pub fn enter() -> io::Result<Self> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(io::Error::other(
                "--tty requires a terminal on stdin and stdout",
            ));
        }
        // SAFETY: tcgetattr initializes the termios on success. The CLI
        // keeps stdin open until the guard restores its original settings.
        let saved = unsafe {
            let mut saved = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return Err(io::Error::last_os_error());
            }
            saved
        };
        if ACTIVE.swap(true, Ordering::Acquire) {
            return Err(io::Error::other("terminal already in use"));
        }
        STOP.store(false, Ordering::Relaxed);
        let mut guard = Self {
            saved,
            handlers: Vec::new(),
            size: None,
            pending: Vec::new(),
        };
        // SAFETY: the static handler only sets an atomic flag. Each previous
        // disposition is saved before raw mode and restored on every return.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = stop as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT, libc::SIGQUIT] {
                let mut old = std::mem::zeroed();
                if libc::sigaction(signal, &action, &mut old) != 0 {
                    return Err(io::Error::last_os_error());
                }
                guard.handlers.push((signal, old));
            }
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(guard)
    }

    pub fn update(&mut self, socket: Option<&mut UnixStream>) -> io::Result<()> {
        if STOP.load(Ordering::Relaxed) {
            return Err(io::Error::other("terminal session interrupted"));
        }
        let Some(socket) = socket else { return Ok(()) };
        if self.pending.is_empty() {
            // SAFETY: TIOCGWINSZ writes a winsize to the supplied pointer.
            let mut window: libc::winsize = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(0, libc::TIOCGWINSZ, &mut window) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let size = match (window.ws_row, window.ws_col) {
                (0, _) | (_, 0) => (24, 80),
                size => size,
            };
            if self.size == Some(size) {
                return Ok(());
            }
            self.size = Some(size);
            self.pending = format!("{} {}\n", size.0, size.1).into_bytes();
        }
        match socket.write(&self.pending) {
            Ok(0) => Err(io::Error::other("terminal resize channel closed")),
            Ok(n) => {
                self.pending.drain(..n);
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: saved termios and handlers came from the matching libc calls.
        unsafe {
            // Do not wait for a disconnected or stalled reader to drain output.
            // Restoring canonical mode on Darwin sets PENDIN. Flush after
            // restoring so guest keystrokes cannot be reprocessed by the shell.
            libc::tcsetattr(0, libc::TCSANOW, &self.saved);
            libc::tcflush(0, libc::TCIFLUSH);
            for (signal, old) in self.handlers.drain(..).rev() {
                libc::sigaction(signal, &old, std::ptr::null_mut());
            }
        }
        ACTIVE.store(false, Ordering::Release);
    }
}
