//! Exercise private CLI profiles, wrappers and deferred reviews without a live login.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REVIEW: &str = "[codex]\nprofile = 'review'\n";
const WITH_CONFIG: &str = "[codex]\nprofile = 'review'\ninherit_config = true\n";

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
        fs::write(root.join("capos.toml"), WITH_CONFIG).unwrap();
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
        fs::write(self.root.join("capos.toml"), REVIEW).unwrap();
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

    fn git(&self, args: &[&str]) -> String {
        let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").unwrap());
        let result = self
            .command(&bundle.join("bin/git"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "git {args:?}: {result:?}");
        String::from_utf8(result.stdout).unwrap().trim_end().into()
    }

    fn assert_git_unchanged(&self, head: &str, index: &[u8]) {
        assert_eq!(self.git(&["rev-parse", "HEAD"]), head);
        assert_eq!(fs::read(self.root.join(".git/index")).unwrap(), index);
        for lock in ["index.lock", "HEAD.lock", "refs/heads/host-branch.lock"] {
            assert!(!self.root.join(".git").join(lock).exists(), "{lock}");
        }
    }

    fn export_history(&self, script: &str) -> String {
        let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").unwrap())
            .canonicalize()
            .unwrap();
        fs::write(
            self.tmp.path().join("home/.gitconfig"),
            "[user]\nname = Host Reviewer\nemail = host@example.invalid\n",
        )
        .unwrap();
        fs::write(
            self.root.join("capos.toml"),
            format!("{WITH_CONFIG}tools = true\nexport_commits = true\n"),
        )
        .unwrap();
        self.git(&["init", "-q", "--template=", "-b", "host-branch"]);
        fs::write(self.root.join("unrelated"), "tracked\n").unwrap();
        self.git(&["add", "--all"]);
        self.git(&["commit", "-qm", "host initial"]);
        // The filtered sandbox baseline includes these private working edits.
        fs::write(self.root.join("unrelated"), "local edit\n").unwrap();
        fs::write(self.root.join("untracked"), "local addition\n").unwrap();
        fs::write(
            &self.binary,
            format!(
                r#"{CLIENT}
git config user.name 'Sandbox Author'
git config user.email sandbox@example.invalid
export GIT_AUTHOR_DATE='1609459200 +0800'
git commit -qm 'first revision' -m 'Keep the body.' -- notes
{script}
"#
            ),
        )
        .unwrap();
        let policy = self.private.join("catalog.toml");
        let original = fs::read_to_string(&policy).unwrap();
        fs::write(
            policy,
            format!(
                "{original}export_commits = true\n[codex.review.tools]\nbundle = \"{}\"\n",
                bundle.display()
            ),
        )
        .unwrap();
        let plan = self.authorize();
        assert!(plan.contains("export_commits=true"), "{plan}");
        self.ok(&["codex", "--profile", "review", "--check"]);
        self.ok(&["diff", "latest"])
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
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn git_preferences_only_reach_an_approved_opt_in_session() {
    let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").unwrap())
        .canonicalize()
        .unwrap();
    let f = Fixture::new();
    let home = f.tmp.path().join("home");
    let host = home.join(".gitconfig");
    let xdg = home.join(".config/git/config");
    let fallback = "[user]\nemail = fallback@example.invalid\n[pull]\nrebase = true\n";
    fs::create_dir_all(xdg.parent().unwrap()).unwrap();
    fs::write(&xdg, fallback).unwrap();
    let settings = r#"[user]
    name = "Ada \"Sandbox\" Lee"
    email = ada@example.invalid
    signingKey = host-only-key
[init]
    defaultBranch = development
[core]
    hooksPath = /host-only-hooks
[credential]
    helper = host-only-helper
[include]
    path = ~/.host-only
[alias]
    run = !echo host-only
[commit]
    gpgSign = true
[gpg]
    program = host-only-gpg
[remote "origin"]
    url = https://host-only.invalid/project
"#;
    fs::write(&host, settings).unwrap();
    fs::write(
        home.join(".host-only"),
        "[user]\nname = host-only-include\n",
    )
    .unwrap();
    let repo = f.root.join(".git");
    fs::create_dir(&repo).unwrap();
    let local = "[user]\nname = host-only-project\n";
    fs::write(repo.join("config"), local).unwrap();
    let policy = f.private.join("catalog.toml");
    let original = fs::read_to_string(&policy).unwrap();
    let catalog = format!(
        "{original}inherit_git_config = true\n[codex.review.tools]\nbundle = \"{}\"\n",
        bundle.display()
    );
    fs::write(&policy, &catalog).unwrap();
    for inherit in [false, true] {
        let expected = if inherit {
            r#"
test "$(git config --get user.name)" = 'Ada "Sandbox" Lee'
test "$(git config --get user.email)" = ada@example.invalid
test "$(git config --get init.defaultBranch)" = development
test "$(git config --get pull.rebase)" = true
git commit -qm reviewed -- notes
test "$(git log -1 --format='%an <%ae>')" = 'Ada "Sandbox" Lee <ada@example.invalid>'
git diff --exit-code HEAD
"#
        } else {
            r#"
for key in user.name user.email init.defaultBranch pull.rebase; do
    if git config --get "$key"; then exit 11; fi
done
"#
        };
        let script = format!(
            r#"{CLIENT}
test "$(git log -1 --format='%an <%ae>')" = 'capOS <capos@localhost>'
for key in core.hooksPath credential.helper include.path alias.run user.signingKey commit.gpgSign gpg.program remote.origin.url; do
    if git config --get "$key"; then exit 12; fi
done
{expected}"#
        );
        fs::write(&f.binary, script).unwrap();
        fs::write(
            f.root.join("capos.toml"),
            format!("{WITH_CONFIG}tools = true\ninherit_git_config = {inherit}\n"),
        )
        .unwrap();
        let plan = f.authorize();
        assert!(
            plan.contains(&format!("inherit_git_config={inherit}")),
            "{plan}"
        );
        for private in [
            "Ada",
            "ada@example.invalid",
            "fallback@example.invalid",
            "host-only",
        ] {
            assert!(!plan.contains(private), "{plan}");
        }
        let log = f.ok(&["codex", "--profile", "review", "--check"]);
        assert!(log.contains("capos-inference-ok"), "{log}");
        let diff = f.ok(&["diff", "latest"]);
        assert!(
            diff.contains("+revised") && !diff.contains(".git"),
            "{diff}"
        );
        assert_eq!(
            fs::read_to_string(f.root.join("notes")).unwrap(),
            "original\n"
        );
        assert_eq!(fs::read_to_string(&host).unwrap(), settings);
        assert_eq!(fs::read_to_string(&xdg).unwrap(), fallback);
        assert_eq!(fs::read_to_string(&policy).unwrap(), catalog);
        assert_eq!(fs::read_to_string(repo.join("config")).unwrap(), local);
        assert!(!repo.join("HEAD").exists());
    }
}

#[test]
fn git_preferences_require_approved_development_tools() {
    let f = Fixture::new();
    let path = f.private.join("catalog.toml");
    let catalog = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{catalog}inherit_git_config = true\n")).unwrap();
    rejected(f.cli().arg("plan").output().unwrap(), "inherit_git_config");
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_replays_commits_and_keeps_uncommitted_edits_separate() {
    let f = Fixture::new();
    let diff = f.export_history(
        r#"
echo second > notes
git commit -qm 'second revision' -- notes
echo unfinished > notes
"#,
    );
    assert!(!diff.contains("Warning:"), "{diff}");
    for detail in [
        "Sandbox Author",
        "first revision",
        "second revision",
        "notes",
        "+revised",
        "+second",
        "+unfinished",
    ] {
        assert!(diff.contains(detail), "missing {detail}: {diff}");
    }
    let apply = || f.cli().args(["apply", "latest"]).output().unwrap();
    assert!(!apply().status.success(), "interactive consent required");
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"n\n", 2);
    assert!(log.contains("not approved"), "{log}");
    assert_eq!(f.ok(&["diff", "latest"]), diff);
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]), "1");
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert!(
        log.contains("first revision") && log.contains("second revision"),
        "{log}"
    );
    assert_eq!(f.git(&["branch", "--show-current"]), "host-branch");
    assert_eq!(
        f.git(&["log", "--format=%s", "--reverse"]),
        "host initial\nfirst revision\nsecond revision"
    );
    assert_eq!(
        f.git(&["log", "-2", "--format=%an <%ae> %at %ai"]),
        "Sandbox Author <sandbox@example.invalid> 1609459200 2021-01-01 08:00:00 +0800\nSandbox Author <sandbox@example.invalid> 1609459200 2021-01-01 08:00:00 +0800"
    );
    assert_eq!(
        f.git(&["log", "-1", "--format=%B", "HEAD^"]),
        "first revision\n\nKeep the body."
    );
    assert_eq!(f.git(&["show", "HEAD^:notes"]), "revised");
    assert_eq!(f.git(&["show", "HEAD:notes"]), "second");
    assert_eq!(f.git(&["show", "HEAD:unrelated"]), "tracked");
    assert_eq!(f.git(&["diff", "--cached", "--exit-code"]), "");
    assert_eq!(
        f.git(&["status", "--porcelain"]),
        " M notes\n M unrelated\n?? untracked"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "unfinished\n"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("unrelated")).unwrap(),
        "local edit\n"
    );
    assert_eq!(
        fs::read_to_string(f.root.join("untracked")).unwrap(),
        "local addition\n"
    );
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_can_be_retried_after_a_host_edit_during_confirmation() {
    let f = Fixture::new();
    let diff = f.export_history("echo unfinished >> notes");
    let head = f.git(&["rev-parse", "HEAD"]);
    let original = fs::read(f.root.join(".git/index")).unwrap();
    let notes = f.root.join("notes");

    let log = terminal::terminal_with(
        f.cli().args(["apply", "latest"]),
        "allow?",
        b"y\n",
        2,
        || fs::write(&notes, "host edit\n").unwrap(),
    );
    assert!(log.contains("workspace changed since staging"), "{log}");
    assert_eq!(fs::read_to_string(&notes).unwrap(), "host edit\n");
    f.assert_git_unchanged(&head, &original);

    fs::write(&notes, "original\n").unwrap();
    assert_eq!(f.ok(&["diff", "latest"]), diff);
    terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert_eq!(f.git(&["rev-parse", "HEAD^"]), head);
    assert_eq!(f.git(&["show", "HEAD:notes"]), "revised");
    assert_eq!(fs::read_to_string(notes).unwrap(), "revised\nunfinished\n");
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_write_failure_restores_the_workspace_and_keeps_the_export_for_retry() {
    let f = Fixture::new();
    let tool = f.root.join("binary");
    fs::write(&tool, b"\0original\xff").unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(f.root.join("obsolete"), "remove me\n").unwrap();
    let protected = f.root.join("readonly");
    fs::create_dir(&protected).unwrap();
    fs::write(protected.join("notes"), "original\n").unwrap();
    // The copy is writable. Removals come after writes, so the last removal
    // fails after an executable replacement, a nested addition and a deletion.
    let permissions = protected.metadata().unwrap().permissions();
    fs::set_permissions(&protected, fs::Permissions::from_mode(0o555)).unwrap();
    let diff = f.export_history(
        r#"
echo replacement > binary
chmod -x binary
mkdir -p added/nested
echo new > added/nested/file
git add -- binary added/nested/file
git rm -q -- obsolete readonly/notes
git commit -qm 'second revision'
"#,
    );
    let head = f.git(&["rev-parse", "HEAD"]);
    let original = fs::read(f.root.join(".git/index")).unwrap();
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 2);
    let retry = f.cli().args(["diff", "latest"]).output().unwrap();
    fs::set_permissions(&protected, permissions).unwrap();
    assert!(log.contains("readonly/notes"), "{log}");
    for (path, text) in [
        ("notes", "original\n"),
        ("obsolete", "remove me\n"),
        ("readonly/notes", "original\n"),
        ("unrelated", "local edit\n"),
        ("untracked", "local addition\n"),
    ] {
        assert_eq!(
            fs::read_to_string(f.root.join(path)).unwrap(),
            text,
            "{path}"
        );
    }
    assert_eq!(fs::read(&tool).unwrap(), b"\0original\xff");
    assert_eq!(tool.metadata().unwrap().permissions().mode() & 0o777, 0o750);
    assert!(!f.root.join("added").exists());
    f.assert_git_unchanged(&head, &original);
    assert_eq!(
        f.git(&["status", "--porcelain"]),
        " M unrelated\n?? untracked"
    );
    assert!(f.ok(&["list"]).contains("2 commits"));
    assert!(retry.status.success(), "{retry:?}");
    assert_eq!(String::from_utf8(retry.stdout).unwrap().trim(), diff);
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_index_install_failure_restores_files_and_allows_the_same_apply() {
    struct ImmutableIndex<'a>(&'a Path);

    impl Drop for ImmutableIndex<'_> {
        fn drop(&mut self) {
            let cleared = Command::new("/usr/bin/chflags")
                .arg("nouchg")
                .arg(self.0)
                .status();
            if !std::thread::panicking() {
                assert!(cleared.unwrap().success());
            }
        }
    }

    let f = Fixture::new();
    let diff = f.export_history("echo unfinished >> notes");
    let head = f.git(&["rev-parse", "HEAD"]);
    let index = f.root.join(".git/index");
    let original = fs::read(&index).unwrap();
    let notes = f.root.join("notes");

    // The disposable repo can create and populate index.lock, but macOS
    // refuses to rename it over the immutable index at publication time.
    assert!(
        Command::new("/usr/bin/chflags")
            .arg("uchg")
            .arg(&index)
            .status()
            .unwrap()
            .success()
    );
    let guard = ImmutableIndex(&index);
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 2);
    drop(guard);
    assert!(log.contains("index"), "{log}");
    f.assert_git_unchanged(&head, &original);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "original\n");
    assert_eq!(f.ok(&["diff", "latest"]), diff);

    terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert_eq!(f.git(&["rev-parse", "HEAD^"]), head);
    assert_eq!(f.git(&["show", ":notes"]), "revised");
    assert_eq!(fs::read_to_string(notes).unwrap(), "revised\nunfinished\n");
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_ref_failure_restores_the_already_installed_index_and_files() {
    let f = Fixture::new();
    let diff = f.export_history("echo unfinished >> notes");
    let head = f.git(&["rev-parse", "HEAD"]);
    let original = fs::read(f.root.join(".git/index")).unwrap();
    // update-ref takes the branch lock in prepare, then appends its reflog
    // during commit. Deny only that last operation.
    let log = f.root.join(".git/logs/refs/heads/host-branch");
    let permissions = log.metadata().unwrap().permissions();
    fs::set_permissions(&log, fs::Permissions::from_mode(0o444)).unwrap();
    let output = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 2);
    fs::set_permissions(log, permissions).unwrap();
    assert!(
        output.contains("could not commit the Git ref transaction"),
        "{output}"
    );
    f.assert_git_unchanged(&head, &original);
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    assert_eq!(f.ok(&["diff", "latest"]), diff);
    terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_refuses_moved_head_without_consuming_the_export() {
    let f = Fixture::new();
    let diff = f.export_history("");
    // Switching to a different branch at the same object ID must also fail.
    let base = f.git(&["rev-parse", "HEAD"]);
    f.git(&["branch", "other-branch"]);
    f.git(&["symbolic-ref", "HEAD", "refs/heads/other-branch"]);
    terminal(
        f.cli().args(["apply", "latest", "--commits"]),
        "",
        b"y\n",
        2,
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]), base);
    assert_eq!(f.git(&["branch", "--show-current"]), "other-branch");
    f.git(&["symbolic-ref", "HEAD", "refs/heads/host-branch"]);
    f.git(&["commit", "-q", "--allow-empty", "-m", "host advanced"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    terminal(
        f.cli().args(["apply", "latest", "--commits"]),
        "",
        b"y\n",
        2,
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    let warning = f.ok(&["diff", "latest"]);
    assert!(warning.contains("Git branch or HEAD changed"), "{warning}");
    assert!(warning.ends_with(&diff), "{warning}");
    terminal(
        f.cli().args(["apply", "latest", "--files-only"]),
        "allow?",
        b"y\n",
        0,
    );
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "revised\n"
    );
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_reports_all_overlaps_in_diff_and_apply_without_changing_the_host() {
    let f = Fixture::new();
    let diff = f.export_history(
        r#"
echo updated >> unrelated
echo updated >> untracked
git commit -qm 'also edited locally' -- unrelated untracked
echo again >> unrelated
git commit -qm 'repeat edit' -- unrelated
"#,
    );
    let index = f.root.join(".git/index");
    let original = fs::read(&index).unwrap();
    assert_eq!(f.ok(&["diff", "latest"]), diff);
    assert_eq!(fs::read(&index).unwrap(), original);
    assert!(!f.root.join(".git/index.lock").exists());
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 2);
    for report in [&diff, &log] {
        for expected in [
            "unrelated: tracked host file has uncommitted content changes",
            "untracked: untracked host file",
            "git status",
            " --files-only`",
            "discards the saved commits",
        ] {
            assert_eq!(report.matches(expected).count(), 1, "{report}");
        }
        assert!(report.contains("also edited locally"), "{report}");
    }
    assert_eq!(fs::read(index).unwrap(), original);
    assert!(!f.root.join(".git/index.lock").exists());
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]), "1");
    for (path, content) in [
        ("notes", "original\n"),
        ("unrelated", "local edit\n"),
        ("untracked", "local addition\n"),
    ] {
        assert_eq!(fs::read_to_string(f.root.join(path)).unwrap(), content);
    }
    assert_eq!(f.ok(&["diff", "latest"]), diff);
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_refuses_a_staged_host_edit_and_leaves_the_index_intact() {
    let f = Fixture::new();
    let diff = f.export_history("");
    f.git(&["add", "--", "unrelated"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    let index = f.root.join(".git/index");
    let staged = fs::read(&index).unwrap();
    // A preview must neither use nor replace another process's index lock.
    let lock = f.root.join(".git/index.lock");
    fs::write(&lock, "busy").unwrap();
    let warning = f.ok(&["diff", "latest"]);
    assert_eq!(fs::read(&lock).unwrap(), b"busy");
    fs::remove_file(lock).unwrap();
    assert!(
        warning.contains("unrelated: staged host change"),
        "{warning}"
    );
    assert!(warning.ends_with(&diff), "{warning}");
    assert_eq!(fs::read(&index).unwrap(), staged);
    let log = terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 2);
    assert!(log.contains("unrelated: staged host change"), "{log}");
    assert_eq!(fs::read(index).unwrap(), staged);
    assert!(!f.root.join(".git/index.lock").exists());
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(f.git(&["show", ":unrelated"]), "local edit");
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    assert_eq!(f.ok(&["diff", "latest"]), warning);
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_replays_executable_binary_additions_and_deletions_without_host_hooks() {
    let f = Fixture::new();
    let diff = f.export_history(
        r#"
printf '\000raw\377\012' > 'tool binary'
chmod +x 'tool binary'
git add -- 'tool binary'
git rm -q -- notes
git commit -qm 'replace notes with a binary'
"#,
    );
    assert!(
        diff.contains("tool binary") && diff.contains("100755"),
        "{diff}"
    );
    let hooks = f.root.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    for name in [
        "pre-commit",
        "post-commit",
        "post-index-change",
        "reference-transaction",
    ] {
        let hook = hooks.join(name);
        fs::write(&hook, "#!/bin/sh\n: > \"$0.ran\"\nexit 1\n").unwrap();
        fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
    }
    terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert_eq!(fs::read_dir(hooks).unwrap().count(), 4, "host hook ran");
    assert_eq!(f.git(&["show", "HEAD^:notes"]), "revised");
    assert_eq!(f.git(&["ls-tree", "HEAD", "--", "notes"]), "");
    assert!(!f.root.join("notes").exists());
    let tool = f.root.join("tool binary");
    assert_eq!(fs::read(&tool).unwrap(), b"\0raw\xff\n");
    assert_ne!(tool.metadata().unwrap().permissions().mode() & 0o100, 0);
    assert_eq!(
        f.git(&[
            "ls-tree",
            "--format=%(objectmode)",
            "HEAD",
            "--",
            "tool binary"
        ]),
        "100755"
    );
    assert_eq!(
        f.git(&["rev-parse", "HEAD:tool binary"]),
        f.git(&["hash-object", "--no-filters", "--", "tool binary"])
    );
    assert_eq!(f.git(&["diff", "--cached", "--exit-code"]), "");
    f.assert_no_changes();
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_rejects_hidden_intermediate_files_and_retains_the_final_diff() {
    let f = Fixture::new();
    let diff = f.export_history(
        r#"
echo host-only-content > .env.local
git add --force -- .env.local
git commit -qm 'hidden intermediate file'
git rm -q -- .env.local
git commit -qm 'erase intermediate file'
"#,
    );
    assert!(diff.contains("+revised"), "{diff}");
    assert!(
        !diff.contains("host-only-content") && !diff.contains("first revision"),
        "{diff}"
    );
    rejected(
        f.cli()
            .args(["apply", "latest", "--commits"])
            .output()
            .unwrap(),
        "no Git commits",
    );
    assert_eq!(f.ok(&["diff", "latest"]), diff);
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]), "1");
    assert!(!f.root.join(".env.local").exists());
}

