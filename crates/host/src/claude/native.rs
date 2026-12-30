//! Run a trusted host CLI using macOS Seatbelt and the same audited Messages
//! destination as the VM. Only the live client gets access to Keychain.
use std::env;
use std::fs::{self, Permissions};
use std::io::IsTerminal;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use capos::handlers::fs::{DirWorkspace, ReadOnly};
use capos::handlers::net::ClaudeInference;
use capos::handlers::proxy::Proxy;
use capos::handlers::vm::{Interrupts, WorkspaceCopy};
use capos::handlers::{Error, ExecResult, Executor, Handler, HandlerSet, MountMode, Outcome};

use super::{Options, execute_vm};

mod tty;

// Nix packages often use a shell wrapper and an executable in separate store paths.
const NIX: &str = r#"
(allow file-read* file-map-executable process-exec (subpath "/nix/store"))
"#;

// Offline checks can also run shell fixtures with system tools.
const CHECK: &str = r#"
(allow process-exec (literal "/bin/sh") (literal "/bin/bash")
    (literal "/usr/bin/curl") (literal "/bin/sleep"))
"#;

const KEYCHAIN: &str = r#"
(allow process-exec (literal "/usr/bin/security"))
(allow mach-lookup (global-name "com.apple.SecurityServer"))
(allow file-read* (literal (param "KEYCHAIN")))
"#;

// /dev/tty refers to the child's controlling terminal in its new session.
const TTY: &str = r#"
(allow file-read* file-write-data file-ioctl (literal "/dev/tty") (literal (param "PTY")))
"#;

struct Native<'a> {
    interrupts: &'a Interrupts,
    project_copy: WorkspaceCopy,
    binary: PathBuf,
    root: tempfile::TempDir,
    check: bool,
    pipe: bool,
    tty: bool,
    timeout: Duration,
}

fn executable(path: Option<PathBuf>) -> Result<PathBuf> {
    let path = match path {
        Some(path) => path,
        None => env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("claude"))
            .find(|p| {
                p.is_file()
                    && p.metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
            })
            .context("cannot find macOS claude on PATH. Pass --binary with a trusted executable")?,
    };
    let path = path
        .canonicalize()
        .context("cannot resolve native Claude Code binary")?;
    ensure!(path.is_file(), "expected a regular CLI file");
    Ok(path)
}

pub(super) fn run(
    options: Options,
    route: Arc<ClaudeInference>,
    args: &[String],
) -> Result<ExitCode> {
    ensure!(
        !options.streams.pipe || !std::io::stdin().is_terminal(),
        "--pipe requires non-terminal stdin"
    );
    ensure!(
        !options.streams.tty || (std::io::stdin().is_terminal() && std::io::stdout().is_terminal()),
        "--tty requires a terminal on stdin and stdout"
    );
    let interrupts = Interrupts::install()?;
    let mut project_copy = WorkspaceCopy {
        exclude: options.exclude.into_iter().map(Into::into).collect(),
        exclude_gitignore: options.exclude_gitignore,
        ..WorkspaceCopy::default()
    };
    if let Some(mib) = options.project_mib {
        project_copy.max_bytes = u64::from(mib) * 1024 * 1024;
    }
    if let Some(entries) = options.project_entries {
        project_copy.max_entries = entries as usize;
    }
    let native = Native {
        interrupts: &interrupts,
        project_copy,
        binary: executable(options.binary)?,
        root: tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/private/tmp")?,
        pipe: options.streams.pipe,
        tty: options.streams.tty,
        check: options.check,
        timeout: Duration::from_secs(options.limits.timeout.unwrap_or(600)),
    };
    let mut grants = vec![("inference".into(), Handler::Destination(route))];
    if let Some(path) = options.project {
        let path = path.canonicalize().context("cannot open Claude project")?;
        ensure!(
            !native.root.path().starts_with(&path),
            "the project contains the private staging directory"
        );
        let workspace = ReadOnly::scratch(Arc::new(DirWorkspace::open(&path)?));
        grants.push(("project".into(), Handler::Workspace(workspace)));
    }
    if !native.check {
        eprintln!("capos: native macOS CLI has Keychain access. Only run a trusted binary.");
    }
    execute_vm(&native, args, grants)
}

