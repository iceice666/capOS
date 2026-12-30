//! Exercise private CLI profiles, wrappers and deferred reviews without a live login.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CLIENT: &str = r#"#!/bin/sh
set -eu
test ! -e "$CODEX_HOME/auth.json"
test "$1" = --no-daemon
test "$2" = exec
test "$5" = --model=gpt-5
case "$#" in
    6) test "$6" = 'Reply with capos-inference-ok' ;;
    7) test "$6" = --; test "$7" = '--binary=/bin/sh $(exit 12)' ;;
    *) exit 10 ;;
esac
/usr/bin/grep -Fq 'model_reasoning_effort = "high"' "$CODEX_HOME/config.toml"
IFS= read -r line < notes
test "$line" = original
echo revised > notes
proxy() {
    /usr/bin/curl -q -sS --max-time 5 --http1.1 --proxy "$HTTPS_PROXY" --noproxy '' \
        --cacert "$CURL_CA_BUNDLE" --resolve chatgpt.com:443:127.0.0.1 \
        -H 'Content-Type: application/json' \
        -d '{"model":"gpt-5","store":false,"stream":true,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]}' \
        https://chatgpt.com/backend-api/codex/responses "$@"
}
proxy -f
test "$(proxy -o /dev/null -w '%{http_code}')" = 403
"#;

const CLAUDE_CLIENT: &str = r#"#!/bin/sh
set -eu
test "$1" = --safe-mode
test "$CLAUDE_CODE_OAUTH_TOKEN" = sk-ant-oat01-capos-offline
case " $* " in *" --print "*) ;; *) exit 20 ;; esac
test -f notes
test ! -e .claude
test ! -e .env
test ! -e ignored
/usr/bin/curl -q -fsS --max-time 5 --http1.1 --proxy "$HTTPS_PROXY" --noproxy '' \
    --cacert "$SSL_CERT_FILE" --resolve api.anthropic.com:443:127.0.0.1 \
    -H 'anthropic-version: 2023-06-01' -H 'anthropic-beta: oauth-2025-04-20' \
    -H "Authorization: Bearer $CLAUDE_CODE_OAUTH_TOKEN" -H 'content-type: application/json' \
    -d '{"model":"claude","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}' \
    https://api.anthropic.com/v1/messages
"#;

struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    private: PathBuf,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project's files");
        let private = tmp.path().join("user's data");
        let binary = tmp.path().join("codex");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("capos.toml"), "codex = [\"review\"]\n").unwrap();
        fs::write(root.join("notes"), "original\n").unwrap();
        fs::write(&binary, CLIENT).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        let home = tmp.path().join("home/.codex");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join("config.toml"),
            "model_reasoning_effort = 'high'\n",
        )
        .unwrap();
        fs::write(
            private.join("catalog.toml"),
            format!(
                r#"[codex.review]
command = "capos-codex"
binary = "{}"
subscription = true
inherit_config = true
review = true
tty = false
model = "gpt-5"
max_requests = 1
timeout = 15
"#,
                binary.display()
            ),
        )
        .unwrap();
        Self {
            tmp,
            root,
            private,
            binary,
        }
    }

    fn command(&self, path: &Path) -> Command {
        let mut cmd = Command::new(path);
        cmd.current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.tmp.path().join("home"));
        cmd
    }

    fn cli(&self) -> Command {
        let mut cmd = self.command(Path::new(env!("CARGO_BIN_EXE_capos")));
        cmd.arg("--config-dir").arg(&self.private);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.cli().args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().into()
    }

    fn authorize(&self) -> String {
        let plan = self.ok(&["plan"]);
        self.ok(&[
            "approve",
            "--fingerprint",
            plan.split_whitespace().last().unwrap(),
        ]);
        plan
    }

    fn approve(&self) -> PathBuf {
        let plan = self.authorize();
        assert!(
            plan.contains("capos-codex")
                && plan.contains("review")
                && plan.contains("ChatGPT subscription")
                && plan.contains("inherit_config=true")
                && plan.contains("max_requests=1"),
            "{plan}"
        );
        PathBuf::from(self.ok(&["activate"])).join("capos-codex")
    }

    fn review_session(&self, script: &str, timing: &str) -> Command {
        fs::write(&self.binary, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::write(
            self.private.join("catalog.toml"),
            format!(
                r#"[codex.review]
command = "capos-codex"
binary = "{}"
subscription = false
review = true
{timing}
"#,
                self.binary.display()
            ),
        )
        .unwrap();
        self.authorize();
        let mut cmd = self.cli();
        cmd.env("OPENAI_API_KEY", "fixture-only")
            .args(["codex", "--profile", "review"]);
        cmd
    }

    fn assert_no_changes(&self) {
        for entry in fs::read_dir(&self.private).unwrap() {
            let file = entry.unwrap().file_name();
            assert!(
                !file.as_encoded_bytes().starts_with(b"changes-"),
                "{file:?}"
            );
        }
    }
}