#[test]
#[ignore = "requires the approved Nix bundle in CAPOS_CODEX_TOOLS"]
fn history_keeps_intermediate_edits_when_the_final_tree_matches_the_baseline() {
    let f = Fixture::new();
    let diff = f.export_history(
        r#"
echo original > notes
git commit -qm 'revert revision' -- notes
"#,
    );
    for detail in ["first revision", "revert revision", "+revised", "-revised"] {
        assert!(diff.contains(detail), "{diff}");
    }
    let initial = f.git(&["rev-parse", "HEAD^{tree}"]);
    terminal(f.cli().args(["apply", "latest"]), "allow?", b"y\n", 0);
    assert_eq!(f.git(&["rev-parse", "HEAD^{tree}"]), initial);
    assert_eq!(f.git(&["rev-list", "--count", "HEAD"]), "3");
    assert_eq!(f.git(&["show", "HEAD^:notes"]), "revised");
    f.assert_no_changes();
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

#[path = "common/terminal.rs"]
mod terminal;

fn terminal(cmd: &mut Command, prompt: &str, reply: &[u8], code: i32) -> String {
    terminal::terminal_with(cmd, prompt, reply, code, || {})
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
        "[codex]\nprofile = 'review'\nbinary = '/bin/sh'",
        "[codex]\nprofile = 'review'\nsubscription = false",
        "[codex]\nprofile = 'review'\ntools = { bundle = '/tmp' }",
    ] {
        fs::write(f.root.join("capos.toml"), request).unwrap();
        let output = f.cli().arg("plan").output().unwrap();
        assert!(!output.status.success(), "{output:?}");
    }
}