impl Executor for Native<'_> {
    fn describe(&self) -> String {
        "native Claude Code (macOS Seatbelt)".into()
    }

    fn exec(&self, argv: &[String], grants: HandlerSet) -> Outcome<ExecResult> {
        let exit_code = self
            .launch(argv, grants)
            .map_err(|e| Error::Failed(format!("{e:#}")))?;
        Ok(ExecResult {
            exit_code,
            stdout: String::new(),
            stderr: String::new(),
            refused: Vec::new(),
        })
    }
}

fn parameter(cmd: &mut Command, name: &str, path: &Path) -> Result<()> {
    cmd.arg("-D").arg(format!(
        "{name}={}",
        path.to_str().context("expected UTF-8 path")?
    ));
    Ok(())
}

impl Native<'_> {
    fn launch(&self, argv: &[String], grants: HandlerSet) -> Result<i32> {
        let root = self.root.path();
        let scratch = root.join("scratch");
        let work = scratch.join("work");
        let tmp = scratch.join("tmp");
        fs::create_dir(&scratch)?;
        fs::create_dir(&tmp)?;
        let [(name, Handler::Destination(destination)), rest @ ..] = &grants[..] else {
            bail!("missing inference destination");
        };
        ensure!(name == "inference", "unexpected destination");
        let tools = match rest {
            [] => {
                fs::create_dir(&work)?;
                ""
            }
            [(name, Handler::Workspace(project))] if name == "project" => {
                let mount = project.mount()?;
                ensure!(
                    mount.mode == MountMode::Scratch,
                    "expected disposable project"
                );
                self.project_copy.stage(&mount.dir, &work).with_context(|| {
                    format!(
                        "cannot copy project with --project-mib {} and --project-entries {} (try --exclude-gitignore or --exclude NAME)",
                        self.project_copy.max_bytes / (1024 * 1024),
                        self.project_copy.max_entries
                    )
                })?;
                "Read,Glob,Grep"
            }
            _ => bail!("unexpected native grant"),
        };
        let proxy = Proxy::start_loopback(vec![destination.clone()]).map_err(|e| anyhow!(e))?;
        let ca = root.join("proxy.pem");
        fs::write(&ca, proxy.authority_pem())?;
        let mut policy = include_str!("native.sb").replace("@PORT@", &proxy.port().to_string());
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.env_clear().current_dir(&work);
        parameter(&mut cmd, "CLI", &self.binary)?;
        parameter(&mut cmd, "SCRATCH", &scratch)?;
        parameter(&mut cmd, "CA", &ca)?;
        if self.binary.starts_with("/nix/store") {
            policy.push_str(NIX);
        }
        if self.check {
            policy.push_str(CHECK);
            let home = scratch.join("home");
            let config = home.join(".claude");
            fs::create_dir_all(&config)?;
            cmd.env("HOME", home)
                .env("CLAUDE_CONFIG_DIR", config)
                .env("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat01-capos-offline");
        } else {
            let home = PathBuf::from(env::var_os("HOME").context("missing HOME")?);
            ensure!(home.is_absolute(), "HOME must be absolute");
            parameter(
                &mut cmd,
                "KEYCHAIN",
                &home.join("Library/Keychains/login.keychain-db"),
            )?;
            policy.push_str(KEYCHAIN);
            cmd.env("HOME", home)
                .env("USER", env::var_os("USER").context("missing USER")?);
            if let Some(dir) = env::var_os("CLAUDE_CONFIG_DIR") {
                ensure!(
                    Path::new(&dir).is_absolute(),
                    "CLAUDE_CONFIG_DIR must be absolute"
                );
                cmd.env("CLAUDE_CONFIG_DIR", dir);
            }
        }
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            cmd.env(key, proxy.proxy_url());
        }
        for key in ["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "CURL_CA_BUNDLE"] {
            cmd.env(key, &ca);
        }
        let mut terminal = if self.tty {
            let terminal = tty::Terminal::prepare(&mut cmd)?;
            parameter(&mut cmd, "PTY", terminal.slave_path())?;
            policy.push_str(TTY);
            if self.check {
                policy.push_str(
                    "(allow file-read* file-map-executable process-exec (literal \"/bin/stty\"))\n",
                );
            }
            cmd.env("TERM", "xterm-256color").env("IS_DEMO", "1");
            Some(terminal)
        } else {
            cmd.process_group(0);
            if !self.pipe {
                cmd.stdin(Stdio::null());
            }
            None
        };
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("SHELL", "/bin/bash")
            .env("LANG", "en_US.UTF-8")
            .env("TMPDIR", &tmp)
            .env("CLAUDE_CODE_TMPDIR", &tmp)
            .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
            .env("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1")
            .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
            .env("CLAUDE_CODE_ATTRIBUTION_HEADER", "0")
            .env("CLAUDE_CODE_GATEWAY_HINT_HEADERS", "1")
            .env("CLAUDE_CODE_MAX_RETRIES", "0")
            .env("DISABLE_AUTOUPDATER", "1")
            .env("ENABLE_TOOL_SEARCH", "false")
            .arg("-p")
            .arg(policy)
            .arg(&self.binary)
            .args([
                "--safe-mode",
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--tools",
                tools,
                "--disallowedTools=WebSearch,WebFetch",
            ]);
        if !self.tty {
            cmd.arg("--no-session-persistence");
        }
        cmd.args(argv);
        let result = run_child(cmd, terminal.as_mut(), self.timeout, self.interrupts);
        if !matches!(result, Ok(0))
            && let Some(terminal) = &terminal
        {
            terminal.reset_display();
        }
        result
    }
}

