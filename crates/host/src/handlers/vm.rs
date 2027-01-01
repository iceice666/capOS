//! An executor that runs each command in its own microVM.
//!
//! The VM is the handler of last resort for programs the effect system cannot
//! see into, such as `git` or a compiler. It gets:
//!
//! - a read-only root file system with a fixed set of tools,
//! - one directory under `/work/<name>` for each workspace it is granted.
//!   The workspace itself is shared read-only. What the VM writes there
//!   stays in a layer of its own, and when the command has ended the
//!   changes go to the workspace handler as one export, which checks them,
//! - no network device. When it is granted destinations, it gets one
//!   channel to a [`Proxy`] on the host, which passes each HTTP request to
//!   those destination handlers. An owned offline stream can instead expose
//!   one explicit inbound loopback port for the duration of the call.
//!
//! The VM runs in a helper process (see [`crate::vm_helper`]) because libkrun
//! takes over the process that starts it.

use crate::exec_result::Resources;
use std::fs::File;
use std::io::{self, Read};
use std::num::NonZeroU16;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use super::changes::Changes;
use super::proxy::Proxy;
use super::{
    Captured, Destination, Error, ExecResult, Executor, Handler, HandlerSet, Mount, MountMode,
    Outcome, Workspace,
};
#[cfg(target_os = "linux")]
use crate::vm_helper::HelperMount;

pub mod artifacts;
use artifacts::ArtifactGrant;
#[cfg(target_os = "macos")]
mod history;
#[cfg(target_os = "macos")]
pub use history::HistoryFiles;
mod forward;
mod native_review;
mod pipe;
mod reviewed;
mod stage;
pub use stage::WorkspaceCopy;
mod terminal;
pub use reviewed::{Snapshot, reviewed_grant, reviewed_workspace};
pub use terminal::Interrupts;

/// Most bytes of stdout or of stderr returned to the caller.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct VmConfig {
    /// The `capos` binary, which is started again as `capos vm-helper`.
    pub helper: PathBuf,
    /// The libkrun shared library.
    pub libkrun: PathBuf,
    /// The directory used as the VM's read-only root.
    pub rootfs: PathBuf,
    pub cpus: u8,
    pub ram_mib: u32,
    /// The VM is killed if the command runs longer than this.
    pub timeout: Duration,
}

impl VmConfig {
    /// Reads `CAPOS_LIBKRUN` and `CAPOS_ROOTFS`, set by the Linux Nix shell.
    pub fn from_env(helper: PathBuf) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        let helper = std::env::var_os("CAPOS_VM_HELPER")
            .map(PathBuf::from)
            .unwrap_or(helper);
        let variable = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .ok_or_else(|| format!("{name} is not set"))
        };
        Ok(Self {
            helper,
            libkrun: variable("CAPOS_LIBKRUN")?,
            rootfs: variable("CAPOS_ROOTFS")?,
            cpus: 2,
            // The guest takes host memory only as it uses it. The layer
            // that holds what a command writes is in this memory too.
            ram_mib: 4096,
            timeout: Duration::from_secs(600),
        })
    }
}

enum Console {
    Capture,
    Pipe,
    Terminal,
}

/// One foreground invocation. The owner may observe the host-created
/// scratch location and ask the existing wait loop to stop its own child.
/// An owner handles foreground signals itself, including in terminal mode.
pub trait VmOwner: Send + Sync {
    fn staging(&self, scratch: &std::path::Path) -> io::Result<()>;
    fn started(&self, helper: u32) -> io::Result<()>;
    fn poll(&self) -> io::Result<()>;
    fn forwarded(&self, _host: u16, _guest: u16) -> io::Result<()> {
        Err(io::Error::other("owner does not support forwarding"))
    }
}