#[test]
fn a_project_cannot_request_capabilities_outside_the_private_profile() {
    let f = Fixture::new();
    let policy = f.private.join("catalog.toml");
    let original = fs::read_to_string(&policy).unwrap();
    fs::write(&policy, original.replace("inherit_config = true", "")).unwrap();
    for key in [
        "tools",
        "inherit_config",
        "inherit_git_config",
        "export_commits",
    ] {
        fs::write(f.root.join("capos.toml"), format!("{REVIEW}{key} = true\n")).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), key);
    }
}

#[test]
fn git_access_requires_direct_tools_even_when_the_catalog_allows_it() {
    let f = Fixture::new();
    let policy = f.private.join("catalog.toml");
    let original = fs::read_to_string(&policy).unwrap();
    fs::write(
        policy,
        format!("{original}inherit_git_config=true\nexport_commits=true\n[codex.review.tools]\nbundle='/unavailable'\n"),
    )
    .unwrap();
    for key in ["inherit_git_config", "export_commits"] {
        fs::write(f.root.join("capos.toml"), format!("{REVIEW}{key} = true\n")).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), "tools");
    }
}

#[test]
fn expanding_a_project_request_invalidates_the_approved_wrapper() {
    let f = Fixture::new();
    for request in ["codex = ['review']", REVIEW] {
        fs::write(f.root.join("capos.toml"), request).unwrap();
        let plan = f.authorize();
        assert!(plan.contains("inherit_config=false"), "{plan}");
        let wrapper = PathBuf::from(f.ok(&["activate"])).join("capos-codex");
        fs::write(f.root.join("capos.toml"), WITH_CONFIG).unwrap();
        rejected(f.cli().arg("activate").output().unwrap(), "stale");
        rejected(
            f.command(&wrapper).arg("--check").output().unwrap(),
            "stale",
        );
        f.approve();
        rejected(
            f.command(&wrapper).arg("--check").output().unwrap(),
            "inactive wrapper",
        );
    }
}

