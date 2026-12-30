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
//!   those destination handlers. Otherwise it has no channel out at all.
//!
//! The VM runs in a helper process (see [`crate::vm_helper`]) because libkrun
//! takes over the process that starts it.

use std::fs::File;
#[cfg(target_os = "linux")]
use std::io;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cap_std::ambient_authority;
use cap_std::fs::Dir;

use super::changes::Changes;
use super::proxy::Proxy;
use super::{
    Destination, Error, ExecResult, Executor, Handler, HandlerSet, Mount, Outcome, Workspace,
};
#[cfg(target_os = "linux")]
use crate::vm_helper::HelperMount;

#[cfg(target_os = "macos")]
mod stage;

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

pub struct VmExecutor {
    config: VmConfig,
}

impl VmExecutor {
    pub fn new(config: VmConfig) -> Self {
        Self { config }
    }
}

impl Executor for VmExecutor {
    fn describe(&self) -> String {
        "executor (microVM, network only through granted destinations)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        if argv.is_empty() {
            return Err(Error::Denied("there is no command to run".into()));
        }

        // Turn every granted handler into a mount before anything starts, so
        // that a grant this executor cannot honour stops the whole call.
        let mut names: Vec<String> = Vec::with_capacity(grants.len());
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
        let control = scratch.path().join("control");
        std::fs::create_dir(&control).map_err(|e| failed("no control directory", &e))?;
        std::fs::create_dir(control.join("changes"))
            .map_err(|e| failed("no directory for changes", &e))?;

        let mut table = String::new();
        #[cfg(target_os = "linux")]
        let mut shared = Vec::with_capacity(mounts.len());
        for (index, (name, _, mount)) in mounts.iter().enumerate() {
            let tag = format!("ws{index}");
            // `rw` tells the guest to put a layer of its own on top. The
            // directory itself is shared read-only in both cases.
            let mode = if mount.read_only { "ro" } else { "rw" };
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
        std::fs::write(control.join("mounts"), table).map_err(|e| failed("mounts", &e))?;
        std::fs::write(control.join("run.sh"), command_line(argv))
            .map_err(|e| failed("run.sh", &e))?;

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

        let mut child = command
            .spawn()
            .map_err(|e| failed("cannot start the helper", &e))?;
        let deadline = Instant::now() + self.config.timeout;
        let status = loop {
            match child.try_wait().map_err(|e| failed("wait", &e))? {
                Some(status) => break status,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::Failed(format!(
                        "microVM: killed after {} seconds",
                        self.config.timeout.as_secs()
                    )));
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        // The proxy stays up until the VM is gone.
        drop(proxy);

        // The guest wrote these files, so they are read as untrusted input:
        // through a directory handle that refuses links leading outside it,
        // regular files only, and only up to a fixed size.
        let results = Dir::open_ambient_dir(&control, ambient_authority())
            .map_err(|e| failed("control directory", &e))?;
        let Some(exit_code) =
            read_result(&results, "exit").and_then(|text| text.trim().parse::<i32>().ok())
        else {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            return Err(Error::Failed(format!(
                "microVM: ended without a result ({status}): {}",
                last_lines(&log, 5)
            )));
        };
        // What the command changed in each workspace goes to the handler
        // of that workspace, which decides what to keep.
        let mut refused = Vec::new();
        for (index, (name, workspace, mount)) in mounts.iter().enumerate() {
            if mount.read_only {
                continue;
            }
            let archive = format!("changes/ws{index}.tar");
            let changes = match open_result(&results, &archive).map(Changes::read) {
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
            stdout: read_result(&results, "stdout").unwrap_or_default(),
            stderr: read_result(&results, "stderr").unwrap_or_default(),
            refused,
        })
    }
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
