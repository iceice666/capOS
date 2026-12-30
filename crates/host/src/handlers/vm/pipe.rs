//! Single-use vsock endpoints for pipe and terminal commands. Pump
//! bounded chunks in the helper wait loop so a silent peer cannot prevent
//! deadline checks. Nothing on these sockets is interpreted as approval.
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use super::terminal::Terminal;
use crate::vm_helper::{BOOT_INPUT_PORT, PIPE_PORTS};

enum Port {
    Waiting(UnixListener),
    Open(UnixStream),
    Closed,
}

impl Port {
    fn connect(&mut self) -> io::Result<Option<&mut UnixStream>> {
        if let Self::Waiting(listener) = self {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(true)?;
                    *self = Self::Open(socket);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(match self {
            Self::Open(socket) => Some(socket),
            _ => None,
        })
    }

    fn output(&mut self, fd: i32, mut sink: impl Write) -> io::Result<bool> {
        let Some(socket) = self.connect()? else {
            return Ok(false);
        };
        if !ready(fd, libc::POLLOUT)? {
            return Ok(false);
        }
        // A ready pipe has room for an atomic write of PIPE_BUF bytes.
        let mut buf = [0; libc::PIPE_BUF];
        match socket.read(&mut buf) {
            Ok(0) => *self = Self::Closed,
            Ok(n) => {
                sink.write_all(&buf[..n])?;
                sink.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        }
        Ok(true)
    }
}

fn ready(fd: i32, events: i16) -> io::Result<bool> {
    let mut poll = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: poll receives one live pollfd and does not retain it.
    match unsafe { libc::poll(&mut poll, 1, 0) } {
        -1 => Err(io::Error::last_os_error()),
        0 => Ok(false),
        _ => Ok(true),
    }
}

/// Deliver private startup data without putting it in argv, a control file,
/// the helper environment, or a staged host directory. Accept exactly once.
pub(super) struct BootInput<'a> {
    port: Port,
    remaining: &'a [u8],
}

impl<'a> BootInput<'a> {
    pub fn bind(root: &Path, remaining: &'a [u8]) -> io::Result<Self> {
        let listener = UnixListener::bind(root.join(BOOT_INPUT_PORT.to_string()))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            port: Port::Waiting(listener),
            remaining,
        })
    }

    pub fn pump(&mut self) -> io::Result<()> {
        let Some(socket) = self.port.connect()? else {
            return Ok(());
        };
        match socket.write(self.remaining) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => self.remaining = &self.remaining[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }
        if self.remaining.is_empty() {
            self.port = Port::Closed;
        }
        Ok(())
    }
}

pub(super) struct Pipes {
    input: Port,
    output: Port,
    auxiliary: Port,
    terminal: Option<Terminal>,
    status: Port,
    pending: Vec<u8>,
    code: Vec<u8>,
}

impl Pipes {
    pub fn bind(root: &Path, tty: bool) -> io::Result<Self> {
        let [input, output, auxiliary, status] = PIPE_PORTS.map(|port| {
            let socket = UnixListener::bind(root.join(port.to_string()))?;
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>(Port::Waiting(socket))
        });
        std::fs::write(root.join("control/pipe"), b"")?;
        Ok(Self {
            input: input?,
            output: output?,
            auxiliary: auxiliary?,
            terminal: if tty {
                std::fs::write(root.join("control/tty"), b"")?;
                Some(Terminal::enter()?)
            } else {
                None
            },
            status: status?,
            pending: Vec::new(),
            code: Vec::new(),
        })
    }

    fn send(&mut self) -> io::Result<bool> {
        let Some(socket) = self.input.connect()? else {
            return Ok(false);
        };
        if self.pending.is_empty() {
            if !ready(0, libc::POLLIN)? {
                return Ok(false);
            }
            let mut buf = [0; 8192];
            let n = io::stdin().read(&mut buf)?;
            if self.terminal.is_some() && (n == 0 || buf[..n].contains(&0x1d)) {
                return Err(io::Error::other("terminal disconnected"));
            }
            if n == 0 {
                self.input = Port::Closed;
                return Ok(true);
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
        match socket.write(&self.pending) {
            Ok(0) => self.input = Port::Closed,
            Ok(n) => {
                self.pending.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                ) =>
            {
                self.input = Port::Closed
            }
            Err(e) => return Err(e),
        }
        Ok(true)
    }

    pub fn pump(&mut self) -> io::Result<bool> {
        let mut progress = self.send()?;
        progress |= self.output.output(1, io::stdout())?;
        if let Some(terminal) = &mut self.terminal {
            terminal.update(self.auxiliary.connect()?)?;
        } else {
            progress |= self.auxiliary.output(2, io::stderr())?;
        }
        if let Some(socket) = self.status.connect()? {
            if !self.code.ends_with(b"\n") {
                let mut buf = [0; 5];
                match socket.read(&mut buf) {
                    Ok(0) => return Err(io::Error::other("missing pipe status")),
                    Ok(n) => self.code.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(progress),
                    Err(e) => return Err(e),
                }
                if self.code.len() > 4 {
                    return Err(io::Error::other("invalid pipe status"));
                }
            }
            if self.code.ends_with(b"\n")
                && matches!(self.output, Port::Closed)
                && (self.terminal.is_some() || matches!(self.auxiliary, Port::Closed))
            {
                self.status = Port::Closed;
            }
        }
        Ok(progress)
    }

    pub fn exit_code(&self) -> Option<i32> {
        if !matches!(self.status, Port::Closed) {
            return None;
        }
        std::str::from_utf8(&self.code)
            .ok()?
            .strip_suffix('\n')?
            .parse::<u8>()
            .ok()
            .map(i32::from)
    }
}