fn rejected(output: Output, reason: &str) {
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(reason),
        "{output:?}"
    );
    assert!(output.stdout.is_empty(), "{output:?}");
}

#[test]
fn offline_profile_stages_the_project_and_binds_reviews_to_approval() {
    let f = Fixture::new();
    let args = [
        "codex",
        "--profile",
        "review",
        "--check",
        "--",
        "--binary=/bin/sh $(exit 12)",
    ];
    rejected(f.cli().args(args).output().unwrap(), "not approved");
    f.approve();
    let output = f.cli().args(args).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
    let log = String::from_utf8(output.stderr).unwrap();
    let id = log
        .lines()
        .find_map(|line| line.strip_prefix("capos: saved change set "))
        .unwrap_or_else(|| panic!("{log}"));
    let diff = f.ok(&["diff", id]);
    assert!(
        diff.contains("-original") && diff.contains("+revised"),
        "{diff}"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    f.ok(&["revoke"]);
    rejected(f.cli().args(["diff", id]).output().unwrap(), "not approved");
    f.approve();
    rejected(
        f.cli().args(["diff", id]).output().unwrap(),
        "approval changed",
    );
    f.ok(&["discard", id]);
}

#[test]
fn failed_review_keeps_edits_for_this_project_and_preserves_the_exit_code() {
    let f = Fixture::new();
    let output = f
        .review_session("echo partial > notes; exit 17", "tty = false")
        .args(["--", "edit"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(17), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    let id = log
        .lines()
        .find_map(|line| line.strip_prefix("capos: saved change set "))
        .unwrap_or_else(|| panic!("{log}"));
    let listing = f.ok(&["list"]);
    assert!(
        listing.contains(id) && listing.contains("incomplete"),
        "{listing}"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    let diff = f
        .cli()
        .current_dir(f.root.join("src"))
        .args(["diff", "latest"])
        .output()
        .unwrap();
    assert!(diff.status.success(), "{diff:?}");
    assert!(String::from_utf8_lossy(&diff.stdout).contains("+partial"));
    rejected(
        f.cli()
            .current_dir(f.tmp.path().join("home"))
            .args(["diff", "latest"])
            .output()
            .unwrap(),
        "no change sets",
    );
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert!(log.contains("+partial"), "{log}");
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "partial\n"
    );
    f.assert_no_changes();
}

#[test]
fn timed_out_review_keeps_the_last_edit_for_review() {
    let f = Fixture::new();
    let output = f
        .review_session(
            "echo unsaved > notes; exec /bin/sleep 15",
            "tty = false\ntimeout = 3",
        )
        .args(["--", "edit"])
        .output()
        .unwrap();
    rejected(output, "timed out");
    assert!(f.ok(&["diff", "latest"]).contains("+unsaved"));
}

#[test]
fn failed_review_without_edits_and_failed_offline_checks_leave_no_change_set() {
    let f = Fixture::new();
    for (script, args) in [
        ("exit 17", &["--", "edit"][..]),
        ("echo check > notes; exit 17", &["--check"][..]),
    ] {
        let output = f
            .review_session(script, "tty = false")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(17), "{output:?}");
        f.assert_no_changes();
    }
}

/// Connect all three streams to one PTY. Wait until the intended reader is ready
/// before sending the escape key or approving an export.
fn terminal(cmd: &mut Command, prompt: &str, reply: &[u8], code: i32) -> String {
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::ptr::null_mut;
    use std::time::{Duration, Instant};

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes two owned descriptors on success, with default
    // terminal settings and no output buffer for the device name.
    let (mut master, slave) = unsafe {
        assert_eq!(
            libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()),
            0
        );
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    let mut child = cmd
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave.try_clone().unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut bytes = Vec::new();
    let mut sent = false;
    loop {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("stalled terminal: {}", String::from_utf8_lossy(&bytes));
        }
        let mut fd = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd borrows the live master descriptor.
        if unsafe { libc::poll(&mut fd, 1, 50) } > 0 {
            let mut buf = [0; 4096];
            let n = master.read(&mut buf).unwrap();
            bytes.extend_from_slice(&buf[..n]);
            if !sent && String::from_utf8_lossy(&bytes).contains(prompt) {
                master.write_all(reply).unwrap();
                sent = true;
            }
        } else if child.try_wait().unwrap().is_some() {
            break;
        }
    }
    let log = String::from_utf8_lossy(&bytes).into_owned();
    assert!(sent, "{log}");
    assert_eq!(child.wait().unwrap().code(), Some(code), "{log}");
    log
}

#[test]
fn an_interactive_review_renews_its_idle_deadline_and_saves_on_timeout() {
    let f = Fixture::new();
    let script = r#"
for i in 1 2 3 4; do
    echo working
    /bin/sleep 1
done
echo completed > notes
echo waiting
exec /bin/sleep 15
"#;
    let log = terminal(
        &mut f.review_session(script, "tty = true\nidle_timeout = 3"),
        "waiting",
        b"",
        2,
    );
    assert!(log.contains("timed out"), "{log}");
    assert!(f.ok(&["diff", "latest"]).contains("+completed"));
}

#[test]
fn explicit_terminal_abort_discards_edits() {
    let f = Fixture::new();
    let log = terminal(
        &mut f.review_session(
            "echo edit > notes; echo waiting; exec /bin/sleep 5",
            "tty = true",
        ),
        "waiting",
        &[0x1d],
        2,
    );
    assert!(log.contains("interrupted"), "{log}");
    f.assert_no_changes();
}

#[test]
fn profile_rejects_direct_cli_overrides_and_multiple_prompts() {
    let f = Fixture::new();
    let wrapper = f.approve();
    for (flag, value) in [
        ("--binary", "/bin/sh"),
        ("--model", "gpt-5.4-mini"),
        ("--max-requests", "2"),
        ("--timeout", "600"),
        ("--idle-timeout", "600"),
    ] {
        let output = f
            .cli()
            .args(["codex", "--profile", "review", "--check", flag, value])
            .output()
            .unwrap();
        rejected(output, "cannot be used with");
    }
    let output = f
        .command(&wrapper)
        .args(["--check", "--binary=/bin/sh"])
        .output()
        .unwrap();
    rejected(output, "unexpected argument");
}

#[test]
fn idle_limits_require_an_interactive_profile_and_a_single_positive_deadline() {
    let f = Fixture::new();
    let path = f.private.join("catalog.toml");
    let catalog = fs::read_to_string(&path).unwrap();
    for (tty, limits) in [
        (false, "idle_timeout = 5"),
        (true, "idle_timeout = 0"),
        (true, "timeout = 15\nidle_timeout = 5"),
    ] {
        let policy = catalog
            .replace("tty = false", &format!("tty = {tty}"))
            .replace("timeout = 15", limits);
        fs::write(&path, policy).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), "idle_timeout");
    }
}