#[test]
fn socket_tests_and_other_private_grants_stay_off_until_requested() {
    let f = Fixture::new();
    let policy = f.private.join("catalog.toml");
    let original = fs::read_to_string(&policy).unwrap();
    // Unused host bundles can be unavailable on this machine.
    let grants = "socket_tests=true\npty_tests=true";
    fs::write(
        policy,
        format!(
            r#"{original}{grants}
inherit_git_config=true
export_commits=true
[codex.review.tools]
bundle='/unavailable'
[claude.read]
command='claude'
binary='/bin/sh'
tty=false
{grants}
[claude.read.tools]
bundle='/unavailable'
"#
        ),
    )
    .unwrap();
    let codex = CLIENT.replace(
        r#"/usr/bin/grep -Fq 'model_reasoning_effort = "high"' "$CODEX_HOME/config.toml""#,
        r#"
test -z "${CARGO_TARGET_DIR-}"
test ! -e .git
if /usr/bin/grep -Eq 'model_reasoning_effort|cargo_test' "$CODEX_HOME/config.toml"; then exit 32; fi
"#,
    );
    fs::write(&f.binary, codex).unwrap();
    for project in [
        "codex=['review']\nclaude=['read']\n".to_owned(),
        format!("{REVIEW}[claude]\nprofile='read'\n"),
    ] {
        fs::write(f.root.join("capos.toml"), project).unwrap();
        let plan = f.authorize();
        assert!(plan.contains("inherit_config=false"), "{plan}");
        for extra in [
            "offline development tools",
            "MCP cargo_test",
            "socket_tests=true",
            "pty_tests=true",
            "export_commits=true",
            "inherit_git_config=true",
        ] {
            assert!(!plan.contains(extra), "{plan}");
        }
        f.ok(&["codex", "--profile", "review", "--check"]);
    }
}

