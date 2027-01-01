//! Exercise the real Seatbelt profile and local Responses proxy without a login.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::json;

const CLIENT: &str = r#"
test -z "${PRIVATE_SENTINEL:-}"
test "${OPENAI_API_KEY:-}" != host-only-key
test "${CODEX_API_KEY:-}" != host-only-key
test "${CODEX_ACCESS_TOKEN:-}" != host-only-access
test -z "${AWS_SECRET_ACCESS_KEY:-}${AWS_ACCESS_KEY_ID:-}${AWS_SESSION_TOKEN:-}"
test ! -e "$HOME/private"
test ! -e "$HOME/.aws/credentials"
test ! -e .aws
test ! -e .env
test ! -e .env.local
if test -f "$CODEX_HOME/auth.json"; then
    IFS= read -r auth < "$CODEX_HOME/auth.json" || :
    test "$auth" != host-only-login
fi

api=https://api.openai.com
proxy() {
    /usr/bin/curl -q -sS --max-time 5 --http1.1 --proxy "$HTTPS_PROXY" --noproxy '' \
        --cacert "$CURL_CA_BUNDLE" --resolve api.openai.com:443:127.0.0.1 \
        --resolve chatgpt.com:443:127.0.0.1 \
        -H "Authorization: Bearer dummy" -H 'Content-Type: application/json' \
        -d '{"model":"gpt-5","store":false,"stream":true,"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]}' "$@"
}
"#;

fn capos(root: &Path, tty: bool) -> Command {
    let mut cmd = if tty {
        // macOS script allocates a controlling terminal and relays both output streams.
        let mut cmd = Command::new("/usr/bin/script");
        cmd.args(["-q", "/dev/null", env!("CARGO_BIN_EXE_capos")]);
        cmd
    } else {
        Command::new(env!("CARGO_BIN_EXE_capos"))
    };
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env("CODEX_HOME", root.join("home/.codex"))
        .env("OPENAI_API_KEY", "host-only-key")
        .env("CODEX_API_KEY", "host-only-key")
        .env("CODEX_ACCESS_TOKEN", "host-only-access")
        .env("AWS_ACCESS_KEY_ID", "host-only-id")
        .env("AWS_SECRET_ACCESS_KEY", "host-only-secret")
        .env("AWS_SESSION_TOKEN", "host-only-token")
        .env("PRIVATE_SENTINEL", "host-only-variable")
        .current_dir(root)
        .arg("--config-dir")
        .arg(root.join("private"));
    cmd
}