#[test]
fn project_can_only_request_named_catalog_profiles() {
    let f = Fixture::new();
    for request in [
        "codex = ['review', 'review']",
        "codex = ['unlisted']",
        "[codex.review]\nbinary = '/bin/sh'",
        "codex = ['review']\n[tools]\nbundle = '/tmp'",
        "codex = ['review']\nsubscription = false",
    ] {
        fs::write(f.root.join("capos.toml"), request).unwrap();
        let output = f.cli().arg("plan").output().unwrap();
        assert!(!output.status.success(), "{output:?}");
    }
}

#[test]
fn tool_grants_require_a_nix_store_output_outside_the_project() {
    let f = Fixture::new();
    let catalog = f.private.join("catalog.toml");
    let original = fs::read_to_string(&catalog).unwrap();
    for (path, reason) in [
        (&f.root, "outside the project"),
        (&f.private, "expected a Nix store output"),
    ] {
        fs::write(
            &catalog,
            format!(
                "{original}\n[codex.review.tools]\nbundle = \"{}\"\n",
                path.display()
            ),
        )
        .unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), reason);
    }
}

#[test]
fn wrappers_require_the_approved_directory_catalog_and_executable() {
    let f = Fixture::new();
    let old = f.approve();
    let call = |wrapper: &Path, cwd: &Path| {
        f.command(wrapper)
            .current_dir(cwd)
            .arg("Hello")
            .output()
            .unwrap()
    };
    // The fixture has no login, so a normal prompt stops before launch.
    rejected(call(&old, &f.root.join("src")), "ChatGPT subscription");
    rejected(call(&old, &f.private), "outside approved project");
    f.ok(&["revoke"]);
    rejected(call(&old, &f.root), "not approved");
    let new = f.approve();
    rejected(call(&old, &f.root), "inactive wrapper");
    let policy = f.private.join("catalog.toml");
    fs::write(
        &policy,
        fs::read_to_string(&policy)
            .unwrap()
            .replace("review = true", "review = false"),
    )
    .unwrap();
    rejected(call(&new, &f.root), "stale");
    let approved = f.approve();
    let helper = f.binary.with_file_name("codex-code-mode-host");
    fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    rejected(call(&approved, &f.root), "stale");
    let current = f.approve();
    fs::rename(&f.binary, f.binary.with_file_name("previous")).unwrap();
    fs::copy(f.binary.with_file_name("previous"), &f.binary).unwrap();
    rejected(call(&current, &f.root), "stale");
}

