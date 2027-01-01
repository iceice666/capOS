//! The process that becomes a microVM.
//!
//! libkrun takes over the process that starts a VM and exits it with the
//! guest's exit code, so the host runs this in a child process of its own
//! (`capos vm-helper`). Everything the VM can reach is listed here: a
//! read-only root, the control directory, one virtiofs device per granted
//! workspace and, only when asked, vsock ports for local pipes
//! and the host proxy, startup input or a foreground port forward. There is no network device.

use std::ffi::{CString, c_char};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use libloading::{Library, Symbol};

/// The tag libkrun uses for the root file system.
const ROOT_TAG: &str = "/dev/root";
/// The tag `guest/init.sh` mounts on `/ctl`.
pub const CONTROL_TAG: &str = "capos-ctl";
/// stdin, stdout, stderr (window size for a PTY) and exit status.
pub const PIPE_PORTS: [u32; 4] = [1025, 1026, 1027, 1028];
/// One read-only, single-use bootstrap input, only when explicitly provided.
pub const BOOT_INPUT_PORT: u32 = 1029;
pub(crate) const FORWARD_DATA: u32 = 1030;
pub(crate) const FORWARD_WATCH: u32 = 1031;
/// The vsock port `guest/init.sh` forwards the proxy port to.
const PROXY_VSOCK_PORT: u32 = 1024;

// Darwin receives only a generated tag. The original directory stays in the host.
#[cfg(target_os = "macos")]
pub struct HelperMount {
    tag: String,
}

#[cfg(target_os = "macos")]
impl HelperMount {
    pub fn parse(text: &str) -> Result<Self> {
        if !text
            .strip_prefix("ws")
            .is_some_and(|index| !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()))
        {
            bail!("invalid staged workspace tag");
        }
        Ok(Self {
            tag: text.to_owned(),
        })
    }
}

/// An inherited directory descriptor.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperMount {
    pub tag: String,
    pub fd: i32,
    pub read_only: bool,
}

#[cfg(target_os = "linux")]
impl HelperMount {
    /// Parses `tag:fd:ro` or `tag:fd:rw`.
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.split(':').collect();
        let [tag, fd, mode] = parts.as_slice() else {
            bail!("expected tag:fd:ro|rw, found `{text}`");
        };
        Ok(Self {
            tag: tag.to_string(),
            fd: fd
                .parse()
                .with_context(|| format!("bad descriptor in `{text}`"))?,
            read_only: match *mode {
                "ro" => true,
                "rw" => false,
                _ => bail!("expected ro or rw in `{text}`"),
            },
        })
    }

    pub fn format(&self) -> String {
        let mode = if self.read_only { "ro" } else { "rw" };
        format!("{}:{}:{mode}", self.tag, self.fd)
    }
}

type AddVirtiofs = unsafe extern "C" fn(u32, *const c_char, *const c_char, u64, bool) -> i32;

/// Cap growth of any one file opened by the helper, including virtiofs
/// writes, between aggregate usage checks by the parent process.
pub fn limit_files(mib: u32) -> Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: both calls receive a valid rlimit and only affect this child.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        limit.rlim_cur = limit.rlim_cur.min(u64::from(mib) * 1024 * 1024);
        if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

