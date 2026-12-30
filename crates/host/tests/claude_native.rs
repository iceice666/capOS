//! Exercise the macOS sandbox and the real local proxy with a disposable CLI.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn check(root: &Path, fixture: &str) -> Command {
    let binary = root.join("fixture-cli");
    fs::write(&binary, format!("#!/bin/sh\nset -eu\n{fixture}\n")).unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let home = root.join("home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(home.join("private"), "host-only\n").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CLAUDE_CODE_OAUTH_TOKEN", "host-only-login")
        .env("ANTHROPIC_API_KEY", "host-only-key")
        .env("ANTHROPIC_AUTH_TOKEN", "host-only-auth")
        .env("PRIVATE_SENTINEL", "host-only-variable")
        .current_dir(root)
        .args(["claude", "--native", "--check", "--binary"])
        .arg(binary);
    cmd
}

const CLIENT: &str = r#"
test -z "${PRIVATE_SENTINEL:-}${ANTHROPIC_API_KEY:-}${ANTHROPIC_AUTH_TOKEN:-}"
test -n "$CLAUDE_CODE_OAUTH_TOKEN"
test "$CLAUDE_CODE_OAUTH_TOKEN" != host-only-login
test ! -e "$HOME/private"
test "$1" = --safe-mode
if test -t 0; then
    case " $* " in *" --print "*|*" --no-session-persistence "*) exit 25 ;; esac
else
    case " $* " in *" --print "*) ;; *) exit 25 ;; esac
fi
api=https://api.anthropic.com
proxy() {
    /usr/bin/curl -q -sS --max-time 5 --http1.1 --proxy "$HTTPS_PROXY" --noproxy '' \
        --cacert "$SSL_CERT_FILE" --resolve api.anthropic.com:443:127.0.0.1 \
        -H 'anthropic-version: 2023-06-01' -H 'anthropic-beta: oauth-2025-04-20' \
        -H "Authorization: Bearer $CLAUDE_CODE_OAUTH_TOKEN" -H 'content-type: application/json' \
        -d '{"model":"claude","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}' "$@"
}
"#;

#[test]
fn native_check_allows_only_proxied_messages_and_discards_project_edits() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("notes"), "original\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let script = r#"
while test "$#" -gt 2; do shift; done
fixture=$1
test "$2" = 'a $(exit 7) "prompt"'
IFS= read -r line < notes
test "$line" = original
echo scratch > notes
echo created > new-file
if (IFS= read -r secret < "$fixture/home/private") 2>/dev/null; then exit 30; fi
if (echo changed > "$fixture/project/notes") 2>/dev/null; then exit 31; fi

# A separate loopback listener records attempts that bypass the proxy.
if /usr/bin/curl -q -s --max-time 2 --noproxy '*' http://@LOCAL@/; then exit 32; fi
for path in /v1/messages/count_tokens /v1/messages/ /v1/messages?extra=true /api/event_logging/batch; do
    test "$(proxy -o /dev/null -w '%{http_code}' "$api$path")" = 403
done
test "$(proxy -o /dev/null -w '%{http_connect}' https://telemetry.invalid/ || :)" = 403
test "$(proxy -o /dev/null -w '%{http_connect}' "$api:8443/v1/messages" || :)" = 403
proxy -f "$api/v1/messages"
"#;
    let script = script.replace("@LOCAL@", &listener.local_addr().unwrap().to_string());
    let output = check(root.path(), &format!("{CLIENT}\n{script}"))
        .args(["--timeout", "20", "--max-requests", "1", "--project"])
        .arg(&project)
        .arg("--")
        .arg(root.path())
        .arg(r#"a $(exit 7) "prompt""#)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("host-only"));
    assert_eq!(
        fs::read_to_string(project.join("notes")).unwrap(),
        "original\n"
    );
    assert!(!project.join("new-file").exists());
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn native_excludes_exact_names_before_counting_project_entries_and_bytes() {
    use std::os::unix::process::CommandExt;

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(project.join("src/target")).unwrap();
    fs::write(project.join(".env"), "private").unwrap();
    fs::write(project.join("src/.env"), "private").unwrap();
    fs::write(project.join(".env.example"), "public").unwrap();
    fs::write(project.join("src/targeted"), "public").unwrap();
    // Only the logical length exceeds the default 2 GiB budget.
    fs::File::create(project.join("src/target/artifact"))
        .unwrap()
        .set_len((2_u64 << 30) + 1)
        .unwrap();
    let script = r#"
test ! -e src/target
test ! -e .env
test ! -e src/.env
test -f .env.example
test -f src/targeted
proxy -f "$api/v1/messages"
"#;
    let run = |args: &[&str]| {
        let mut cmd = check(root.path(), &format!("{CLIENT}\n{script}"));
        cmd.arg("--project").arg(&project).args(args);
        // Limit writes to a single file in this child in case staging ever
        // regresses to copying the sparse file before checking its size.
        // SAFETY: the pre-exec callback only calls setrlimit on a local value.
        unsafe {
            cmd.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: 4 * 1024 * 1024,
                    rlim_max: 4 * 1024 * 1024,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.output().unwrap()
    };
    let rejected = run(&[]);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("--project-mib"),
        "{rejected:?}"
    );
    let accepted = run(&[
        "--exclude",
        "target",
        "--exclude",
        ".env",
        "--project-mib",
        "1",
        "--project-entries",
        "3",
    ]);
    assert!(accepted.status.success(), "{accepted:?}");
    assert!(String::from_utf8_lossy(&accepted.stdout).contains("capos-inference-ok"));
}

#[test]
fn native_gitignore_is_opt_in_and_filters_before_the_snapshot_budget() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    for dir in [".git", "src", "build"] {
        fs::create_dir_all(project.join(dir)).unwrap();
    }
    fs::write(project.join(".gitignore"), "build/\n*.log\n").unwrap();
    fs::write(project.join("src/.gitignore"), "!keep.log\n!manual.log\n").unwrap();
    for name in [
        ".git/config",
        "src/.git",
        "src/debug.log",
        "src/keep.log",
        "src/manual.log",
    ] {
        fs::write(project.join(name), "fixture").unwrap();
    }
    fs::File::create(project.join("build/output"))
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    let run = |args: &[&str], checks: &str| {
        let script = format!("{CLIENT}\n{checks}\nproxy -f \"$api/v1/messages\"");
        let output = check(root.path(), &script)
            .arg("--project")
            .arg(&project)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
    };
    run(
        &[],
        r#"
        test -f .git/config
        test -f src/.git
        test -f build/output
        test -f src/debug.log
        test -f src/manual.log
    "#,
    );
    run(
        &[
            "--exclude-gitignore",
            "--exclude",
            "manual.log",
            "--project-mib",
            "1",
            "--project-entries",
            "4",
        ],
        r#"
        test ! -e .git
        test ! -e src/.git
        test ! -e build
        test ! -e src/debug.log
        test -f src/keep.log
        test ! -e src/manual.log
        "#,
    );
}