#[test]
fn approved_cli_names_shadow_installed_tools_and_recheck_authorization() {
    let f = Fixture::new();
    let host = f.tmp.path();
    let claude = host.join("claude");
    fs::write(&claude, CLAUDE_CLIENT).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(f.root.join(".env"), "excluded").unwrap();
    fs::create_dir(f.root.join(".claude")).unwrap();
    fs::write(f.root.join(".gitignore"), "ignored\n").unwrap();
    fs::write(f.root.join("ignored"), "excluded").unwrap();
    fs::write(
        f.root.join("capos.toml"),
        "codex = ['review']\nclaude = ['read']\n",
    )
    .unwrap();
    let policy = f.private.join("catalog.toml");
    let catalog = format!(
        "{}\n[claude.read]\ncommand = \"claude\"\nbinary = \"{}\"\ntty = true\ntimeout = 15\n",
        fs::read_to_string(&policy)
            .unwrap()
            .replace("capos-codex", "codex"),
        claude.display(),
    );
    fs::write(&policy, &catalog).unwrap();
    let plan = f.authorize();
    assert!(
        plan.contains("as codex") && plan.contains("as claude"),
        "{plan}"
    );
    let paths = [host, Path::new("/usr/bin"), Path::new("/bin")];
    let activate = || {
        f.cli()
            .arg("activate")
            .env("PATH", std::env::join_paths(paths).unwrap())
            .output()
            .unwrap()
    };
    let output = activate();
    assert!(output.status.success(), "{output:?}");
    let bin = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    let path = std::env::join_paths([bin.as_path()].into_iter().chain(paths)).unwrap();
    let run = |name: &str, arg: &str| {
        f.command(Path::new("/bin/sh"))
            .env("PATH", &path)
            .current_dir(f.root.join("src"))
            .args(["-c", r#"exec "$1" "$2""#, "shell", name, arg])
            .output()
            .unwrap()
    };
    for name in ["codex", "claude"] {
        let output = run(name, "--check");
        assert!(output.status.success(), "{name}: {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(log.contains("offline"), "{log}");
        let invalid = run(name, "--binary=/bin/sh");
        assert_eq!(invalid.status.code(), Some(2), "{invalid:?}");
        rejected(invalid, "unsupported option");
    }
    f.ok(&["revoke"]);
    for name in ["codex", "claude"] {
        rejected(run(name, "--check"), "not approved");
    }
    // A PATH lookup in an active shell must never pin its own wrapper.
    for name in ["codex", "claude"] {
        fs::write(
            &policy,
            catalog.replace(
                host.join(name).to_str().unwrap(),
                bin.join(name).to_str().unwrap(),
            ),
        )
        .unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), "wrapper");
    }
    // Prefixing an unrelated executable with this wrapper directory must
    // continue to trigger the existing command-collision check.
    fs::write(
        &policy,
        catalog.replace("command = \"codex\"", "command = \"sh\""),
    )
    .unwrap();
    f.authorize();
    rejected(activate(), "exists in PATH");
}