fn check(root: &Path, fixture: &str, tty: bool) -> Command {
    let binary = root.join("fixture-cli");
    fs::write(
        &binary,
        format!("#!/bin/sh\nset -eu\n{CLIENT}\n{fixture}\n"),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir_all(root.join("home/.codex")).unwrap();
    fs::create_dir_all(root.join("home/.aws")).unwrap();
    fs::write(root.join("home/.aws/credentials"), "host-only-secret\n").unwrap();
    fs::write(root.join("home/private"), "host-only\n").unwrap();
    fs::write(root.join("home/.codex/auth.json"), "host-only-login\n").unwrap();
    fs::set_permissions(
        root.join("home/.codex/auth.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::create_dir_all(root.join("private")).unwrap();
    fs::set_permissions(root.join("private"), fs::Permissions::from_mode(0o700)).unwrap();
    let mut cmd = capos(root, tty);
    cmd.args(["codex", "--native", "--check", "--binary"])
        .arg(binary)
        .args(["--timeout", "15"]);
    if tty {
        cmd.arg("--tty");
    }
    cmd
}

fn project(root: &Path) -> std::path::PathBuf {
    let path = root.join("project");
    fs::create_dir_all(path.join(".aws")).unwrap();
    for file in [".aws/credentials", ".env", ".env.local"] {
        fs::write(path.join(file), "excluded\n").unwrap();
    }
    path
}

fn check_code_mode(root: &Path, fixture: &str) -> Command {
    let cmd = check(root, fixture, false);
    let launcher = root.join("fixture-cli");
    let binary = root.join("bin/codex");
    fs::create_dir(root.join("bin")).unwrap();
    fs::rename(&launcher, &binary).unwrap();
    std::os::unix::fs::symlink(binary, launcher).unwrap();
    cmd
}

#[test]
fn code_mode_host_runs_beside_resolved_codex_with_the_same_isolation() {
    let root = tempfile::tempdir().unwrap();
    let fixture = r#"
bin=${0%/*}
/bin/cat "$bin/codex-code-mode-host" > /dev/null
"$bin/codex-code-mode-host"
if /bin/cat "$bin/unrelated" 2>/dev/null; then exit 40; fi
if "$bin/unrelated" 2>/dev/null; then exit 41; fi
proxy -f "$api/v1/responses"
"#;
    let mut cmd = check_code_mode(root.path(), fixture);
    let helper = root.path().join("bin/codex-code-mode-host");
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
root=${0%/*/*}
if /bin/cat "$root/home/private" 2>/dev/null; then exit 42; fi
echo helper-ran
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    fs::copy(&helper, root.path().join("bin/unrelated")).unwrap();
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("helper-ran"));
}

#[test]
fn code_mode_host_symlink_does_not_grant_its_target() {
    let root = tempfile::tempdir().unwrap();
    let fixture = r#"
root=${0%/*/*}
if /bin/cat "$root/outside" 2>/dev/null; then exit 43; fi
if "$root/bin/codex-code-mode-host" 2>/dev/null; then exit 44; fi
proxy -f "$api/v1/responses"
"#;
    let mut cmd = check_code_mode(root.path(), fixture);
    let target = root.path().join("outside");
    fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    std::os::unix::fs::symlink(target, root.path().join("bin/codex-code-mode-host")).unwrap();
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn code_mode_host_writable_by_group_stays_inaccessible() {
    let root = tempfile::tempdir().unwrap();
    let fixture = r#"
helper=${0%/*}/codex-code-mode-host
if /bin/cat "$helper" 2>/dev/null; then exit 45; fi
if "$helper" 2>/dev/null; then exit 46; fi
proxy -f "$api/v1/responses"
"#;
    let mut cmd = check_code_mode(root.path(), fixture);
    let helper = root.path().join("bin/codex-code-mode-host");
    fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o770)).unwrap();
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn check_isolates_the_project_and_only_allows_proxied_responses() {
    let root = tempfile::tempdir().unwrap();
    let project = project(root.path());
    fs::write(project.join("notes"), "original\n").unwrap();
    fs::write(
        project.join("fixture"),
        format!("{}\n", root.path().display()),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let script = r#"
for arg do last=$arg; done
test "$last" = 'a $(exit 7) "prompt"'
IFS= read -r root < fixture
if (IFS= read -r secret < "$root/home/private") 2>/dev/null; then exit 30; fi
if (IFS= read -r secret < "$root/home/.aws/credentials") 2>/dev/null; then exit 34; fi
if (IFS= read -r secret < "$root/home/.codex/auth.json") 2>/dev/null; then exit 35; fi
if (echo changed > "$root/project/notes") 2>/dev/null; then exit 31; fi
echo scratch > notes
echo scratch > created
if /usr/bin/curl -q -s --max-time 2 --noproxy '*' http://@LOCAL@/; then exit 32; fi
for path in /v1/chat/completions /v1/responses/ /v1/responses?extra=true; do
    test "$(proxy -o /dev/null -w '%{http_code}' "$api$path")" = 403
done
test "$(proxy -o /dev/null -w '%{http_connect}' https://telemetry.invalid/ || :)" = 403
proxy -f "$api/v1/responses"
test "$(proxy -o /dev/null -w '%{http_code}' "$api/v1/responses")" = 403
"#;
    let script = script.replace("@LOCAL@", &listener.local_addr().unwrap().to_string());
    let output = check(root.path(), &script, false)
        .args(["--max-requests", "1", "--project"])
        .arg(&project)
        .args(["--", r#"a $(exit 7) "prompt""#])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("host-only"));
    assert_eq!(
        fs::read_to_string(project.join("notes")).unwrap(),
        "original\n"
    );
    assert!(!project.join("created").exists());
    assert_eq!(
        fs::read_dir(root.path().join("private")).unwrap().count(),
        0
    );
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn interactive_review_saves_a_diff_until_discarded() {
    let root = tempfile::tempdir().unwrap();
    let project = project(root.path());
    for dir in [".git", ".codex", "build"] {
        fs::create_dir(project.join(dir)).unwrap();
        fs::write(project.join(dir).join("private"), "excluded\n").unwrap();
    }
    fs::write(project.join(".gitignore"), "build/\n").unwrap();
    fs::write(project.join("notes"), "original\n").unwrap();
    let fixture = r#"
test -t 0 && test -t 1 || exit 33
test ! -e .git
test ! -e .codex
test ! -e build
IFS= read -r line < notes
test "$line" = original
echo revised > notes
echo added > created
proxy -f "$api/v1/responses"
"#;
    let output = check(root.path(), fixture, true)
        .arg("--project")
        .arg(&project)
        .arg("--review")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stdout).unwrap();
    assert!(log.contains("capos-inference-ok"), "{log}");
    let id = log
        .lines()
        .find_map(|line| line.strip_prefix("capos: saved change set "))
        .unwrap_or_else(|| panic!("{log}"));
    let action = |name: &str| capos(root.path(), false).args([name, id]).output().unwrap();
    let diff = action("diff");
    assert!(diff.status.success(), "{diff:?}");
    let text = String::from_utf8(diff.stdout).unwrap();
    assert!(
        text.contains("-original") && text.contains("+revised") && text.contains("+added"),
        "{text}"
    );
    assert!(!text.contains("excluded"), "{text}");
    let listed = capos(root.path(), false)
        .args(["list", "--full"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{listed:?}");
    let full = String::from_utf8(listed.stdout)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    assert!(full.starts_with(id), "{full} does not start with {id}");
    let discard = capos(root.path(), false)
        .args(["discard", &full])
        .output()
        .unwrap();
    assert!(discard.status.success(), "{discard:?}");
    assert!(!action("diff").status.success());
    assert_eq!(
        fs::read_to_string(project.join("notes")).unwrap(),
        "original\n"
    );
    assert!(!project.join("created").exists());
}

#[test]
fn failed_or_unverified_checks_never_save_project_edits() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir(&project).unwrap();
    for end in ["exit 0", r#"proxy -f "$api/v1/responses"; exit 7"#] {
        let fixture = format!("echo edited > notes\n{end}");
        let output = check(root.path(), &fixture, false)
            .arg("--project")
            .arg(&project)
            .arg("--review")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("saved change set"));
        assert_eq!(
            fs::read_dir(root.path().join("private")).unwrap().count(),
            0
        );
        assert!(!project.join("notes").exists());
    }
}

#[test]
fn pipe_passes_input_to_the_offline_cli() {
    let root = tempfile::tempdir().unwrap();
    let fixture = r#"
IFS= read -r prompt
test "$prompt" = "prompt from stdin"
proxy -f "$api/v1/responses"
"#;
    let mut child = check(root.path(), fixture, false)
        .arg("--pipe")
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
fn review_requires_a_project_before_starting_codex() {
    let root = tempfile::tempdir().unwrap();
    let output = check(root.path(), "echo started", false)
        .arg("--review")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--project"),
        "{output:?}"
    );
}

#[test]
fn refuses_to_stage_the_home_or_a_credentials_directory_even_via_symlink() {
    let root = tempfile::tempdir().unwrap();
    let mut cmd = check(root.path(), "echo started", false);
    let home = root.path().join("home");
    let alias = root.path().join("project");
    std::os::unix::fs::symlink(home.join(".aws"), &alias).unwrap();
    cmd.arg("--project").arg(alias);
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("excluded directory"));
    let output = check(root.path(), "echo started", false)
        .arg("--project")
        .arg(home)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("home directory"));
}

#[test]
fn live_mode_requires_an_explicit_host_key_even_with_a_saved_login() {
    let root = tempfile::tempdir().unwrap();
    let _fixture = check(root.path(), "echo started", false);
    let output = capos(root.path(), false)
        .env_remove("OPENAI_API_KEY")
        .args(["codex", "--native", "--binary"])
        .arg(root.path().join("fixture-cli"))
        .args(["--", "hello"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("OPENAI_API_KEY"));
    assert!(output.stdout.is_empty());
}

fn write_preferences(dir: &Path, contents: &str) {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join("config.toml");
    fs::write(&path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn imports_only_requested_preferences_and_preserves_subscription_routing() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("home/.codex");
    let preferences = r#"
model = "gpt-5.4-mini"
model_reasoning_effort = "high"
model_provider = "host-only-provider"
sandbox_mode = "read-only"
web_search = "live"
notify = ["host-only-command"]
features.plugins = true
agents.enabled = true

[tui]
status_line = ["model-with-reasoning", "context-remaining"]
status_line_use_colors = false
default_hosts = ["host-only-host"]

[model_providers.capos]
base_url = "https://host-only.invalid/v1"
experimental_bearer_token = "host-only-secret"

[mcp_servers.private]
command = "host-only-executable"

[hooks]
SessionStart = [{ hooks = [{ type = "command", command = "host-only-hook" }] }]

[projects."/host-only-project"]
trust_level = "trusted"

[unknown]
key = "host-only-value"
"#;
    write_preferences(&dir, preferences);
    let fixture = r#"
test ! -e "$CODEX_HOME/auth.json"
proxy -f https://chatgpt.com/backend-api/codex/responses > /dev/null
/bin/cat "$CODEX_HOME/config.toml"
echo '# session-only' >> "$CODEX_HOME/config.toml"
"#;
    for inherit in [false, true] {
        let mut cmd = check(root.path(), fixture, false);
        cmd.arg("--subscription").env_remove("CODEX_HOME");
        if inherit {
            cmd.arg("--inherit-config");
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("host-only"));
        let config: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(config["model_provider"].as_str(), Some("capos"));
        assert_eq!(config["sandbox_mode"].as_str(), Some("danger-full-access"));
        assert_eq!(config["web_search"].as_str(), Some("disabled"));
        assert_eq!(config["features"]["plugins"].as_bool(), Some(false));
        assert_eq!(config["agents"]["enabled"].as_bool(), Some(false));
        let provider = &config["model_providers"]["capos"];
        assert_eq!(
            provider["base_url"].as_str(),
            Some("https://chatgpt.com/backend-api/codex")
        );
        assert_eq!(provider["env_key"].as_str(), Some("CAPOS_PLACEHOLDER"));
        for key in ["notify", "mcp_servers", "hooks", "projects", "unknown"] {
            assert!(!config.contains_key(key), "{key}");
        }
        if inherit {
            assert_eq!(config["model"].as_str(), Some("gpt-5.4-mini"));
            assert_eq!(config["model_reasoning_effort"].as_str(), Some("high"));
            let tui = &config["tui"];
            assert_eq!(tui["status_line"][0].as_str(), Some("model-with-reasoning"));
            assert_eq!(tui["status_line"][1].as_str(), Some("context-remaining"));
            assert_eq!(tui["status_line_use_colors"].as_bool(), Some(false));
            assert!(tui.get("default_hosts").is_none());
        } else {
            assert_ne!(config["model"].as_str(), Some("gpt-5.4-mini"));
            assert!(!config.contains_key("model_reasoning_effort"));
            assert!(!config.contains_key("tui"));
        }
        assert_eq!(
            fs::read_to_string(dir.join("config.toml")).unwrap(),
            preferences
        );
    }
}

#[test]
fn explicit_model_overrides_inherited_preferences_from_custom_codex_home() {
    let root = tempfile::tempdir().unwrap();
    let custom = root.path().join("custom");
    write_preferences(
        &custom,
        "model = 'gpt-5.4-mini'\nmodel_reasoning_effort = 'low'\n",
    );
    write_preferences(
        &root.path().join("home/.codex"),
        "model = 'host-only-wrong-home'\n",
    );
    let fixture = r#"
for arg do
    case "$arg" in --model=*) selected=$arg ;; esac
done
test "$selected" = --model=gpt-5
proxy -f "$api/v1/responses" > /dev/null
/bin/cat "$CODEX_HOME/config.toml"
"#;
    let output = check(root.path(), fixture, false)
        .env("CODEX_HOME", custom)
        .args(["--inherit-config", "--model", "gpt-5"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let config: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(config["model_reasoning_effort"].as_str(), Some("low"));
    assert_eq!(
        config["model_providers"]["capos"]["base_url"].as_str(),
        Some("https://api.openai.com/v1")
    );
    assert!(!text.contains("host-only"));
}

#[test]
fn missing_or_malformed_requested_preferences_fail_privately_before_launch() {
    let root = tempfile::tempdir().unwrap();
    let mut cmd = check(root.path(), "echo started", false);
    cmd.arg("--inherit-config");
    for contents in [None, Some("api_key = 'host-only-secret' broken\n")] {
        if let Some(contents) = contents {
            write_preferences(&root.path().join("home/.codex"), contents);
        }
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("host-only"), "{log}");
        assert!(log.contains("config.toml"), "{log}");
        assert!(!log.contains("exec on native Codex"), "{log}");
    }
}

#[test]
fn offline_subscription_uses_only_chatgpt_responses_and_keeps_host_auth_private() {
    let root = tempfile::tempdir().unwrap();
    let project = project(root.path());
    fs::write(project.join("notes"), "original\n").unwrap();
    let fixture = r#"
test ! -e "$CODEX_HOME/auth.json"
IFS= read -r prompt
test "$prompt" = "from stdin"
IFS= read -r line < notes
test "$line" = original
echo revised > notes
backend=https://chatgpt.com/backend-api/codex
/usr/bin/grep -Fq "$backend" "$CODEX_HOME/config.toml"
if /usr/bin/grep -E 'api\.openai\.com|host-only' "$CODEX_HOME/config.toml"; then exit 40; fi
test "$(proxy -o /dev/null -w '%{http_connect}' "$api/v1/responses" || :)" = 403
for path in /v1/responses /backend-api/me /backend-api/codex/responses/ /backend-api/codex/responses?extra=1 /backend-api/codex/responses/compact; do
    test "$(proxy -o /dev/null -w '%{http_code}' "https://chatgpt.com$path")" = 403
done
test "$(proxy -X GET -o /dev/null -w '%{http_code}' "$backend/responses")" = 403
proxy -f "$backend/responses"
test "$(proxy -o /dev/null -w '%{http_code}' "$backend/responses")" = 403
"#;
    // A malformed private login must have no bearing on a local check.
    let mut child = check(root.path(), fixture, false)
        .args([
            "--subscription",
            "--pipe",
            "--max-requests",
            "1",
            "--project",
        ])
        .arg(&project)
        .arg("--review")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(log.contains("saved change set"), "{log}");
    assert!(!log.contains("host-only"), "{log}");
    assert_eq!(
        fs::read_to_string(project.join("notes")).unwrap(),
        "original\n"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("home/.codex/auth.json")).unwrap(),
        "host-only-login\n"
    );
}

#[test]
fn subscription_login_stays_on_the_host_in_live_mode() {
    let root = tempfile::tempdir().unwrap();
    // Inspect the disposable client only. This fixture never makes a request.
    let fixture = r#"
test ! -e "$CODEX_HOME/auth.json"
test ! -e "$HOME/.codex/auth.json"
/usr/bin/grep -Fq 'https://chatgpt.com/backend-api/codex' "$CODEX_HOME/config.toml"
/usr/bin/env
printf '%s\n' "$@"
/bin/cat "$CODEX_HOME/config.toml"
echo checked-client
"#;
    let _fixture = check(root.path(), fixture, false);
    let auth = json!({
        "auth_mode":"chatgpt",
        "OPENAI_API_KEY":null,
        "tokens":{
            "access_token":"host-only-access",
            "id_token":"host-only-id-token",
            "account_id":"host-only-account",
            "refresh_token":"host-only-refresh"
        }
    })
    .to_string();
    // CODEX_HOME must take precedence over the malformed login under HOME.
    let source = root.path().join("private-login");
    fs::create_dir(&source).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o700)).unwrap();
    let login = source.join("auth.json");
    fs::write(&login, &auth).unwrap();
    fs::set_permissions(&login, fs::Permissions::from_mode(0o600)).unwrap();
    let output = capos(root.path(), false)
        .env("CODEX_HOME", source)
        .args(["codex", "--native", "--subscription", "--binary"])
        .arg(root.path().join("fixture-cli"))
        .args(["--", "hello"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("checked-client"));
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("host-only"));
    }
    assert_eq!(fs::read_to_string(login).unwrap(), auth);
}

#[test]
fn missing_or_invalid_subscription_fails_before_launch_even_with_an_api_key() {
    let root = tempfile::tempdir().unwrap();
    let _fixture = check(root.path(), "echo started", false);
    let login = root.path().join("home/.codex/auth.json");
    for contents in [
        Some("host-only-login"),
        Some(r#"{"auth_mode":"apikey","OPENAI_API_KEY":"host-only-key"}"#),
        None,
    ] {
        if let Some(contents) = contents {
            fs::write(&login, contents).unwrap();
        } else {
            fs::remove_file(&login).unwrap();
        }
        let output = capos(root.path(), false)
            .args(["codex", "--native", "--subscription", "--binary"])
            .arg(root.path().join("fixture-cli"))
            .args(["--", "hello"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("host-only"), "{log}");
        assert!(!log.contains("exec on native Codex"), "{log}");
    }
}
