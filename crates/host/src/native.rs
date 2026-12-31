//! Shared macOS child isolation, authenticated proxy and terminal lifecycle.
use std::env;
use std::fs::{self, Permissions};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use capos::handlers::Destination;
use capos::handlers::proxy::{LoopbackProxy, Proxy};
use capos::handlers::vm::Interrupts;

use super::Streams;

pub(crate) mod shell;
pub(crate) mod test_broker;
pub(crate) mod test_mcp;
mod test_runner;
mod tty;

// Nix packages often use a shell wrapper and an executable in separate store paths.
const NIX: &str = r#"
(allow file-read* file-map-executable process-exec (subpath "/nix/store"))
"#;

// /dev/tty refers to the child's controlling terminal in its new session.
const TTY: &str = r#"
(allow file-read* file-write-data file-ioctl (literal "/dev/tty") (literal (param "PTY")))
"#;

pub fn executable(name: &str, path: Option<PathBuf>) -> Result<PathBuf> {
    let path = match path {
        Some(path) => path,
        None => env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name))
            .find(|p| {
                !crate::profile::is_wrapper(p)
                    && p.is_file()
                    && p.metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            })
            .with_context(|| {
                format!("cannot find macOS {name} on PATH. Pass --binary with a trusted executable")
            })?,
    };
    let path = path
        .canonicalize()
        .context("cannot resolve native CLI binary")?;
    ensure!(path.is_file(), "expected a regular CLI file");
    ensure!(
        !crate::profile::is_wrapper(&path),
        "expected a native CLI, found a capOS wrapper"
    );
    Ok(path)
}

pub fn validate(streams: &Streams) -> Result<()> {
    ensure!(
        !streams.pipe || !std::io::stdin().is_terminal(),
        "--pipe requires non-terminal stdin"
    );
    ensure!(
        !streams.tty || (std::io::stdin().is_terminal() && std::io::stdout().is_terminal()),
        "--tty requires a terminal on stdin and stdout"
    );
    Ok(())
}

pub fn staging_root() -> Result<tempfile::TempDir> {
    Ok(tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/private/tmp")?)
}

pub fn parameter(cmd: &mut Command, name: &str, path: &Path) -> Result<()> {
    cmd.arg("-D").arg(format!(
        "{name}={}",
        path.to_str().context("expected UTF-8 path")?
    ));
    Ok(())
}

pub struct Sandbox<'a> {
    pub cmd: Command,
    pub policy: String,
    /// TTY only. Replace the fixed session limit with an idle limit.
    pub idle_timeout: Option<Duration>,
    binary: &'a Path,
    _proxy: LoopbackProxy,
}

impl<'a> Sandbox<'a> {
    pub fn new(
        root: &Path,
        binary: &'a Path,
        destination: Arc<dyn Destination>,
        read_denial: &str,
    ) -> Result<Self> {
        let scratch = root.join("scratch");
        let tmp = scratch.join("tmp");
        fs::create_dir(&tmp)?;
        let proxy = Proxy::start_loopback(vec![destination]).map_err(|e| anyhow!(e))?;
        let ca = root.join("proxy.pem");
        fs::write(&ca, proxy.authority_pem())?;
        let mut policy = include_str!("native.sb")
            .replace("@PORT@", &proxy.port().to_string())
            .replace("@READ_DENIAL@", read_denial);
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.env_clear().current_dir(scratch.join("work"));
        parameter(&mut cmd, "CLI", binary)?;
        parameter(&mut cmd, "SCRATCH", &scratch)?;
        parameter(&mut cmd, "CA", &ca)?;
        if binary.starts_with("/nix/store") {
            policy.push_str(NIX);
        }
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            cmd.env(key, proxy.proxy_url());
        }
        for key in ["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "CURL_CA_BUNDLE"] {
            cmd.env(key, &ca);
        }
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("SHELL", "/bin/bash")
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", &tmp);
        Ok(Self {
            cmd,
            policy,
            idle_timeout: None,
            binary,
            _proxy: proxy,
        })
    }

    pub fn run(
        self,
        streams: &Streams,
        timeout: Duration,
        interrupts: &Interrupts,
        argv: &[String],
    ) -> Result<i32> {
        let Self {
            mut cmd,
            mut policy,
            idle_timeout,
            binary,
            _proxy,
        } = self;
        let mut terminal = if streams.tty {
            let terminal = tty::Terminal::prepare(&mut cmd)?;
            parameter(&mut cmd, "PTY", terminal.slave_path())?;
            policy.push_str(TTY);
            cmd.env("TERM", "xterm-256color");
            Some(terminal)
        } else {
            cmd.process_group(0);
            if !streams.pipe {
                cmd.stdin(Stdio::null());
            }
            None
        };
        cmd.arg("-p").arg(policy).arg(binary).args(argv);
        let result = run_child(cmd, terminal.as_mut(), timeout, idle_timeout, interrupts);
        if !matches!(result, Ok(0))
            && let Some(terminal) = &terminal
        {
            terminal.reset_display();
        }
        result
    }
}

