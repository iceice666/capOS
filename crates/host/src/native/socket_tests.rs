//! A client can request tests, never approve them. Each approval covers one
//! frozen copy of the current agent workspace, not future edits or commands.
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use capos::handlers::review::shown_name;
use capos::handlers::vm::WorkspaceCopy;
use serde_json::json;

use super::{Sandbox, parameter, staging_root, test_runner};
use crate::changeset::Approval;
use crate::codex::tools::DevTools;
use crate::profile::Profile;

#[derive(Clone)]
pub(crate) struct SocketTests {
    pub agent: &'static str,
    pub config: Option<PathBuf>,
    pub approval: Approval,
    pub tools: DevTools,
    pub check: bool,
}

pub(crate) struct Broker {
    cli: PathBuf,
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Broker {
    pub(crate) fn start(
        tests: &SocketTests,
        sandbox: &mut Sandbox<'_>,
        root: &Path,
    ) -> Result<Self> {
        let cli = std::env::current_exe()?.canonicalize()?;
        let socket = root.join("tests.sock");
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        // Pin before the agent starts. Never re-open a guest-supplied path.
        let work = std::fs::File::open(root.join("scratch/work"))?.into();
        sandbox.policy.push_str(&tests.tools.bridge_libraries()?);
        parameter(&mut sandbox.cmd, "TEST_MCP", &cli)?;
        parameter(&mut sandbox.cmd, "TEST_SOCKET", &socket)?;
        sandbox.policy.push_str(
            r#"
(allow file-read* file-map-executable process-exec (literal (param "TEST_MCP")))
(allow network-outbound (remote unix-socket (literal (param "TEST_SOCKET"))))
"#,
        );
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        let tests = tests.clone();
        let worker = thread::Builder::new()
            .name("socket-tests".into())
            .spawn(move || {
                let mut retry_after = Instant::now();
                while !cancelled.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let result = read_args(&mut stream).and_then(|args| {
                                ensure!(
                                    Instant::now() >= retry_after,
                                    "socket test recently denied"
                                );
                                tests.request(&work, &args, &cancelled, |message| {
                                    let allowed = confirm(message, &stream, &cancelled);
                                    if !matches!(allowed, Ok(true)) {
                                        retry_after = Instant::now() + Duration::from_secs(60);
                                    }
                                    allowed
                                })
                            });
                            let (output, error) = match result {
                                Ok(text) => (text, false),
                                Err(err) => (format!("{err:#}"), true),
                            };
                            let mut response = json!({"output":output,"error":error}).to_string();
                            if response.len() >= 1024 * 1024 {
                                response = json!({"output":"test output too large","error":true})
                                    .to_string();
                            }
                            let _ = stream
                                .set_write_timeout(Some(Duration::from_secs(1)))
                                .and_then(|()| writeln!(stream, "{response}"));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(40));
                        }
                        Err(_) => break,
                    }
                }
            })?;
        Ok(Self {
            cli,
            socket,
            stop,
            worker: Some(worker),
        })
    }

    // Let this one tool ask the broker in both exec and TUI mode. Only the
    // separate host dialog can authorize execution of the requested tests.
    pub(crate) fn codex(&self) -> Result<String> {
        let command = self.cli.to_str().context("expected UTF-8 executable")?;
        let socket = self.socket.to_str().context("expected UTF-8 socket path")?;
        Ok(format!(
            "\n[mcp_servers.capos]\ncommand = {}\nargs = [\"test-mcp\", {}]\ntool_timeout_sec = 410\nrequired = true\ntools.cargo_test.approval_mode = \"approve\"\n",
            toml::Value::String(command.into()),
            toml::Value::String(socket.into())
        ))
    }

    pub(crate) fn claude(&self) -> String {
        json!({"mcpServers":{"capos":{"command":self.cli, "args":["test-mcp", self.socket]}}})
            .to_string()
    }
}

fn read_args(stream: &mut UnixStream) -> Result<Vec<String>> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut bytes = [0; 4096];
    let mut end = 0;
    loop {
        stream.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        let n = stream.read(&mut bytes[end..])?;
        ensure!(n > 0, "incomplete or oversized test request");
        end += n;
        if bytes[..end].contains(&b'\n') {
            ensure!(bytes[end - 1] == b'\n', "invalid test request");
            return Ok(serde_json::from_slice(&bytes[..end])?);
        }
    }
}