#[test]
fn native_project_budgets_apply_to_the_whole_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    for name in ["first", "second"] {
        fs::File::create(project.join(name))
            .unwrap()
            .set_len(600 * 1024)
            .unwrap();
    }
    let run = |mib: &str, entries: &str| {
        check(
            root.path(),
            &format!("{CLIENT}\nproxy -f \"$api/v1/messages\""),
        )
        .arg("--project")
        .arg(&project)
        .args(["--project-mib", mib, "--project-entries", entries])
        .output()
        .unwrap()
    };
    for (mib, entries, option) in [("1", "2", "--project-mib"), ("2", "1", "--project-entries")] {
        let output = run(mib, entries);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(option),
            "{output:?}"
        );
    }
    let output = run("2", "2");
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn native_project_options_require_a_project_positive_budgets_and_literal_names() {
    let root = tempfile::tempdir().unwrap();
    let vm = Command::new(env!("CARGO_BIN_EXE_capos"))
        .env_clear()
        .current_dir(root.path())
        .args(["claude", "--check", "--project", ".", "--exclude-gitignore"])
        .output()
        .unwrap();
    assert_eq!(vm.status.code(), Some(2), "{vm:?}");
    assert!(
        String::from_utf8_lossy(&vm.stderr).contains("--native"),
        "{vm:?}"
    );

    for (args, diagnostic) in [
        (&["--exclude-gitignore"][..], "--project"),
        (&["--exclude", "target"], "--project"),
        (&["--project-mib", "1"], "--project"),
        (&["--project-entries", "1"], "--project"),
        (&["--project", ".", "--exclude", "dir/file"], "--exclude"),
        (&["--project", ".", "--exclude", "*.env"], "--exclude"),
        (&["--project", ".", "--project-mib", "0"], "--project-mib"),
        (
            &["--project", ".", "--project-entries", "0"],
            "--project-entries",
        ),
    ] {
        let output = check(root.path(), "echo started")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{args:?}: {output:?}"
        );
    }
}