#[derive(Debug)]
struct Aborted;

impl std::fmt::Display for Aborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("native terminal interrupted")
    }
}

impl std::error::Error for Aborted {}

/// Only the explicit Ctrl-] escape requests that edits be discarded.
pub(crate) fn was_aborted(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .is_some_and(|inner| inner.is::<Aborted>())
    })
}

// The CLI has no reason to inherit a caller's open files or sockets.
// Mark them before spawning, without closing anything capOS itself uses.
pub(crate) fn isolate_descriptors() -> std::io::Result<()> {
    for entry in fs::read_dir("/dev/fd")? {
        let Ok(fd) = entry?.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        // SAFETY: F_SETFD takes a single integer flag and no pointers.
        if fd > 2 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EBADF) {
                return Err(error);
            }
        }
    }
    Ok(())
}

struct SessionTimer {
    since: Instant,
    timeout: Duration,
    idle_timeout: Option<Duration>,
}

impl SessionTimer {
    fn check(&mut self, now: Instant, activity: bool) -> Result<()> {
        if let Some(idle) = self.idle_timeout {
            if activity {
                self.since = now;
            }
            ensure!(
                now.duration_since(self.since) < idle,
                "native session timed out after {} seconds of terminal inactivity",
                idle.as_secs()
            );
        } else {
            ensure!(
                now.duration_since(self.since) < self.timeout,
                "native session timed out"
            );
        }
        Ok(())
    }
}

fn run_child(
    mut cmd: Command,
    mut terminal: Option<&mut tty::Terminal>,
    timeout: Duration,
    idle_timeout: Option<Duration>,
    interrupts: &Interrupts,
) -> Result<i32> {
    isolate_descriptors()?;
    ensure!(!interrupts.interrupted(), "native session interrupted");
    let mut child = cmd.spawn().context("cannot start macOS sandbox-exec")?;
    // Release the parent's copies of the slave descriptors before relaying.
    drop(cmd);
    let mut timer = SessionTimer {
        since: Instant::now(),
        timeout,
        idle_timeout: terminal.as_ref().and(idle_timeout),
    };
    let mut activity = false;
    let result = loop {
        // SAFETY: waitid writes to a local siginfo. Keep the process group
        // leader unreaped until group cleanup to prevent PID reuse.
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
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                break Err(error.into());
            }
        } else if info.si_pid != 0 {
            break Ok(());
        }
        if interrupts.interrupted() {
            break Err(anyhow!("native session interrupted"));
        }
        if let Err(error) = timer.check(Instant::now(), activity) {
            break Err(error);
        }
        if let Some(terminal) = &mut terminal {
            activity = match terminal.pump() {
                Ok(activity) => activity,
                Err(err) => break Err(err.into()),
            };
        } else {
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    // SAFETY: the child leads a separate process group. Stop helpers too.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let status = child.wait()?;
    result?;
    if let Some(terminal) = terminal {
        terminal.finish()?;
    }
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_activity_only_resets_an_idle_limit() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut timer = SessionTimer {
            since: start,
            timeout: Duration::from_secs(600),
            idle_timeout: Some(Duration::from_secs(900)),
        };
        timer.check(at(800), true).unwrap();
        timer.check(at(1699), false).unwrap();
        let error = timer.check(at(1700), false).unwrap_err();
        assert!(error.to_string().contains("terminal inactivity"));
        timer.idle_timeout = None;
        timer.since = start;
        assert!(timer.check(at(600), true).is_err());
    }
}