// Keep the exact argv small enough for the approval dialog. Do not accept
// Cargo configuration, other manifests, toolchain overrides or shell text.
fn validate(args: &[String]) -> Result<()> {
    ensure!(
        args.len() <= 20 && args.join(" ").len() <= 240,
        "test arguments too long"
    );
    let name = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    };
    let mut filter = false;
    let mut harness = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if harness {
            ensure!(
                matches!(arg.as_str(), "--nocapture" | "--exact" | "--test-threads=1"),
                "unsupported test harness option"
            );
            continue;
        }
        match arg.as_str() {
            "--" => harness = true,
            "--lib" => (),
            "-p" | "--package" | "--bin" | "--test" => {
                ensure!(
                    iter.next().is_some_and(|s| name(s)),
                    "expected package or target name"
                );
            }
            value if !filter && value.split("::").all(name) => filter = true,
            _ => bail!("unsupported cargo test argument"),
        }
    }
    Ok(())
}

impl SocketTests {
    fn recheck(&self) -> Result<()> {
        let profile = Profile::load(self.config.clone(), self.approval.project.clone())?;
        ensure!(
            profile.approval()? == self.approval.token,
            "project approval changed"
        );
        Ok(())
    }

    fn request(
        &self,
        source: &OwnedFd,
        args: &[String],
        stop: &AtomicBool,
        ask: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<String> {
        validate(args)?;
        ensure!(!self.check, "socket tests disabled during --check");
        self.recheck()?;
        let root = staging_root()?;
        let work = root.path().join("work");
        WorkspaceCopy::codex()
            .stage(source, &work)
            .context("cannot snapshot sandbox project")?;
        let message = format!(
            "{} ({}) requests one run of project code, including build scripts, for up to 300 seconds.\n\nProject: {}\nCommand: cargo test --offline --locked {}\n\nAllow private Unix sockets and local TCP. Code can reach other services on this Mac and may listen on all interfaces. Detached processes may survive cleanup. The model may receive test output. Only allow trusted code.",
            self.agent,
            self.approval.name,
            shown_name(&self.approval.project.to_string_lossy()),
            args.join(" ")
        );
        ensure!(
            !stop.load(Ordering::Acquire) && ask(&message)?,
            "socket test not approved"
        );
        self.recheck()?;
        ensure!(!stop.load(Ordering::Acquire), "session ended");
        test_runner::run(&self.tools, &work, args, stop)
    }
}

// Only a host dialog can answer. Arguments are data, never AppleScript source.
// Return, Esc, timeout, disconnect and an unavailable GUI all fail closed.
const DIALOG: &str = r#"on run argv
    set reply to display dialog (item 1 of argv) with title "capOS — local socket request" buttons {"Deny", "Allow Once"} default button "Deny" cancel button "Deny" giving up after 60
    if (gave up of reply) or (button returned of reply is not "Allow Once") then return "denied"
    return "approved-once"
end run"#;

fn confirm(message: &str, stream: &UnixStream, stop: &AtomicBool) -> Result<bool> {
    let mut dialog = Command::new("/usr/bin/osascript")
        .env_clear()
        .current_dir("/")
        .args(["-e", DIALOG, message])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot display approval dialog")?;
    let deadline = Instant::now() + Duration::from_secs(65);
    loop {
        let mut fd = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: fd is live for the duration of this non-blocking poll.
        if stop.load(Ordering::Acquire)
            || Instant::now() >= deadline
            || unsafe { libc::poll(&mut fd, 1, 0) } != 0
        {
            let _ = dialog.kill();
            let _ = dialog.wait();
            return Ok(false);
        }
        if let Some(status) = dialog.try_wait()? {
            let mut answer = String::new();
            dialog
                .stdout
                .take()
                .context("missing approval result")?
                .take(32)
                .read_to_string(&mut answer)?;
            return Ok(status.success() && answer.trim() == "approved-once");
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn accepts_only_test_selectors_and_simple_harness_flags() {
        for line in [
            "",
            "-p capos --test sandbox",
            "--lib net::tests::socket -- --exact --nocapture",
            "--package capos --bin capos -- --test-threads=1",
        ] {
            validate(&args(line)).unwrap();
        }
        for line in [
            "--config foo",
            "--manifest-path /tmp/Cargo.toml",
            "--bin ../x",
            "+nightly",
            "-p --test",
            "--lib ; bash",
            "test -- --ignored",
            "-- --format=json",
            "--target-dir /",
            "--test",
            "a b",
            "--test --",
            "a\x1b",
        ] {
            assert!(validate(&args(line)).is_err(), "{line}");
        }
        assert!(validate(&["a".repeat(241)]).is_err());
        assert!(validate(&["bad\nname".into()]).is_err());
    }

    #[test]
    fn broker_rejects_partial_and_oversized_frames() {
        for data in [b"[]".to_vec(), b"[1]\n".to_vec(), vec![b' '; 4097]] {
            let (mut guest, mut host) = UnixStream::pair().unwrap();
            guest.write_all(&data).unwrap();
            drop(guest);
            assert!(read_args(&mut host).is_err());
        }
    }

    #[test]
    #[ignore = "requires CAPOS_CODEX_TOOLS and macOS Seatbelt"]
    fn approval_is_for_one_snapshot_and_rechecked_after_the_dialog() -> Result<()> {
        let root = staging_root()?;
        let private = root.path().join("private");
        let project = root.path().join("project");
        let work = root.path().join("copy");
        for path in [&private, &project, &work] {
            fs::DirBuilder::new().mode(0o700).create(path)?;
        }
        let bundle = fs::canonicalize(std::env::var("CAPOS_CODEX_TOOLS")?)?;
        fs::write(project.join("capos.toml"), "codex=['review']")?;
        fs::write(
            private.join("catalog.toml"),
            format!(
                "[codex.review]\ncommand='codex'\nbinary='/bin/sh'\nsubscription=false\nreview=false\ntty=false\nsocket_tests=true\n[codex.review.tools]\nbundle={bundle:?}"
            ),
        )?;
        let config = Some(private);
        let profile = Profile::load(config.clone(), project.clone())?;
        let _ = profile.approve(profile.fingerprint())?;
        let (preset, approval) = profile.codex("review", None)?;
        let tests = SocketTests {
            agent: "Codex",
            approval,
            config: config.clone(),
            tools: preset.tools.unwrap(),
            check: false,
        };
        let source = fs::File::open(&work)?.into();
        fs::write(
            work.join("Cargo.toml"),
            "[package]\nname='check'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'",
        )?;
        fs::write(
            work.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = 'check'\nversion = '0.1.0'\n",
        )?;
        fs::write(work.join("lib.rs"), "#[test] fn snapshot() {}")?;
        let stop = AtomicBool::new(false);
        let result = tests.request(&source, &args("--lib"), &stop, |message| {
            assert!(message.contains("cargo test --offline --locked --lib"));
            fs::write(work.join("lib.rs"), "compile_error!(\"late edit\");")?;
            Ok(true)
        })?;
        assert!(result.contains("1 passed"));
        let denial = tests
            .request(&source, &[], &stop, |_| Ok(false))
            .unwrap_err();
        assert!(denial.to_string().contains("not approved"));
        let revoked = tests
            .request(&source, &[], &stop, |_| {
                let _ = crate::profile::revoke(config, project)?;
                Ok(true)
            })
            .unwrap_err();
        assert!(revoked.to_string().contains("not approved"));
        assert!(
            tests
                .request(&source, &[], &stop, |_| panic!("stale profile"))
                .is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a local Nix tools bundle and vendored project dependencies"]
    fn project_socket_tests() -> Result<()> {
        let root = staging_root()?;
        let work = root.path().join("work");
        let project = fs::File::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))?;
        WorkspaceCopy::codex().stage(&project.into(), &work)?;
        let tools = DevTools {
            bundle: fs::canonicalize(std::env::var("CAPOS_CODEX_TOOLS")?)?,
            vendor: Some(fs::canonicalize(std::env::var("CAPOS_CODEX_VENDOR")?)?),
        };
        let output = test_runner::run(
            &tools,
            &work,
            &args("-p capos --test sandbox --test proxy -- --test-threads=1"),
            &AtomicBool::new(false),
        )?;
        println!("{output}");
        assert_eq!(output.matches("test result: ok").count(), 2);
        Ok(())
    }
}