#[test]
fn tool_grants_require_a_nix_store_output_outside_the_project() {
    let f = Fixture::new();
    fs::write(f.root.join("capos.toml"), format!("{REVIEW}tools = true\n")).unwrap();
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
        format!("{WITH_CONFIG}\n[claude]\nprofile = 'read'\n"),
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

#[test]
fn socket_tests_and_pty_tests_require_private_approved_tools() {
    let f = Fixture::new();
    let catalog = f.private.join("catalog.toml");
    for key in ["codex", "claude"] {
        let project = format!("{key} = ['test']\n");
        let profile = format!(
            "[{key}.test]\ncommand='{key}'\nbinary={:?}\ntty=false\n{}",
            f.binary,
            if key == "codex" {
                "subscription=true\nreview=false\n"
            } else {
                ""
            }
        );
        fs::write(&catalog, &profile).unwrap();
        fs::write(f.root.join("capos.toml"), &project).unwrap();
        assert!(!f.ok(&["plan"]).contains("MCP cargo_test"));
        fs::write(
            f.root.join("capos.toml"),
            format!("[{key}]\nprofile='test'\ntests=['ask','ask']\n"),
        )
        .unwrap();
        rejected(
            f.cli().arg("plan").output().unwrap(),
            "tests must be a table",
        );
        let request = format!("[{key}]\nprofile='test'\n[{key}.tests]\n");
        for (invalid, reason) in [
            ("pty='always'", "ask"),
            ("pty={ask={}}", "capos.toml"),
            ("socket=true", "capos.toml"),
            ("orbstack='ask'", "capos.toml"),
        ] {
            fs::write(f.root.join("capos.toml"), format!("{request}{invalid}\n")).unwrap();
            rejected(f.cli().arg("plan").output().unwrap(), reason);
        }
        for grant in ["socket_tests", "pty_tests"] {
            fs::write(
                f.root.join("capos.toml"),
                format!("{project}{grant}=true\n"),
            )
            .unwrap();
            rejected(f.cli().arg("plan").output().unwrap(), grant);
            let capability = grant.strip_suffix("_tests").unwrap();
            fs::write(
                f.root.join("capos.toml"),
                format!("{request}{capability}='ask'\n"),
            )
            .unwrap();
            rejected(f.cli().arg("plan").output().unwrap(), capability);
            fs::write(f.root.join("capos.toml"), &project).unwrap();
            fs::write(&catalog, format!("{profile}{grant}=true\n")).unwrap();
            rejected(f.cli().arg("plan").output().unwrap(), grant);
            fs::write(&catalog, &profile).unwrap();
        }
    }
}

#[test]
#[ignore = "requires CAPOS_CODEX_TOOLS and macOS Seatbelt"]
fn socket_tests_expose_only_a_request_bridge_to_both_clients() {
    check_test_bridge(true, false);
    check_test_bridge(false, true);
    check_test_bridge(true, true);
}

fn check_test_bridge(sockets: bool, pty: bool) {
    let f = Fixture::new();
    let bundle = PathBuf::from(std::env::var_os("CAPOS_CODEX_TOOLS").unwrap());
    let claude = f.tmp.path().join("claude");
    let direct_tools = sockets && pty;
    let socket_result = if sockets {
        "socket tests disabled during --check"
    } else {
        "socket_tests not enabled"
    };
    let pty_result = if pty {
        "PTY tests disabled during --check"
    } else {
        "pty_tests not enabled"
    };
    let bridge = r#"
request='{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"cargo_test","arguments":{"args":["--test","proxy"]}}}'
answer=$(echo "$request" | '@CLI@' test-mcp "$socket")
case "$answer" in *'@SOCKET_RESULT@'*) ;; *) echo "$answer" >&2; exit 23;; esac
request='{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"cargo_test","arguments":{"args":["--test","terminal"],"pty":true}}}'
answer=$(echo "$request" | '@CLI@' test-mcp "$socket")
case "$answer" in *'@PTY_RESULT@'*) ;; *) echo "$answer" >&2; exit 25;; esac
"#
    .replace("@CLI@", env!("CARGO_BIN_EXE_capos"))
    .replace("@SOCKET_RESULT@", socket_result)
    .replace("@PTY_RESULT@", pty_result);
    let codex_client = CLIENT.replace(
        "echo revised > notes",
        &format!(
            r#"
socket=$(/usr/bin/sed -n 's/^args = \["test-mcp", "\(.*\)"\]$/\1/p' "$CODEX_HOME/config.toml")
test -n "$socket"
/usr/bin/grep -Fq 'tools.cargo_test.approval_mode = "approve"' "$CODEX_HOME/config.toml"
if test {direct_tools} = true; then
    test -n "$CARGO_TARGET_DIR"
else
    test -z "${{CARGO_TARGET_DIR-}}"
    test ! -e .git
fi
test "$(/usr/bin/grep -Fc 'omit pty' "$CODEX_HOME/AGENTS.md")" = {socket_count}
test "$(/usr/bin/grep -Fc 'pty=true' "$CODEX_HOME/AGENTS.md")" = {pty_count}
{bridge}"#,
            socket_count = usize::from(sockets),
            pty_count = usize::from(pty)
        ),
    );
    let claude_client = CLAUDE_CLIENT.replace(
        "test \"$1\" = --safe-mode",
        &format!(
            r#"
test "$1" = --restricted
test ! -e CLAUDE.md && test ! -e .mcp.json
case " $* " in *' --tools Read,Glob,Grep '*) ;; *) exit 24;; esac
for arg in "$@"; do
    case "$arg" in
        *tests.sock*) socket=${{arg#*'"test-mcp","'}}; socket=${{socket%%'"'*}} ;;
    esac
done
{bridge}"#
        ),
    );
    fs::write(&f.binary, codex_client).unwrap();
    fs::write(&claude, claude_client).unwrap();
    fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(f.root.join("CLAUDE.md"), "untrusted").unwrap();
    fs::write(f.root.join(".mcp.json"), "untrusted").unwrap();
    let catalog = f.private.join("catalog.toml");
    let policy = fs::read_to_string(&catalog).unwrap();
    let grants = "socket_tests=true\npty_tests=true";
    fs::write(
        catalog,
        format!(
            r#"{policy}
{grants}
[codex.review.tools]
bundle={bundle:?}
[claude.read]
command='claude'
binary={claude:?}
tty=false
{grants}
[claude.read.tools]
bundle={bundle:?}
"#
        ),
    )
    .unwrap();
    let project = f.root.join("capos.toml");
    let mut requests = String::new();
    if sockets {
        requests.push_str("socket='ask'\n");
    }
    if pty {
        requests.push_str("pty='ask'\n");
    }
    fs::write(
        project,
        format!("{WITH_CONFIG}tools={direct_tools}\n[codex.tests]\n{requests}[claude]\nprofile='read'\n[claude.tests]\n{requests}"),
    )
    .unwrap();
    let plan = f.authorize();
    assert_eq!(
        plan.contains("offline development tools"),
        direct_tools,
        "{plan}"
    );
    assert_eq!(
        plan.matches("socket_tests=true").count(),
        usize::from(sockets) * 2
    );
    assert_eq!(plan.matches("pty_tests=true").count(), usize::from(pty) * 2);
    assert_eq!(
        plan.matches("newly allocated PTYs").count(),
        usize::from(pty) * 2
    );
    assert_eq!(plan.matches("confirm each run").count(), 2);
    for (client, profile) in [("codex", "review"), ("claude", "read")] {
        f.ok(&[client, "--profile", profile, "--check"]);
    }
    f.assert_no_changes();
}