#[test]
fn native_subscription_check_pipes_input_and_returns_the_synthetic_reply() {
    let root = tempfile::tempdir().unwrap();
    let script = r#"
IFS= read -r prompt
test "$prompt" = "prompt from stdin"
proxy -f "$api/v1/messages?beta=true"
"#;
    let mut child = check(root.path(), &format!("{CLIENT}\n{script}"))
        .args(["--subscription", "--pipe", "--timeout", "10"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"prompt from stdin\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
}

#[test]
fn native_check_requires_an_inference_request_and_enforces_the_deadline() {
    let root = tempfile::tempdir().unwrap();
    let output = check(root.path(), "exit 0")
        .arg("--subscription")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no valid Messages"),
        "{output:?}"
    );

    let started = Instant::now();
    let output = check(root.path(), "exec /bin/sleep 20")
        .args(["--timeout", "1"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() < Duration::from_secs(10), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("timeout")
            || stderr.contains("timed out")
            || stderr.contains("killed after"),
        "{output:?}"
    );
}

#[test]
fn native_rejects_vm_only_options_before_running_the_cli() {
    let root = tempfile::tempdir().unwrap();
    for (option, value) in [
        ("--review", "."),
        ("--cpus", "1"),
        ("--ram-mib", "512"),
        ("--control-mib", "1"),
    ] {
        let output = check(root.path(), "echo started")
            .args([option, value])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{option}: {output:?}");
        assert!(output.stdout.is_empty(), "{option}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(option),
            "{option}: {output:?}"
        );
    }
}

#[test]
fn native_tty_requires_a_terminal_and_conflicts_with_pipe() {
    let root = tempfile::tempdir().unwrap();
    for (args, diagnostic) in [
        (&["--tty"][..], "terminal"),
        (&["--tty", "--pipe"], "--pipe"),
    ] {
        let output = check(root.path(), "echo started")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(diagnostic),
            "{args:?}: {output:?}"
        );
    }
}

mod tty {
    use super::*;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};

    fn attributes(slave: &File) -> libc::termios {
        // SAFETY: tcgetattr fills a local termios for our open descriptor.
        unsafe {
            let mut attrs = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut attrs), 0);
            attrs
        }
    }

    // Give capOS an outer PTY so that the test exercises both sides of the relay.
    fn session(fixture: &str, timeout: &str, keys: &[u8], code: i32) -> String {
        let root = tempfile::tempdir().unwrap();
        let mut size = libc::winsize {
            ws_row: 31,
            ws_col: 93,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty returns two distinct owned descriptors on success.
        let (mut master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut size
                ),
                0
            );
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        let saved = attributes(&slave);
        let mut child = check(root.path(), fixture)
            .args(["--tty", "--timeout", timeout])
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave.try_clone().unwrap())
            .spawn()
            .unwrap();
        let mut log = Vec::new();
        let mut sent = false;
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if Instant::now() > until {
                let _ = child.kill();
                let _ = child.wait();
                panic!("stalled native CLI: {}", String::from_utf8_lossy(&log));
            }
            let mut fd = libc::pollfd {
                fd: master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll borrows one live descriptor entry.
            if unsafe { libc::poll(&mut fd, 1, 50) } > 0 {
                let mut buf = [0; 1024];
                let n = master.read(&mut buf).unwrap();
                log.extend_from_slice(&buf[..n]);
                if !sent && String::from_utf8_lossy(&log).contains("fixture-ready") {
                    assert_eq!(
                        attributes(&slave).c_lflag & (libc::ISIG | libc::ICANON | libc::ECHO),
                        0
                    );
                    size.ws_row = 25;
                    size.ws_col = 80;
                    // SAFETY: TIOCSWINSZ reads an initialized winsize on our test PTY.
                    assert_eq!(unsafe { libc::ioctl(fd.fd, libc::TIOCSWINSZ, &size) }, 0);
                    master.write_all(keys).unwrap();
                    sent = true;
                }
            } else if child.try_wait().unwrap().is_some() {
                break;
            }
        }
        let status = child.wait().unwrap();
        let log = String::from_utf8_lossy(&log).into_owned();
        assert!(sent, "{log}");
        assert_eq!(status.code(), Some(code), "{log}");
        let restored = attributes(&slave);
        assert_eq!(restored.c_lflag, saved.c_lflag);
        assert_eq!(restored.c_iflag, saved.c_iflag);
        assert_eq!(restored.c_oflag, saved.c_oflag);
        assert_eq!(restored.c_cflag, saved.c_cflag);
        assert_eq!(restored.c_cc, saved.c_cc);
        log
    }

    #[test]
    fn native_tty_relays_raw_keys_resize_and_an_offline_messages_reply() {
        let script = r#"
test -t 0 && test -t 1 && test -t 2 || exit 33
test "$(/bin/stty size)" = "31 93"
/bin/stty raw -echo
echo fixture-ready
IFS= read -r line
test "$line" = "$(printf 'a\003b')"
until test "$(/bin/stty size)" = "25 80"; do /bin/sleep 0.05; done
proxy -f "$api/v1/messages"
"#;
        let log = session(&format!("{CLIENT}\n{script}"), "15", b"a\x03b\n", 0);
        assert!(log.contains("capos-inference-ok"), "{log}");
    }

    #[test]
    fn escape_and_timeout_restore_the_native_terminal() {
        let idle = "echo fixture-ready; exec /bin/sleep 20";
        assert!(session(idle, "15", &[0x1d], 2).contains("interrupted"));
        assert!(session(idle, "2", &[], 2).contains("timed out"));
    }
}

#[test]
fn interrupt_stops_the_native_session_and_removes_private_files() {
    use std::io::{BufRead, BufReader};
    let root = tempfile::tempdir().unwrap();
    let mut child = check(root.path(), "echo \"$TMPDIR\"; exec /bin/sleep 20")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut tmp = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut tmp)
        .unwrap();
    let tmp = Path::new(tmp.trim());
    assert!(tmp.is_absolute() && tmp.is_dir());
    let started = Instant::now();
    // SAFETY: target only the running capos process spawned by this test.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("interrupted"),
        "{output:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!tmp.exists());
}