pub struct VmExecutor {
    owner: Option<Arc<dyn VmOwner>>,
    forward: Option<(u16, NonZeroU16)>,
    config: VmConfig,
    require_success: bool,
    console: Console,
    control_mib: Option<u32>,
    boot_input: Option<Vec<u8>>,
    meter: Option<Arc<Mutex<Resources>>>,
    artifacts: Option<Arc<ArtifactGrant>>,
}

impl VmExecutor {
    pub fn new(config: VmConfig) -> Self {
        Self {
            config,
            owner: None,
            forward: None,
            require_success: false,
            console: Console::Capture,
            control_mib: None,
            boot_input: None,
            meter: None,
            artifacts: None,
        }
    }

    pub fn with_owner(mut self, owner: Arc<dyn VmOwner>) -> Self {
        self.owner = Some(owner);
        self
    }

    /// One explicitly requested host loopback listener for this offline VM.
    pub fn with_forward(mut self, host: u16, guest: NonZeroU16) -> Self {
        self.forward = Some((host, guest));
        self
    }

    /// The CLI allocates a fresh meter for each single-shot execution.
    pub fn with_meter(mut self, meter: Option<Arc<Mutex<Resources>>>) -> Self {
        self.meter = meter;
        self
    }

    /// Request an independent guest-only output tree for this run.
    pub fn with_artifacts(mut self, grant: Arc<ArtifactGrant>) -> Self {
        self.artifacts = Some(grant);
        self
    }

    /// Limit host control files, independent of workspace staging.
    pub fn with_control_limit(mut self, mib: u32) -> Self {
        self.control_mib = Some(mib);
        self
    }

    /// Offer the guest a single startup input over a private vsock port.
    /// The guest can read this value, including any code it runs afterwards.
    pub fn with_boot_input(mut self, bytes: Vec<u8>) -> Self {
        self.boot_input = Some(bytes);
        self
    }

    /// Grant the command this process's standard streams.
    pub fn with_stdio(mut self) -> Self {
        self.console = Console::Pipe;
        self
    }

    /// Use the foreground terminal exclusively for this VM invocation.
    pub fn with_terminal(mut self) -> Self {
        self.console = Console::Terminal;
        self
    }

    /// Preserve the historical Wasm behavior unless explicitly requested.
    pub fn export_on_success(mut self) -> Self {
        self.require_success = true;
        self
    }
}