fn interactive_shell(shell: &str, bundle: Option<PathBuf>) {
    let f = Fixture::new();
    let mut policy = "[shell.dev]\nauto_enter = true\n".to_owned();
    if let Some(bundle) = &bundle {
        policy.push_str(&format!("[shell.dev.tools]\nbundle = {bundle:?}\n"));
    }
    fs::write(f.private.join("catalog.toml"), policy).unwrap();
    fs::write(
        f.root.join("capos.toml"),
        format!(
            "[shell]\nprofile = 'dev'\nauto_enter = true\ntools = {}\n",
            bundle.is_some()
        ),
    )
    .unwrap();
    fs::write(f.root.join(".env"), "private").unwrap();
    f.authorize();
    let bin = PathBuf::from(f.ok(&["activate"]));
    let log = terminal(
        f.cli()
            .current_dir(f.root.join("src"))
            .env("HOST_SECRET", "private")
            .args(["shell", shell, "--project", "..", "--activation"])
            .arg(bin.file_name().unwrap()),
        "[capOS]",
        b"/bin/sh -c 'test -z \"$HOST_SECRET\" && test \"$CAPOS_SANDBOX\" = 1 && test ! -e ../.env && test -f ../notes && echo edited > ../notes'; exit 0\r",
        0,
    );
    assert!(log.contains("saved change set"), "{log}");
    assert_eq!(
        fs::read_to_string(f.root.join("notes")).unwrap(),
        "original\n"
    );
    assert!(f.ok(&["diff", "latest"]).contains("+edited"));
    f.ok(&["revoke"]);
    rejected(
        f.cli().args(["diff", "latest"]).output().unwrap(),
        "not approved",
    );
}

#[test]
fn interactive_shell_zsh_saves_only_for_review() {
    interactive_shell("zsh", None);
}

#[test]
#[ignore = "requires CAPOS_CODEX_TOOLS with fish"]
fn interactive_shell_fish_saves_only_for_review() {
    interactive_shell(
        "fish",
        Some(std::env::var_os("CAPOS_CODEX_TOOLS").unwrap().into()),
    );
}
