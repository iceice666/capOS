//! One approved Cargo invocation in a fresh Seatbelt sandbox.
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{isolate_descriptors, parameter, staging_root};
use crate::codex::tools::DevTools;

// Seatbelt's localhost rule permits access to other loopback services on this
// Mac. On Darwin it can also match a wildcard bind. Disclose both at approval.
const POLICY: &str = r#"
(version 1)
(deny default)
(deny file-read* (with errno 2))
(allow process-fork sysctl-read)
(allow signal (target self))
; Resolve /etc/hosts through the system symlink without DNS access.
(allow file-read-metadata (literal "/etc") (literal "/private/etc"))
(allow file-read-metadata (literal "/private") (literal "/private/tmp") (literal (param "ROOT")))
(allow file-read* (literal "/") (literal "/dev/null") (literal "/dev/urandom")
    (literal "/dev/random") (literal "/private/var/select/sh")
    (literal "/private/etc/localtime") (literal "/private/etc/hosts")
    (subpath "/usr/share") (subpath (param "WORK")) (subpath (param "SCRATCH")))
(allow file-read* file-map-executable (subpath "/usr/lib") (subpath "/System"))
(allow file-read* file-map-executable process-exec (subpath "/bin") (subpath "/usr/bin"))
(allow file-write-data (literal "/dev/null"))
(allow file-write* (subpath (param "HOME")) (subpath (param "TMP")))
(allow network-bind network-inbound (local tcp "localhost:*") (subpath (param "TMP")))
(allow network-outbound (remote tcp "localhost:*") (subpath (param "TMP")))
"#;

const MAX_OUTPUT: usize = 64 * 1024;

pub(super) fn run(
    tools: &DevTools,
    work: &Path,
    args: &[String],
    cancelled: &AtomicBool,
) -> Result<String> {
    let root = staging_root()?;
    let scratch = root.path();
    let home = scratch.join("home");
    let tmp = scratch.join("tmp");
    fs::create_dir(&home)?;
    fs::create_dir(&tmp)?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .current_dir(work)
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env("LANG", "en_US.UTF-8")
        .env("SHELL", "/bin/bash");
    parameter(&mut cmd, "WORK", work)?;
    parameter(
        &mut cmd,
        "ROOT",
        work.parent().context("missing snapshot root")?,
    )?;
    parameter(&mut cmd, "SCRATCH", scratch)?;
    parameter(&mut cmd, "HOME", &home)?;
    parameter(&mut cmd, "TMP", &tmp)?;
    let mut policy = POLICY.to_owned();
    tools.configure_command(&mut cmd, &mut policy, scratch)?;
    cmd.arg("-p")
        .arg(policy)
        .arg(tools.bundle.join("bin/cargo"))
        .args(["test", "--offline", "--locked"])
        .args(args);
    // Inspect the host's descriptors before starting the sandbox. The test
    // sandbox itself has no access to /dev/fd.
    isolate_descriptors().context("cannot isolate socket test descriptors")?;
    execute(cmd, cancelled, Duration::from_secs(300))
}

fn execute(mut cmd: Command, cancelled: &AtomicBool, timeout: Duration) -> Result<String> {
    let (mut reader, writer) = io::pipe()?;
    // A detached helper can retain a copy of stdout after Cargo exits. Never
    // wait for pipe EOF. Only the reading end should be nonblocking.
    // SAFETY: reader owns a live pipe descriptor.
    if unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    cmd.process_group(0)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    ensure!(!cancelled.load(Ordering::Acquire), "session ended");
    let mut child = cmd.spawn().context("cannot start sandboxed cargo test")?;
    drop(cmd);
    let mut output = Vec::new();
    let started = Instant::now();
    let result = loop {
        if cancelled.load(Ordering::Acquire) {
            break Err(anyhow::anyhow!("socket test cancelled"));
        }
        if started.elapsed() >= timeout {
            break Err(anyhow::anyhow!("socket test timed out"));
        }
        if let Err(e) = drain(&mut reader, &mut output) {
            break Err(e);
        }
        // SAFETY: waitid fills the local siginfo. Keep the leader unreaped
        // until sending SIGKILL so its process group cannot be reused.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let ret = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if ret != 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                break Err(error.into());
            }
        } else if info.si_pid != 0 {
            break Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // SAFETY: child is the leader of a new, still reserved process group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    // Close the pipe before waiting so a writer cannot stay blocked on a
    // full pipe if the enclosing sandbox denied the process-group signal.
    let result = result.and_then(|()| drain(&mut reader, &mut output));
    drop(reader);
    let status = child.wait()?;
    result?;
    let text = format!("cargo test {status}\n{}", String::from_utf8_lossy(&output));
    ensure!(status.success(), "{text}");
    Ok(text)
}

fn drain(reader: &mut io::PipeReader, output: &mut Vec<u8>) -> Result<()> {
    let mut chunk = [0; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                ensure!(
                    output.len() + n <= MAX_OUTPUT,
                    "socket test output exceeds 64 KiB"
                );
                output.extend_from_slice(&chunk[..n]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    #[test]
    fn cancellation_and_large_output_stop_the_command() -> Result<()> {
        let cancelled = AtomicBool::new(true);
        let invoke = |script: &str| {
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(script);
            execute(cmd, &cancelled, Duration::from_secs(1))
        };
        assert!(invoke("exit 0").unwrap_err().to_string().contains("ended"));
        cancelled.store(false, Ordering::Release);
        assert!(
            invoke("sleep 2")
                .unwrap_err()
                .to_string()
                .contains("timed out")
        );
        let oversized = format!("printf '%{}s' x", MAX_OUTPUT + 1);
        assert!(
            invoke(&oversized)
                .unwrap_err()
                .to_string()
                .contains("exceeds")
        );
        let failure = invoke("echo stderr >&2; exit 9").unwrap_err().to_string();
        assert!(failure.contains("stderr") && failure.contains('9'));
        Ok(())
    }

    #[test]
    #[ignore = "requires an approved bundle in CAPOS_CODEX_TOOLS and macOS Seatbelt"]
    fn tests_get_local_tcp_and_private_unix_sockets() -> Result<()> {
        let tools = DevTools {
            bundle: PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").context("missing tools")?)
                .canonicalize()?,
            vendor: None,
        };
        let root = staging_root()?;
        let work = root.path().join("work");
        let outside = root.path().join("outside.sock");
        let _listener = UnixListener::bind(&outside)?;
        fs::create_dir(&work)?;
        fs::write(
            work.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(
            work.join("Cargo.lock"),
            "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )?;
        fs::write(
            work.join("lib.rs"),
            r#"
#[test]
fn sockets() {
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let _client = TcpStream::connect(tcp.local_addr().unwrap()).unwrap();
    let _server = tcp.accept().unwrap();
    let socket = std::env::temp_dir().join("fixture.sock");
    let unix = UnixListener::bind(&socket).unwrap();
    let _client = UnixStream::connect(&socket).unwrap();
    let _server = unix.accept().unwrap();
    let outside = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    assert!(UnixStream::connect(outside.join("outside.sock")).is_err());
    assert!(std::fs::write("lib.rs", "mutated").is_err());
    assert!(UdpSocket::bind("127.0.0.1:0").is_err());
    assert_eq!(TcpListener::bind("192.0.2.1:0").unwrap_err().raw_os_error(), Some(1));
    assert!(std::env::var_os("HTTPS_PROXY").is_none());
}
"#,
        )?;
        let output = run(&tools, &work, &["--lib".into()], &AtomicBool::new(false))?;
        ensure!(output.contains("1 passed"), "{output}");
        Ok(())
    }
}