// The CLI has no reason to inherit a caller's open files or sockets.
// Mark them before spawning, without closing anything capOS itself uses.
fn isolate_descriptors() -> std::io::Result<()> {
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

fn run_child(
    mut cmd: Command,
    mut terminal: Option<&mut tty::Terminal>,
    timeout: Duration,
    interrupts: &Interrupts,
) -> Result<i32> {
    isolate_descriptors()?;
    ensure!(!interrupts.interrupted(), "native session interrupted");
    let mut child = cmd.spawn().context("cannot start macOS sandbox-exec")?;
    // Release the parent's copies of the slave descriptors before relaying.
    drop(cmd);
    let start = Instant::now();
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
        if start.elapsed() >= timeout {
            break Err(anyhow!("native Claude Code timed out"));
        }
        if let Some(terminal) = &mut terminal {
            if let Err(err) = terminal.pump() {
                break Err(err.into());
            }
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
    #[ignore = "interactive, uses the installed Claude Code and the current macOS Keychain login"]
    fn keychain_tui_reaches_local_messages_only() {
        use clap::Parser;
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("README"), "Offline TUI check").unwrap();
        let cli = crate::Cli::parse_from([
            "capos",
            "claude",
            "--native",
            "--tty",
            "--timeout",
            "45",
            "--exclude-gitignore",
            "--project",
            project.path().to_str().unwrap(),
        ]);
        let crate::Command::Claude(options) = cli.command else {
            unreachable!()
        };
        let route = Arc::new(
            ClaudeInference::check_subscription()
                .with_native_tui()
                .with_request_limit(2),
        );
        assert_eq!(run(options, route.clone(), &[]).unwrap(), ExitCode::SUCCESS);
        assert!(route.checked());
    }

    #[test]
    #[ignore = "uses the installed Claude Code and the current macOS Keychain login"]
    fn keychain_login_reaches_local_messages_only() {
        use clap::Parser;
        let cli = crate::Cli::parse_from(["capos", "claude", "--native", "--timeout", "30"]);
        let crate::Command::Claude(options) = cli.command else {
            unreachable!()
        };
        let route = Arc::new(ClaudeInference::check_subscription().with_request_limit(1));
        let args = ["--print".into(), "Reply with capos-inference-ok".into()];
        assert_eq!(
            run(options, route.clone(), &args).unwrap(),
            ExitCode::SUCCESS
        );
        assert!(route.checked());
    }
}