/// Configures the VM and enters it. Returns only if the VM did not start.
pub fn enter(
    libkrun: &Path,
    rootfs: &Path,
    control: &Path,
    cpus: u8,
    ram_mib: u32,
    mounts: &[HelperMount],
    proxy_socket: Option<&Path>,
) -> Result<()> {
    // On Darwin, libkrun 1.19 can hang activating virtiofs when given
    // the result symlink from nix build instead of the store directory.
    #[cfg(target_os = "macos")]
    let rootfs = rootfs
        .canonicalize()
        .context("cannot resolve guest rootfs")?;
    #[cfg(target_os = "macos")]
    let rootfs = rootfs.as_path();

    let check = |what: &str, code: i32| {
        if code < 0 {
            Err(anyhow!("libkrun: {what} failed with {code}"))
        } else {
            Ok(code)
        }
    };
    let path = |path: &Path| CString::new(path.as_os_str().as_bytes()).context("path has a NUL");
    let text = |text: &str| CString::new(text).context("text has a NUL");

    // SAFETY: loading libkrun runs its initialisers; it is the library this
    // process exists to run. Each symbol is declared with the signature in
    // libkrun.h of libkrun 1.19, and every pointer passed is a NUL-terminated
    // string or a NULL-terminated array that outlives the call.
    unsafe {
        let library = Library::new(libkrun)
            .with_context(|| format!("cannot load libkrun from {}", libkrun.display()))?;

        let set_log_level: Symbol<unsafe extern "C" fn(u32) -> i32> =
            library.get(b"krun_set_log_level\0")?;
        let create_ctx: Symbol<unsafe extern "C" fn() -> i32> =
            library.get(b"krun_create_ctx\0")?;
        let set_vm_config: Symbol<unsafe extern "C" fn(u32, u8, u32) -> i32> =
            library.get(b"krun_set_vm_config\0")?;
        let disable_implicit_vsock: Symbol<unsafe extern "C" fn(u32) -> i32> =
            library.get(b"krun_disable_implicit_vsock\0")?;
        let add_virtiofs: Symbol<AddVirtiofs> = library.get(b"krun_add_virtiofs3\0")?;
        let set_workdir: Symbol<unsafe extern "C" fn(u32, *const c_char) -> i32> =
            library.get(b"krun_set_workdir\0")?;
        let set_exec: Symbol<
            unsafe extern "C" fn(
                u32,
                *const c_char,
                *const *const c_char,
                *const *const c_char,
            ) -> i32,
        > = library.get(b"krun_set_exec\0")?;
        let start_enter: Symbol<unsafe extern "C" fn(u32) -> i32> =
            library.get(b"krun_start_enter\0")?;

        check("set_log_level", set_log_level(1))?;
        let ctx = check("create_ctx", create_ctx())? as u32;
        check("set_vm_config", set_vm_config(ctx, cpus, ram_mib))?;
        // The implicit vsock device carries transparent socket
        // impersonation, which would give the guest the host's network.
        check("disable_implicit_vsock", disable_implicit_vsock(ctx))?;
        let pipe = control.join("pipe").is_file();
        let input = control.with_file_name(BOOT_INPUT_PORT.to_string());
        let has_input = input.try_exists()?;
        if pipe || proxy_socket.is_some() || has_input {
            // No impersonation. Map only the explicitly selected local sockets.
            let add_vsock: Symbol<unsafe extern "C" fn(u32, u32) -> i32> =
                library.get(b"krun_add_vsock\0")?;
            let add_vsock_port: Symbol<unsafe extern "C" fn(u32, u32, *const c_char) -> i32> =
                library.get(b"krun_add_vsock_port\0")?;
            check("add_vsock", add_vsock(ctx, 0))?;
            let connect = |port, socket: &Path| -> Result<()> {
                let socket_c = path(socket)?;
                check(
                    "add_vsock_port",
                    add_vsock_port(ctx, port, socket_c.as_ptr()),
                )?;
                Ok(())
            };
            if pipe {
                for port in PIPE_PORTS {
                    connect(port, &control.with_file_name(port.to_string()))?;
                }
            }
            if pipe && control.join("forward-port").is_file() {
                for port in [FORWARD_DATA, FORWARD_WATCH] {
                    connect(port, &control.with_file_name(port.to_string()))?;
                }
            }
            if has_input {
                connect(BOOT_INPUT_PORT, &input)?;
            }
            if let Some(socket) = proxy_socket {
                connect(PROXY_VSOCK_PORT, socket)?;
            }
        }

        let share = |tag: &str, host: &Path, read_only: bool| -> Result<()> {
            let tag_c = text(tag)?;
            let host_c = path(host)?;
            check(
                "add_virtiofs",
                add_virtiofs(ctx, tag_c.as_ptr(), host_c.as_ptr(), 0, read_only),
            )?;
            Ok(())
        };
        share(ROOT_TAG, rootfs, true)?;
        share(CONTROL_TAG, control, pipe)?;
        for mount in mounts {
            #[cfg(target_os = "macos")]
            share(&mount.tag, &control.with_file_name(&mount.tag), true)?;
            #[cfg(target_os = "linux")]
            {
                // The descriptor was opened by the handler and inherited. Going
                // through it reaches the directory the handler holds, whatever
                // has happened to its path since.
                let through_fd = format!("/proc/self/fd/{}/.", mount.fd);
                share(&mount.tag, Path::new(&through_fd), mount.read_only)?;
            }
        }

        let root_dir = text("/")?;
        check("set_workdir", set_workdir(ctx, root_dir.as_ptr()))?;

        let shell = text("/bin/sh")?;
        let init = text("/capos-init")?;
        let argv = [init.as_ptr(), ptr::null()];
        let environment = [
            text("PATH=/bin")?,
            text("HOME=/root")?,
            // The guest runs as root on files owned by the host user.
            text("GIT_CONFIG_COUNT=1")?,
            text("GIT_CONFIG_KEY_0=safe.directory")?,
            text("GIT_CONFIG_VALUE_0=*")?,
        ];
        let mut envp: Vec<*const c_char> = environment.iter().map(|v| v.as_ptr()).collect();
        envp.push(ptr::null());
        check(
            "set_exec",
            set_exec(ctx, shell.as_ptr(), argv.as_ptr(), envp.as_ptr()),
        )?;

        let code = start_enter(ctx);
        bail!("libkrun: the VM did not start (code {code})")
    }
}
