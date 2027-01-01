//! A port grant exists only inside one helper wait loop. The only host
//! network operation is accepting IPv4 loopback clients. Even a malicious
//! guest can neither select a host destination nor ask us to dial one.
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::num::NonZeroU16;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use super::VmOwner;
use crate::vm_helper::{FORWARD_DATA, FORWARD_WATCH};

const MAX_CLIENTS: usize = 4;

pub(super) struct Forward {
    host: u16,
    guest: NonZeroU16,
    watch: UnixListener,
    monitor: Option<UnixStream>,
    workers: UnixListener,
    listener: Option<TcpListener>,
    waiting: Option<TcpStream>,
    clients: Vec<Client>,
}

impl Forward {
    pub fn prepare(root: &Path, host: u16, guest: NonZeroU16) -> io::Result<Self> {
        let bind = |port: u32| {
            let socket = UnixListener::bind(root.join(port.to_string()))?;
            socket.set_nonblocking(true)?;
            Ok::<_, io::Error>(socket)
        };
        fs::write(root.join("control/forward-port"), guest.to_string())?;
        fs::write(root.join("control/forward.sh"), include_str!("forward.sh"))?;
        Ok(Self {
            host,
            guest,
            watch: bind(FORWARD_WATCH)?,
            workers: bind(FORWARD_DATA)?,
            monitor: None,
            listener: None,
            waiting: None,
            clients: Vec::new(),
        })
    }

    // False retires the whole mapping, including existing connections. The
    // watcher is a liveness hint from the guest, never a source of authority.
    pub fn pump(&mut self, owner: &dyn VmOwner) -> io::Result<bool> {
        if self.monitor.is_none() {
            let Some((monitor, _)) = available(self.watch.accept())? else {
                return Ok(true);
            };
            monitor.set_nonblocking(true)?;
            self.monitor = Some(monitor);
        }
        let mut byte = [0];
        if let Some(n) = available(self.monitor.as_mut().unwrap().read(&mut byte))? {
            if n == 0 || byte != *b"+" || self.listener.is_some() {
                return Ok(false);
            }
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, self.host))?;
            listener.set_nonblocking(true)?;
            owner.forwarded(listener.local_addr()?.port(), self.guest.get())?;
            self.listener = Some(listener);
        }
        let Some(listener) = &self.listener else {
            return Ok(true);
        };
        self.clients
            .retain_mut(|client| client.pump().unwrap_or(false));
        if self.clients.len() < MAX_CLIENTS {
            if self.waiting.is_none()
                && let Some((stream, _)) = available(listener.accept())?
            {
                stream.set_nonblocking(true)?;
                self.waiting = Some(stream);
            }
            if self.waiting.is_some()
                && let Some((worker, _)) = available(self.workers.accept())?
            {
                worker.set_nonblocking(true)?;
                self.clients.push(Client {
                    stream: self.waiting.take().unwrap(),
                    worker,
                    inbound: Flow {
                        pending: b"go\n".to_vec(),
                        ..Flow::default()
                    },
                    outbound: Flow::default(),
                });
            }
        }
        Ok(true)
    }
}

fn available<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

struct Client {
    stream: TcpStream,
    worker: UnixStream,
    inbound: Flow,
    outbound: Flow,
}

impl Client {
    fn pump(&mut self) -> io::Result<bool> {
        if self.inbound.pump(&mut self.stream, &mut self.worker)? {
            self.worker.shutdown(Shutdown::Write)?;
        }
        if self.outbound.pump(&mut self.worker, &mut self.stream)? {
            self.stream.shutdown(Shutdown::Write)?;
        }
        Ok(!(self.inbound.eof && self.outbound.eof))
    }
}

#[derive(Default)]
struct Flow {
    pending: Vec<u8>,
    eof: bool,
}

impl Flow {
    // At most one bounded read and write per direction per poll. Do not
    // block revocation, deadlines or stdio behind a slow reader.
    fn pump(&mut self, source: &mut impl Read, sink: &mut impl Write) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        if self.pending.is_empty() {
            let mut buf = [0; 16384];
            let Some(n) = available(source.read(&mut buf))? else {
                return Ok(false);
            };
            if n == 0 {
                self.eof = true;
                return Ok(true);
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
        if let Some(n) = available(sink.write(&self.pending))? {
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            self.pending.drain(..n);
        }
        Ok(false)
    }
}
