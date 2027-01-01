//! One inherited, host-only socket per invocation. No PID lookup, listener,
//! guest mount or vsock endpoint grants access to this channel.
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Result, ensure};
use capos::exec_result::{CONTROLLED_VERSION, ExecOutcome};
use capos::handlers::{Captured, Error, ExecResult, Outcome};
use capos::runtime::AuditEntry;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    cancel: String,
}

enum Phase {
    Preparing,
    Executing,
    Exited(u8),
    Cancelled,
    CleanupFailed,
}

pub(super) struct Control {
    socket: UnixStream,
    start: Instant,
    phase: Phase,
    process: Option<String>,
    audit: Vec<String>,
    pending: Vec<u8>,
}

impl Control {
    pub fn inherit(fd: i32) -> Result<Self> {
        ensure!(fd > 2, "control requires a dedicated socket");
        // SAFETY: fcntl checks the caller-supplied number. Keep both copies
        // out of the helper, and take ownership only of our fresh duplicate.
        let socket = unsafe {
            if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error().into());
            }
            let dup = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3);
            if dup == -1 {
                return Err(io::Error::last_os_error().into());
            }
            UnixStream::from_raw_fd(dup)
        };
        let mut kind: libc::c_int = 0;
        let mut len = size_of_val(&kind) as libc::socklen_t;
        // SAFETY: getsockopt writes at most len bytes into the live integer.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_TYPE,
                (&raw mut kind).cast(),
                &mut len,
            )
        };
        ensure!(
            rc == 0 && kind == libc::SOCK_STREAM && socket.peer_addr().is_ok(),
            "control requires a connected Unix stream socket"
        );
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            start: Instant::now(),
            phase: Phase::Preparing,
            process: None,
            audit: Vec::new(),
            pending: Vec::new(),
        })
    }

    fn send(&mut self, event: Value) -> io::Result<()> {
        // Never wait for a stalled owner. A partial frame is not a result.
        self.socket.write_all(format!("{event}\n").as_bytes())
    }

    pub fn launching(&mut self) {
        self.phase = Phase::Executing;
    }

    pub fn started(&mut self, env: &str) -> io::Result<()> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let process = format!("{env}:{:032x}", u128::from_ne_bytes(nonce));
        self.send(json!({"event":"started", "process":process}))?;
        self.process = Some(process);
        Ok(())
    }

    pub fn forwarded(&mut self, host: u16, guest: u16) -> io::Result<()> {
        self.send(json!({"event":"forwarded", "process":self.process, "host":host, "guest":guest}))
    }

    pub fn poll(&mut self) -> io::Result<()> {
        // Bound both memory and work per helper poll, even without a newline.
        let mut buf = [0; 256];
        let n = match self.socket.read(&mut buf) {
            Ok(0) => return Err(io::Error::other("control socket disconnected")),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        for &byte in &buf[..n] {
            if byte != b'\n' {
                if self.pending.len() == buf.len() {
                    return Err(io::Error::other("control request too long"));
                }
                self.pending.push(byte);
                continue;
            }
            let request = serde_json::from_slice::<Cancel>(&self.pending);
            self.pending.clear();
            if let Ok(request) = request
                && self.process.as_ref() == Some(&request.cancel)
            {
                self.phase = Phase::Cancelled;
                return Err(io::Error::other("cancelled by owner"));
            }
            self.send(json!({"event":"rejected"}))?;
        }
        Ok(())
    }

    pub fn record(
        &mut self,
        result: Outcome<ExecResult<Captured>>,
        audit: Vec<AuditEntry>,
    ) -> Result<ExitCode> {
        self.audit = audit.iter().map(crate::vm_audit_line).collect();
        let code = u8::try_from(result?.exit_code)?;
        self.phase = Phase::Exited(code);
        Ok(ExitCode::from(code))
    }

    pub fn cleanup_failed(&mut self) {
        self.phase = Phase::CleanupFailed;
    }

    // Called exactly once, after releasing the environment lock. The wait
    // loop decides whether exit or cancellation won, never a second waiter.
    pub fn finish(&mut self, status: Result<ExitCode>) -> ExitCode {
        let ms = crate::elapsed_ms(self.start);
        let mut result = match (&self.phase, &status) {
            (Phase::Exited(code), Ok(_)) => ExecOutcome::completed((*code).into(), ms),
            (Phase::Cancelled, _) => ExecOutcome::cancelled(ms),
            (Phase::Preparing, _) => ExecOutcome::denied(ms),
            (Phase::Executing, Err(e)) => match e.downcast_ref::<Error>() {
                Some(Error::Denied(_) | Error::NotFound(_) | Error::Rejected(_)) => {
                    ExecOutcome::denied(ms)
                }
                Some(Error::TimedOut(_)) => ExecOutcome::timed_out(ms),
                _ => ExecOutcome::environment_error(ms),
            },
            _ => ExecOutcome::environment_error(ms),
        };
        result.version = CONTROLLED_VERSION;
        let diagnostic = status.as_ref().err().map(|e| format!("{e:#}"));
        let event = json!({"event":"finished", "process":self.process, "result":result,
                           "audit":self.audit, "diagnostic":diagnostic});
        if self.send(event).is_err() {
            return ExitCode::from(2);
        }
        status.unwrap_or(ExitCode::from(2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn control_requires_a_dedicated_stream() {
        for fd in [0, 1, 2, i32::MAX] {
            assert!(Control::inherit(fd).is_err());
        }
        let (socket, _peer) = UnixDatagram::pair().unwrap();
        assert!(Control::inherit(socket.as_raw_fd()).is_err());
    }

    #[test]
    fn fragmented_cancellation_cannot_mask_unconfirmed_cleanup() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let mut control = Control::inherit(socket.as_raw_fd()).unwrap();
        drop(socket);
        control.launching();
        control.started("env").unwrap();
        let process = control.process.clone().unwrap();
        peer.write_all(b"{\"cancel\":123}\n{\"cancel\":").unwrap();
        control.poll().unwrap();
        writeln!(peer, "\"{process}\"}}").unwrap();
        assert!(control.poll().is_err());
        assert!(matches!(control.phase, Phase::Cancelled));
        control.cleanup_failed();
        let code = control.finish(Err(anyhow::anyhow!("residue")));
        assert_eq!(code, ExitCode::from(2));
        drop(control);
        let events: Vec<Value> = BufReader::new(peer)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert_eq!(events.len(), 3);
        assert_eq!(events[1]["event"], "rejected");
        assert_eq!(events[2]["result"]["outcome"], "environment_error");
        assert_eq!(events[2]["process"], process);
    }
}