impl Executor for VmExecutor {
    fn describe(&self) -> String {
        "executor (microVM, network only through granted destinations)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        self.exec_bytes(argv, grants).map(|result| {
            result.map_output(|stream| String::from_utf8_lossy(&stream.bytes).into_owned())
        })
    }

    fn exec_bytes(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult<Captured>> {
        if argv.is_empty() {
            return Err(Error::Denied("there is no command to run".into()));
        }

        // Turn every granted handler into a mount before anything starts, so
        // that a grant this executor cannot honour stops the whole call.
        let mut names: Vec<String> = Vec::with_capacity(grants.len());
        if self.artifacts.is_some() {
            if !matches!(self.console, Console::Capture) || !self.require_success {
                return Err(Error::Denied(
                    "artifacts require successful non-streaming execution".into(),
                ));
            }
            names.push("artifacts".into());
        }
        let mut mounts: Vec<(String, Arc<dyn Workspace>, Mount)> = Vec::new();
        let mut destinations: Vec<Arc<dyn Destination>> = Vec::new();
        for (name, handler) in grants {
            check_name(&name)?;
            if names.contains(&name) {
                return Err(Error::Denied(format!("`{name}` is granted twice")));
            }
            names.push(name.clone());
            match handler {
                Handler::Workspace(workspace) => {
                    let mount = workspace.mount()?;
                    mounts.push((name, workspace, mount));
                }
                Handler::Destination(destination) => destinations.push(destination),
                Handler::Executor(_) => {
                    return Err(Error::Denied(format!(
                        "`{name}`: a microVM cannot be given an executor"
                    )));
                }
            }
        }

        let failed = |what: &str, error: &dyn std::fmt::Display| {
            Error::Failed(format!("microVM: {what}: {error}"))
        };

        // `control` is shared with the guest. The helper's own log is kept
        // beside it, where the guest cannot reach it.
        let scratch = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|e| failed("no scratch directory", &e))?;
        if let Some(owner) = &self.owner {
            owner
                .staging(scratch.path())
                .map_err(|e| failed("owner", &e))?;
        }
        let control = scratch.path().join("control");
        std::fs::create_dir(&control).map_err(|e| failed("no control directory", &e))?;
        std::fs::create_dir(control.join("changes"))
            .map_err(|e| failed("no directory for changes", &e))?;

        let mut table = String::new();
        #[cfg(target_os = "linux")]
        let mut shared = Vec::with_capacity(mounts.len());
        for (index, (name, _, mount)) in mounts.iter().enumerate() {
            let tag = format!("ws{index}");
            let mode = match mount.mode {
                MountMode::ReadOnly => "ro",
                MountMode::Scratch => "scratch",
                MountMode::Export => "rw",
            };
            table.push_str(&format!("{tag} {name} {mode}\n"));
            #[cfg(target_os = "macos")]
            stage::copy(&mount.dir, &scratch.path().join(&tag))
                .map_err(|e| failed(&format!("cannot stage {name}"), &e))?;
            #[cfg(target_os = "linux")]
            shared.push(HelperMount {
                tag,
                fd: mount.dir.as_raw_fd(),
                read_only: true,
            });
        }
        if self.artifacts.is_some() {
            table.push_str("artifacts artifacts out\n");
        }
        std::fs::write(control.join("mounts"), table).map_err(|e| failed("mounts", &e))?;
        // Guest init uses this file's mtime as a clock floor. Write it only
        // after all workspace copies are complete.
        let mut script = command_line(argv);
        let mut forward = if let Some((host, guest)) = self.forward {
            if self.owner.is_none()
                || matches!(self.console, Console::Capture)
                || !destinations.is_empty()
            {
                return Err(Error::Denied(
                    "forwarding requires an owned offline stream".into(),
                ));
            }
            script.insert_str(0, "/bin/sh /ctl/forward.sh </dev/null >/dev/null 2>&1 &\n");
            Some(
                forward::Forward::prepare(scratch.path(), host, guest)
                    .map_err(|e| failed("forward setup", &e))?,
            )
        } else {
            None
        };
        std::fs::write(control.join("run.sh"), script).map_err(|e| failed("run.sh", &e))?;

        // The proxy's socket is beside the control directory, not in it. The
        // guest reaches it only through the one vsock port the helper opens.
        let proxy = if destinations.is_empty() {
            None
        } else {
            let proxy = Proxy::start(scratch.path(), destinations)
                .map_err(|e| failed("cannot start the proxy", &e))?;
            std::fs::write(control.join("ca.pem"), proxy.authority_pem())
                .map_err(|e| failed("ca.pem", &e))?;
            Some(proxy)
        };

        let mut input = self
            .boot_input
            .as_deref()
            .map(|data| pipe::BootInput::bind(scratch.path(), data))
            .transpose()
            .map_err(|e| failed("boot input", &e))?;
        // Install once, before entering raw mode, and restore signals last.
        let interrupts = (matches!(self.console, Console::Terminal) && self.owner.is_none())
            .then(Interrupts::install)
            .transpose()
            .map_err(|e| failed("terminal signals", &e))?;
        let mut pipes = if !matches!(self.console, Console::Capture) {
            // The proxy uses its own port and a read-only CA. Exports need
            // writable control files, which streaming guests never have.
            if mounts
                .iter()
                .any(|(_, _, mount)| mount.mode == MountMode::Export)
            {
                return Err(Error::Denied("streaming cannot export".into()));
            }
            Some(
                pipe::Pipes::bind(scratch.path(), matches!(self.console, Console::Terminal))
                    .map_err(|e| failed("pipe setup", &e))?,
            )
        } else {
            None
        };

        let log_path = scratch.path().join("helper.log");
        let log = File::create(&log_path).map_err(|e| failed("helper log", &e))?;
        let log_again = log.try_clone().map_err(|e| failed("helper log", &e))?;

        let mut command = Command::new(&self.config.helper);
        command
            .arg("vm-helper")
            .arg("--libkrun")
            .arg(&self.config.libkrun)
            .arg("--rootfs")
            .arg(&self.config.rootfs)
            .arg("--control")
            .arg(&control)
            .arg("--cpus")
            .arg(self.config.cpus.to_string())
            .arg("--ram-mib")
            .arg(self.config.ram_mib.to_string())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_again);
        #[cfg(target_os = "macos")]
        for index in 0..mounts.len() {
            command.arg("--mount").arg(format!("ws{index}"));
        }
        #[cfg(target_os = "linux")]
        for mount in &shared {
            command.arg("--mount").arg(mount.format());
        }
        if let Some(proxy) = &proxy {
            command.arg("--proxy-socket").arg(proxy.socket());
        }
        #[cfg(target_os = "linux")]
        let inherited: Vec<i32> = shared.iter().map(|mount| mount.fd).collect();
        // SAFETY: the closure runs in the child between fork and exec and
        // calls only fcntl, which is async-signal-safe. It clears
        // close-on-exec on the workspace descriptors so that the helper
        // inherits exactly those and no other descriptor of this process.
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(move || {
                for fd in &inherited {
                    if libc::fcntl(*fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }

        let results = Dir::open_ambient_dir(&control, ambient_authority())
            .map_err(|e| failed("control directory", &e))?;
        if let Some(mib) = self.control_mib {
            command.arg("--control-mib").arg(mib.to_string());
        }
        let control_error = |mib| {
            if let Some(meter) = &self.meter {
                meter.lock().unwrap().control_exceeded = true;
            }
            Error::Failed(format!("microVM: exceeded {mib} MiB control limit"))
        };
        let check_usage = |pid: Option<u32>| -> Outcome<()> {
            if let Some(mib) = self.control_mib {
                let used =
                    control_usage(&results, &log_path).map_err(|e| failed("control usage", &e))?;
                if let Some(meter) = &self.meter {
                    let mut r = meter.lock().unwrap();
                    r.control_sampled_peak_bytes = r.control_sampled_peak_bytes.max(Some(used));
                    r.helper_sampled_peak_rss_bytes = r
                        .helper_sampled_peak_rss_bytes
                        .max(pid.and_then(helper_rss));
                }
                if used > u64::from(mib) * 1024 * 1024 {
                    return Err(control_error(mib));
                }
            }
            Ok(())
        };
        check_usage(None)?;
        if let Some(owner) = &self.owner {
            owner.poll().map_err(|e| failed("owner", &e))?;
        }
        let mut child = command
            .spawn()
            .map_err(|e| failed("cannot start the helper", &e))?;
        let started = Instant::now();
        let deadline = started + self.config.timeout;
        let mut next_check = Instant::now();
        let mut wait = || -> Outcome<_> {
            if let Some(owner) = &self.owner {
                owner.started(child.id()).map_err(|e| failed("owner", &e))?;
            }
            loop {
                if let Some(status) = child.try_wait().map_err(|e| failed("wait", &e))? {
                    return Ok(Some(status));
                }
                if let Some(owner) = &self.owner {
                    owner.poll().map_err(|e| failed("owner", &e))?;
                    if let Some(relay) = &mut forward
                        && !relay
                            .pump(owner.as_ref())
                            .map_err(|e| failed("forward", &e))?
                    {
                        forward = None;
                    }
                }
                if interrupts.as_ref().is_some_and(Interrupts::interrupted) {
                    return Err(Error::Failed(
                        "microVM: terminal session interrupted".into(),
                    ));
                }
                let now = Instant::now();
                if now >= deadline {
                    return Ok(None);
                }
                if now >= next_check {
                    check_usage(Some(child.id()))?;
                    next_check = now + Duration::from_millis(20);
                }
                if let Some(input) = &mut input {
                    input.pump().map_err(|e| failed("boot input", &e))?;
                }
                if let Some(pipes) = &mut pipes {
                    if !pipes.pump().map_err(|e| failed("pipe", &e))? {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        let waited = wait();
        drop(forward);
        if let Some(meter) = &self.meter {
            meter.lock().unwrap().helper_elapsed_ms = Some(started.elapsed().as_millis() as u64);
        }
        let status = match waited {
            Ok(Some(status)) => status,
            failure => {
                let kill = child.kill();
                return Err(stop_helper(
                    child,
                    scratch,
                    kill,
                    failure.err(),
                    self.config.timeout,
                ));
            }
        };
        check_usage(None)?;
        if let Some(mib) = self.control_mib
            && status.signal() == Some(libc::SIGXFSZ)
        {
            return Err(control_error(mib));
        }
        drop(proxy);
        if let Some(pipes) = pipes {
            let exit_code = pipes.exit_code().ok_or_else(|| {
                let log = helper_log(&log_path);
                Error::Failed(format!(
                    "microVM: incomplete pipes ({status}): {}",
                    last_lines(&log, 5)
                ))
            })?;
            return Ok(ExecResult {
                exit_code,
                stdout: Captured::from(String::new()),
                stderr: Captured::from(String::new()),
                refused: Vec::new(),
            });
        }

        // The guest wrote these files, so they are read as untrusted input:
        // through a directory handle that refuses links leading outside it,
        // regular files only, and only up to a fixed size.
        let Some(exit_code) =
            read_result(&results, "exit").and_then(|text| text.trim().parse::<i32>().ok())
        else {
            let log = helper_log(&log_path);
            return Err(Error::Failed(format!(
                "microVM: ended without a result ({status}): {}",
                last_lines(&log, 5)
            )));
        };
        // Validate the entire output grant before handing any workspace to
        // its export handler. Old images and partial transfers fail closed.
        if let Some(grant) = &self.artifacts
            && exit_code == 0
        {
            let received = (|| -> anyhow::Result<()> {
                anyhow::ensure!(
                    status.success() && read_result(&results, "packed").as_deref() == Some("ok\n"),
                    "incomplete artifact transfer"
                );
                let file = open_result(&results, "changes/artifacts.tar")
                    .ok_or_else(|| anyhow::anyhow!("missing artifact archive"))?;
                grant.receive(file)
            })();
            if let Err(error) = received {
                return Ok(ExecResult {
                    exit_code,
                    stdout: capture(&results, "stdout"),
                    stderr: capture(&results, "stderr"),
                    refused: vec![format!("artifacts: {error}")],
                });
            }
        }
        // What the command changed in each workspace goes to the handler
        // of that workspace, which decides what to keep.
        let mut refused = Vec::new();
        for (index, (name, workspace, mount)) in mounts.iter().enumerate() {
            if mount.mode != MountMode::Export {
                continue;
            }
            if self.require_success {
                if exit_code != 0 || !status.success() {
                    refused.push(format!(
                        "{name}: export skipped (guest exit {exit_code}, helper {status})"
                    ));
                    continue;
                }
                if read_result(&results, "packed").as_deref() != Some("ok\n") {
                    refused.push(format!("{name}: guest did not confirm a complete export"));
                    continue;
                }
            }
            let archive = format!("changes/ws{index}.tar");
            let changes = match open_result(&results, &archive).map(if self.require_success {
                Changes::read_complete
            } else {
                Changes::read
            }) {
                Some(Ok(changes)) => changes,
                Some(Err(error)) => {
                    refused.push(format!("{name}: its changes could not be read: {error}"));
                    continue;
                }
                None => {
                    refused.push(format!("{name}: the microVM did not hand over its changes"));
                    continue;
                }
            };
            if changes.is_empty() {
                continue;
            }
            match workspace.export(&changes) {
                Ok(refusals) => {
                    refused.extend(refusals.iter().map(|refusal| format!("{name}: {refusal}")));
                }
                Err(error) => refused.push(format!("{name}: no change was kept: {error}")),
            }
        }
        Ok(ExecResult {
            exit_code,
            stdout: capture(&results, "stdout"),
            stderr: capture(&results, "stderr"),
            refused,
        })
    }
}

// A host can deny SIGKILL. Never block the foreground session indefinitely,
// or remove the guest's backing directories before its helper is reaped.
fn stop_helper(
    mut child: Child,
    scratch: tempfile::TempDir,
    kill: io::Result<()>,
    failure: Option<Error>,
    timeout: Duration,
) -> Error {
    let deadline = Instant::now() + Duration::from_millis(250);
    let timed_out = matches!(&failure, None | Some(Error::TimedOut(_)));
    let mut reason = match failure {
        Some(Error::Failed(message)) | Some(Error::TimedOut(message)) => message,
        Some(error) => error.to_string(),
        None => format!("microVM: timed out after {} seconds", timeout.as_secs_f64()),
    };
    if let Err(e) = &kill {
        reason.push_str(&format!("; cannot kill helper {}: {e}", child.id()));
    }
    let finish = |message: String| {
        if timed_out {
            Error::TimedOut(message)
        } else {
            Error::Failed(message)
        }
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if kill.is_ok() && status.signal() == Some(libc::SIGKILL) && timed_out {
                    return finish(format!(
                        "microVM: killed after {} seconds",
                        timeout.as_secs_f64()
                    ));
                }
                return finish(format!("{reason}; helper {status}"));
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => break,
            Err(e) => {
                reason.push_str(&format!("; cannot reap helper: {e}"));
                break;
            }
        }
    }
    // Withdraw the proxy and restore terminal state when the caller returns.
    // If thread creation fails, leave the private directory in place.
    let pid = child.id();
    let path = scratch.keep();
    let retained = path.clone();
    let reaper = std::thread::Builder::new()
        .name("capos-reaper".into())
        .spawn(move || {
            if child.wait().is_ok() {
                let _ = std::fs::remove_dir_all(path);
            }
        });
    let cleanup = match reaper {
        Ok(_) => "cleanup deferred".into(),
        Err(e) => format!("cannot start reaper, scratch retained: {e}"),
    };
    finish(format!(
        "{reason}; helper {pid} exit unconfirmed, {cleanup}. If the host exits first, remove {retained:?} only after the helper exits"
    ))
}

// Best effort: a short-lived helper can exit before the first sample.
#[cfg(target_os = "linux")]
fn helper_rss(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let rss = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?;
    rss.trim()
        .strip_suffix(" kB")?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}

#[cfg(target_os = "macos")]
fn helper_rss(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::uninit();
    let size = size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: proc_pidinfo writes at most `size` bytes into aligned storage.
    // Read the task info only after the entire structure was returned.
    unsafe {
        let n = libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (n == size).then(|| info.assume_init().pti_resident_size)
    }
}

// The only directory in the protocol is changes/. Bound traversal even
// when a guest creates unexpected entries. Never walk guest-provided links.
fn control_usage(control: &Dir, log: &std::path::Path) -> std::io::Result<u64> {
    let mut total = std::fs::metadata(log)?.len();
    let mut count = 0;
    for root in [true, false] {
        let dir = if root {
            control.try_clone()?
        } else {
            control.open_dir("changes")?
        };
        for entry in dir.entries()? {
            let entry = entry?;
            count += 1;
            if count > 4096 {
                return Err(std::io::Error::other("too many control files"));
            }
            let meta = entry.metadata()?;
            if meta.is_dir() != (root && entry.file_name() == "changes") {
                return Err(std::io::Error::other("unexpected control directory"));
            }
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

fn helper_log(path: &std::path::Path) -> String {
    use std::io::{Seek, SeekFrom};
    let Ok(mut log) = File::open(path) else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let _ = log.seek(SeekFrom::End(-8192));
    let _ = log.take(8192).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A grant name becomes a directory under `/work` and a word in a file that
/// a shell reads, so it is limited to characters that are safe in both.
fn check_name(name: &str) -> Outcome<()> {
    let safe = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if safe {
        Ok(())
    } else {
        Err(Error::Denied(format!(
            "`{name}` cannot be used as a mount name: use letters, digits, `_`, `-` and `.`"
        )))
    }
}

/// A shell line that runs `argv` exactly, whatever characters it holds.
fn command_line(argv: &[String]) -> String {
    let quoted: Vec<String> = argv
        .iter()
        .map(|word| format!("'{}'", word.replace('\'', r"'\''")))
        .collect();
    format!("exec {}\n", quoted.join(" "))
}

/// Opens a file the guest wrote, if it is a plain file.
fn open_result(results: &Dir, name: &str) -> Option<File> {
    if !results.symlink_metadata(name).ok()?.is_file() {
        return None;
    }
    Some(results.open(name).ok()?.into_std())
}

fn capture(results: &Dir, name: &str) -> Captured {
    let mut bytes = Vec::new();
    let read = open_result(results, name)
        .and_then(|file| file.take(MAX_OUTPUT + 1).read_to_end(&mut bytes).ok());
    let truncated = read.is_none() || bytes.len() as u64 > MAX_OUTPUT;
    bytes.truncate(MAX_OUTPUT as usize);
    Captured { bytes, truncated }
}

fn read_result(results: &Dir, name: &str) -> Option<String> {
    let mut bytes = Vec::new();
    open_result(results, name)?
        .take(MAX_OUTPUT)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denied_kill_defers_cleanup_until_the_helper_exits() -> io::Result<()> {
        let scratch = tempfile::tempdir()?;
        let path = scratch.path().to_owned();
        // Keep stdin open until the caller gets control back. The watchdog
        // closes it eventually so a regression cannot hang the test suite.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line || exit 0"])
            .stdin(Stdio::piped())
            .spawn()?;
        let held = child.stdin.take().unwrap();
        let (done, release) = std::sync::mpsc::channel::<()>();
        let watchdog = std::thread::spawn(move || {
            let _ = release.recv_timeout(Duration::from_secs(5));
            drop(held);
        });
        let reason = stop_helper(
            child,
            scratch,
            Err(io::ErrorKind::PermissionDenied.into()),
            None,
            Duration::from_secs(1),
        )
        .to_string();
        assert!(reason.contains("timed out"), "{reason}");
        assert!(reason.contains("cannot kill helper"), "{reason}");
        assert!(!reason.contains("killed after"), "{reason}");
        assert!(reason.contains("cleanup deferred"), "{reason}");
        assert!(reason.contains(path.to_str().unwrap()), "{reason}");
        assert!(path.is_dir());
        done.send(()).unwrap();
        watchdog.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while path.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[test]
    fn command_lines_keep_every_word_intact() {
        let argv = [
            "sh".to_string(),
            "-c".to_string(),
            "echo 'a b' $HOME".to_string(),
        ];
        assert_eq!(
            command_line(&argv),
            "exec 'sh' '-c' 'echo '\\''a b'\\'' $HOME'\n"
        );
    }

    #[test]
    fn mount_names_are_limited_to_safe_characters() {
        for name in ["ws", "my-repo_2", "a.b"] {
            assert!(check_name(name).is_ok(), "{name}");
        }
        for name in ["", "..", ".hidden", "a/b", "a b", "a\nb", "$(x)", "a;b"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
    }
}
