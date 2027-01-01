//! These tests stop at the VM boundary. Actual wrapper execution is covered
//! by the platform smoke test with an isolated HOME.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

use review::terminal;

const PROJECT: &str = r#"[apps.show]
cwd = "src"
[apps.show.workspace]
src = "ro"
"#;

// NixOS supplies coreutils through PATH. The VM helper starts with a
// cleared environment, so resolve these tools before spawning the CLI.
fn host_tool(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(name))
        .find(|path| path.is_absolute() && path.is_file())
        .unwrap_or_else(|| panic!("missing {name} in PATH"))
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    private: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // The sandbox's TMPDIR can contain the access mode name.
        let tmp = tempfile::Builder::new()
            .prefix("scratch-")
            .tempdir()
            .unwrap();
        let root = tmp.path().join("project's files");
        let private = tmp.path().join("user's data");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir(&private).unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.join("capos.toml"), PROJECT).unwrap();
        let image = tmp.path().join("image");
        fs::create_dir_all(image.join("bin")).unwrap();
        symlink(host_tool("cat"), image.join("bin/cat")).unwrap();
        fs::write(
            private.join("catalog.toml"),
            format!(
                r#"
helper = "/bin/sh"
libkrun = "/bin/sh"
[apps.show]
command = "profile-show"
entry = "/bin/cat"
rootfs = "{}"
workspace = "src"
access = "scratch"
arguments = "paths"
"#,
                image.display()
            ),
        )
        .unwrap();
        Self {
            _tmp: tmp,
            root,
            private,
        }
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
        cmd.current_dir(&self.root)
            .arg("--config-dir")
            .arg(&self.private);
        cmd
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cli().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    }

    fn approve(&self) -> PathBuf {
        let plan = self.ok(&["plan"]);
        self.ok(&[
            "approve",
            "--fingerprint",
            plan.split_whitespace().last().unwrap(),
        ]);
        let bin = PathBuf::from(self.ok(&["activate"]));
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o700
        );
        bin.join("profile-show")
    }
}

fn rejected(out: Output, why: &str) {
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains(why),
        "{out:?}"
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn interactive_approval_shows_the_whole_plan_and_requires_explicit_consent() {
    let f = Fixture::https();
    let plan = f.ok(&["plan", "--app", "local"]);
    assert!(plan.contains("Approval  not approved") && plan.contains("capos approve"));
    assert!(plan.contains("Approval covers the entire project"));
    let fingerprint = plan
        .lines()
        .last()
        .unwrap()
        .strip_prefix("fingerprint ")
        .unwrap();
    assert_eq!(fingerprint.len(), 64);
    assert!(f.ok(&["plan", "--full"]).ends_with(fingerprint));
    rejected(
        f.cli().arg("approve").output().unwrap(),
        "requires a terminal",
    );
    rejected(
        f.cli()
            .args(["approve", "--fingerprint", &fingerprint[..12]])
            .output()
            .unwrap(),
        "full fingerprint",
    );

    let confirm = |reply: &[u8], code| {
        terminal::terminal_with(f.cli().arg("approve"), "[y/N]", reply, code, || {})
    };
    let log = confirm(b"\n", 2);
    assert!(log.contains("approval cancelled"));
    assert!(log.contains(&fingerprint[..12]) && !log.contains(fingerprint));
    assert!(log.contains("local as profile-local") && log.contains("packages.example.org"));
    rejected(f.cli().arg("activate").output().unwrap(), "not approved");
    assert!(confirm(b"yes\n", 0).contains("Approved"));
    assert!(f.ok(&["plan"]).contains("Approval  approved"));
    let bin = f.ok(&["activate"]);
    assert!(confirm(b"n\n", 2).contains("Reapproval invalidates"));
    assert_eq!(f.ok(&["activate"]), bin);
}

#[test]
fn interactive_approval_rechecks_the_plan_after_confirmation() {
    let f = Fixture::new();
    f.approve();
    let log = terminal::terminal_with(f.cli().arg("approve"), "[y/N]", b"y\n", 2, || {
        fs::write(f.root.join("capos.toml"), PROJECT.replace("ro", "scratch")).unwrap();
    });
    assert!(log.contains("changed since plan"), "{log}");
    assert!(f.ok(&["plan"]).contains("Approval  stale"));
    rejected(f.cli().arg("activate").output().unwrap(), "stale");
}

#[test]
fn revocation_and_reapproval_do_not_reactivate_old_shells() {
    let f = Fixture::new();
    rejected(f.cli().arg("activate").output().unwrap(), "not approved");
    let old = f.approve();
    let call = |dir: &std::path::Path| Command::new(&old).current_dir(dir).output().unwrap();
    rejected(call(&f.private), "outside approved project");
    f.ok(&["revoke"]);
    rejected(call(&f.root), "not approved");
    let new = f.approve();
    assert_ne!(old, new);
    rejected(call(&f.root), "inactive wrapper");
    let policy = f.private.join("catalog.toml");
    fs::write(
        &policy,
        fs::read_to_string(&policy)
            .unwrap()
            .replace(r#"access = "scratch""#, r#"access = "ro""#),
    )
    .unwrap();
    rejected(
        Command::new(new).current_dir(&f.root).output().unwrap(),
        "stale",
    );
}

#[test]
fn changed_request_and_replaced_directories_invalidate_approval() {
    let f = Fixture::new();
    let fingerprint = f.ok(&["plan"]);
    f.approve();
    fs::write(f.root.join("capos.toml"), PROJECT.replace("ro", "scratch")).unwrap();
    rejected(
        f.cli()
            .args([
                "approve",
                "--fingerprint",
                fingerprint.split_whitespace().last().unwrap(),
            ])
            .output()
            .unwrap(),
        "changed",
    );
    rejected(f.cli().arg("activate").output().unwrap(), "stale");
    fs::write(f.root.join("capos.toml"), PROJECT).unwrap();
    fs::rename(f.root.join("src"), f.root.join("old")).unwrap();
    fs::create_dir(f.root.join("src")).unwrap();
    rejected(f.cli().arg("activate").output().unwrap(), "stale");
    f.approve();
    let moved = f.root.with_file_name("moved");
    fs::rename(&f.root, &moved).unwrap();
    rejected(
        f.cli()
            .current_dir(&moved)
            .arg("activate")
            .output()
            .unwrap(),
        "not approved",
    );
    fs::create_dir(&f.root).unwrap();
    for name in ["src", "capos.toml"] {
        fs::rename(moved.join(name), f.root.join(name)).unwrap();
    }
    rejected(f.cli().arg("activate").output().unwrap(), "stale");
}

#[test]
fn policy_denies_ambiguous_or_broader_requests() {
    let f = Fixture::new();
    let request = f.root.join("capos.toml");
    for (bad, why) in [
        (PROJECT.replace("ro", "review"), "exceeds"),
        (
            PROJECT.replace("show", "\"../show\""),
            "invalid project app",
        ),
        (
            PROJECT.replace("cwd =", "entry = '/bin/sh'\ncwd ="),
            "unknown field",
        ),
        (
            PROJECT.replace("cwd =", "environment = ['PATH']\ncwd ="),
            "environment not granted",
        ),
    ] {
        fs::write(&request, bad).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), why);
    }
    fs::write(request, PROJECT).unwrap();
    let plan = f.ok(&["plan", "--app", "show", "--", "hidden.txt"]);
    assert!(!plan.contains("hidden.txt"));
    for arg in ["../outside", "/etc/passwd", "--help"] {
        rejected(
            f.cli()
                .args(["plan", "--app", "show", "--", arg])
                .output()
                .unwrap(),
            "arguments outside",
        );
    }
    f.approve();
    fs::write(f.private.join("profile-show"), "conflict").unwrap();
    rejected(
        f.cli()
            .arg("activate")
            .env("PATH", &f.private)
            .output()
            .unwrap(),
        "exists in PATH",
    );
    fs::rename(f.root.join("src"), f.root.join("real")).unwrap();
    symlink("real", f.root.join("src")).unwrap();
    rejected(f.cli().arg("activate").output().unwrap(), "non-symlink");
}

const HTTPS_POLICY: &str = r#"
[apps.show.https]
name = "registry"
url = "https://Packages.example.org:443/pkg"
methods = ["GET", "HEAD"]
"#;

const HTTPS_REQUEST: &str = r#"
[apps.show.https]
name = "registry"
prefix = "/pkg/public"
methods = ["GET"]
"#;

impl Fixture {
    fn https() -> Self {
        let f = Self::new();
        let path = f.private.join("catalog.toml");
        let policy = fs::read_to_string(&path).unwrap() + HTTPS_POLICY;
        // Same catalog ceiling, but only one app requests network access.
        let other = policy[policy.find("[apps.show]").unwrap()..].replace("show", "local");
        fs::write(path, policy + &other).unwrap();
        fs::write(
            f.root.join("capos.toml"),
            format!(
                "{PROJECT}{HTTPS_REQUEST}{}",
                PROJECT.replace("show", "local")
            ),
        )
        .unwrap();
        f
    }
}

#[test]
fn app_https_plan_discloses_only_the_requested_scope_for_each_app() {
    let f = Fixture::https();
    let plan = f.ok(&["plan", "--app", "local"]);
    let (local, show) = plan.split_once("show as profile-show").unwrap();
    assert!(local.contains("local as profile-local") && local.contains("  offline"));
    assert!(!local.contains("https://"));
    assert!(show.contains("read-only"));
    assert!(show.contains("registry: destination https://packages.example.org/pkg/public/ [GET]"));
    assert!(show.contains("send readable data") && show.contains("URLs and headers"));
    assert!(!show.contains("  offline"));
}

#[test]
fn app_https_plan_rejects_unknown_or_broader_permissions() {
    let f = Fixture::new();
    let path = f.private.join("catalog.toml");
    let base = fs::read_to_string(&path)
        .unwrap()
        .replace(r#"access = "scratch""#, r#"access = "review""#);
    let project = f.root.join("capos.toml");
    let request = format!("{PROJECT}{HTTPS_REQUEST}");
    fs::write(&project, &request).unwrap();
    rejected(
        f.cli().arg("plan").output().unwrap(),
        "not granted by catalog",
    );
    for (policy, why) in [
        (HTTPS_POLICY.replace("https://", "http://"), "HTTPS URL"),
        (HTTPS_POLICY.replace("HEAD", "POST"), "GET and HEAD"),
        (HTTPS_POLICY.replace("GET", "HEAD"), "methods or prefix"),
        (HTTPS_POLICY.replace("/pkg", "/pkg?secret"), "HTTPS URL"),
        (HTTPS_POLICY.replace(":443", ":invalid"), "HTTPS URL"),
        (HTTPS_POLICY.replace(":443", ":99999"), "HTTPS URL"),
        (
            HTTPS_POLICY.replace("Packages", "user@Packages"),
            "HTTPS URL",
        ),
    ] {
        fs::write(&path, format!("{base}{policy}")).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), why);
    }
    fs::write(path, format!("{base}{HTTPS_POLICY}")).unwrap();
    for (bad, why) in [
        (request.replace("registry", "unknown"), "destination name"),
        (request.replace("GET", "POST"), "GET and HEAD"),
        (request.replace("\"GET\"", ""), "methods or prefix"),
        (request.replace("pkg/public", "pkgs"), "methods or prefix"),
        (request.replace("public", "../secret"), "methods or prefix"),
        (request.replace("public", "a%2fb"), "methods or prefix"),
        (
            request.replace("public", "public?secret"),
            "without a query",
        ),
        (request.replace("\"ro\"", "\"scratch\""), "read-only"),
        (request.replace("\"ro\"", "\"review\""), "read-only"),
        (format!("{request}ca = '/tmp/cert'"), "unknown field"),
        (
            format!("{request}url = 'https://other.example'"),
            "unknown field",
        ),
    ] {
        fs::write(&project, bad).unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), why);
    }
}

#[test]
fn app_https_requires_current_approval_and_rejects_even_one_batch_step() {
    let f = Fixture::https();
    let wrapper = f.approve();
    for steps in [vec!["--step", "[]"], vec!["--step", "[]", "--step", "[]"]] {
        rejected(
            f.cli()
                .args(["batch", "--app", "show"])
                .args(steps)
                .output()
                .unwrap(),
            "batch requires an offline app",
        );
    }
    let check = |why| {
        rejected(
            f.cli().args(["exec", "--app", "show"]).output().unwrap(),
            why,
        );
        rejected(
            Command::new(&wrapper)
                .current_dir(&f.root)
                .output()
                .unwrap(),
            why,
        );
    };
    for (file, from, to) in [
        (f.root.join("capos.toml"), "/pkg/public", "/pkg"),
        (f.private.join("catalog.toml"), "Packages", "Other"),
    ] {
        let contents = fs::read_to_string(&file).unwrap();
        fs::write(&file, contents.replace(from, to)).unwrap();
        check("stale");
        fs::write(file, contents).unwrap();
    }
    f.ok(&["revoke"]);
    check("not approved");
    f.approve();
    rejected(
        Command::new(wrapper).current_dir(&f.root).output().unwrap(),
        "inactive wrapper",
    );
}

#[test]
fn app_https_only_supplies_the_proxy_to_the_selected_app_and_its_wrapper() {
    let f = Fixture::https();
    let helper = f.private.join("helper");
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
proxy=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --control) control=$2 ;;
        --proxy-socket) proxy=$2 ;;
    esac
    shift
done
if [ -n "$proxy" ]; then
    test -S "$proxy" && test -s "$control/ca.pem" || exit 1
    echo https > "$control/stdout"
else
    test ! -e "$control/ca.pem"
    echo offline > "$control/stdout"
fi
echo 0 > "$control/exit"
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let policy = f.private.join("catalog.toml");
    let catalog = fs::read_to_string(&policy).unwrap().replace(
        "helper = \"/bin/sh\"",
        &format!("helper = \"{}\"", helper.display()),
    );
    fs::write(policy, catalog).unwrap();
    let wrapper = f.approve();
    assert_eq!(f.ok(&["exec", "--app", "show"]), "https");
    assert_eq!(f.ok(&["exec", "--app", "local"]), "offline");
    let out = Command::new(wrapper).current_dir(&f.root).output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"https\n");
    assert_eq!(
        f.ok(&["batch", "--app", "local", "--step", "[]"]),
        "offline"
    );
}

#[test]
fn cargo_cache_requires_both_grants_and_pins_the_compiler() {
    let f = Fixture::new();
    let project = f.root.join("capos.toml");
    let policy = f.private.join("catalog.toml");
    let request = PROJECT.replace("cwd =", "cargo_cache = true\ncwd =");
    fs::write(&project, &request).unwrap();
    rejected(f.cli().arg("plan").output().unwrap(), "cache not granted");
    let catalog = fs::read_to_string(&policy)
        .unwrap()
        .replace("arguments =", "cargo_cache = true\narguments =");
    fs::write(&policy, &catalog).unwrap();
    fs::write(&project, request.replace("\"ro\"", "\"scratch\"")).unwrap();
    rejected(f.cli().arg("plan").output().unwrap(), "requires /bin/cargo");
    let bin = f.private.parent().unwrap().join("image/bin");
    symlink("/bin/sh", bin.join("cargo")).unwrap();
    fs::write(bin.join("rustc"), "compiler").unwrap();
    fs::write(&policy, catalog.replace("/bin/cat", "/bin/cargo")).unwrap();
    fs::write(&project, PROJECT).unwrap();
    assert!(!f.ok(&["plan"]).contains("private Cargo target cache"));
    fs::write(&project, &request).unwrap();
    rejected(f.cli().arg("plan").output().unwrap(), "scratch");
    fs::write(&project, request.replace("\"ro\"", "\"scratch\"")).unwrap();
    assert!(f.ok(&["plan"]).contains("private Cargo target cache"));
    f.approve();
    fs::rename(bin.join("rustc"), bin.join("old-rustc")).unwrap();
    fs::write(bin.join("rustc"), "replacement").unwrap();
    rejected(f.cli().arg("activate").output().unwrap(), "stale");
}

#[test]
fn batch_checks_every_argument_list_before_starting_the_vm() {
    let f = Fixture::new();
    f.approve();
    for (second, why) in [
        (r#"["../outside"]"#, "arguments outside catalog policy"),
        (r#"["--help"]"#, "arguments outside catalog policy"),
        (r#"["a\u0000b"]"#, "step 2 contains a NUL"),
        (r#"[123]"#, "step 2 requires a JSON array"),
        (r#""private-value""#, "step 2 requires a JSON array"),
    ] {
        let output = f
            .cli()
            .args([
                "batch",
                "--app",
                "show",
                "--step",
                r#"["first"]"#,
                "--step",
                second,
            ])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(
            log.contains("step 2") && !log.contains("private-value"),
            "{log}"
        );
        rejected(output, why);
    }
    f.ok(&["revoke"]);
    rejected(
        f.cli()
            .args(["batch", "--app", "show", "--step", "[]"])
            .output()
            .unwrap(),
        "not approved",
    );
}

#[path = "common/review.rs"]
mod review;

fn simulated_review(deferred: bool, state: review::Approval) {
    let tmp = tempfile::tempdir().unwrap();
    let private = tmp.path();
    fs::create_dir(private.join("bin")).unwrap();
    symlink("/bin/sh", private.join("bin/sh")).unwrap();
    symlink(host_tool("cp"), private.join("bin/cp")).unwrap();
    let helper = private.join("helper");
    // A successful helper export lets the real CLI reach its review
    // prompt without needing a VM, an image or a hypervisor.
    fs::write(
        &helper,
        r#"#!/bin/sh
set -eu
while [ "$1" != --control ]; do shift; done
"${0%/*}/bin/cp" "${0%/*}/export.tar" "$2/changes/ws0.tar"
echo ok > "$2/packed"
echo 0 > "$2/exit"
"#,
    )
    .unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let mut archive = tar::Builder::new(fs::File::create(private.join("export.tar")).unwrap());
    let mut header = tar::Header::new_gnu();
    header.set_size(6);
    header.set_mode(0o644);
    archive
        .append_data(&mut header, "notes", &b"guest\n"[..])
        .unwrap();
    archive.finish().unwrap();
    review::check(
        &helper,
        std::path::Path::new("/bin/sh"),
        private,
        deferred,
        state,
    );
}

#[test]
fn revocation_while_reviewing_prevents_immediate_and_deferred_writes() {
    for deferred in [false, true] {
        for state in [review::Approval::Revoked, review::Approval::Replaced] {
            simulated_review(deferred, state);
        }
    }
}

#[test]
fn current_approval_permits_reviewed_edits() {
    for deferred in [false, true] {
        simulated_review(deferred, review::Approval::Current);
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod shell {
    use super::*;

    const POLICY: &str = "[shell.dev]\nauto_enter = true\n";
    const REQUEST: &str = "[shell]\nprofile = 'dev'\n";

    fn fixture(auto_enter: bool) -> Fixture {
        let f = Fixture::new();
        fs::write(f.private.join("catalog.toml"), POLICY).unwrap();
        let request = if auto_enter {
            format!("{REQUEST}auto_enter = true\n")
        } else {
            REQUEST.to_string()
        };
        fs::write(f.root.join("capos.toml"), request).unwrap();
        f
    }

    #[test]
    fn auto_entry_and_tools_need_separate_grants() {
        let f = fixture(true);
        fs::write(f.private.join("catalog.toml"), "[shell.dev]\n").unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), "shell.auto_enter");
        for (option, reason) in [
            ("tools = true", "shell.tools"),
            ("binary = '/bin/sh'", "unknown field"),
            ("auto_enter = 'yes'", "capos.toml"),
        ] {
            fs::write(f.root.join("capos.toml"), format!("{REQUEST}{option}")).unwrap();
            rejected(f.cli().arg("plan").output().unwrap(), reason);
        }
        fs::write(f.root.join("capos.toml"), "shell = ['dev', true]").unwrap();
        rejected(f.cli().arg("plan").output().unwrap(), "capos.toml");
    }

    #[test]
    fn manual_shell_never_activates_a_hook() {
        let f = fixture(false);
        let bin = f.approve().parent().unwrap().to_owned();
        assert!(!bin.join(".auto-shell").exists());
        let plan = f.ok(&["plan"]);
        assert!(plan.contains("auto_enter=false") && plan.contains("offline"));
        rejected(
            f.cli()
                .args(["shell", "--activation"])
                .arg(bin.file_name().unwrap())
                .output()
                .unwrap(),
            "automatic shell entry not granted",
        );
        rejected(
            f.cli().args(["shell", "fish"]).output().unwrap(),
            "bin/fish",
        );
        rejected(
            f.cli().args(["shell", "zsh"]).output().unwrap(),
            "requires a terminal",
        );
    }

    #[test]
    fn hook_is_bound_to_the_approved_project_and_token() {
        let f = fixture(true);
        let bin = f.approve().parent().unwrap().to_owned();
        assert!(bin.join(".auto-shell").is_file());
        assert!(f.ok(&["plan"]).contains("auto_enter=true"));
        let launch = |cwd: &std::path::Path| {
            f.cli()
                .current_dir(cwd)
                .args(["shell", "zsh", "--project"])
                .arg(&f.root)
                .arg("--activation")
                .arg(bin.file_name().unwrap())
                .output()
                .unwrap()
        };
        rejected(launch(&f.root.join("src")), "requires a terminal");
        rejected(launch(&f.private), "outside approved project");
        f.ok(&["revoke"]);
        rejected(launch(&f.root), "not approved");
        f.approve();
        rejected(launch(&f.root), "inactive wrapper");
        fs::write(f.root.join("capos.toml"), REQUEST).unwrap();
        rejected(launch(&f.root), "stale");
    }
}

#[test]
fn snapshot_requires_review_and_cannot_bypass_argument_or_generation_checks() {
    let f = Fixture::new();
    f.approve();
    let create = ["snapshot", "create", "--app", "show"];
    rejected(
        f.cli().args(create).output().unwrap(),
        "review access required",
    );
    let policy = f.private.join("catalog.toml");
    fs::write(
        &policy,
        fs::read_to_string(&policy)
            .unwrap()
            .replace("access = \"scratch\"", "access = \"review\""),
    )
    .unwrap();
    fs::write(
        f.root.join("capos.toml"),
        PROJECT.replace("\"ro\"", "\"review\""),
    )
    .unwrap();
    f.approve();
    let id = f.ok(&create);
    let branch = f.ok(&["snapshot", "fork", &id]);
    rejected(
        f.cli()
            .args(["snapshot", "run", &branch, "--", "--forbidden"])
            .output()
            .unwrap(),
        "arguments outside catalog policy",
    );
    rejected(
        f.cli()
            .args(["snapshot", "drop", "../project"])
            .output()
            .unwrap(),
        "invalid snapshot",
    );
    f.ok(&["revoke"]);
    f.approve();
    for action in ["restore", "review"] {
        rejected(
            f.cli()
                .args(["snapshot", action, &branch])
                .output()
                .unwrap(),
            "approval changed",
        );
    }
    f.ok(&["snapshot", "drop", &id]);
    f.ok(&["snapshot", "drop", &branch]);
    assert!(!f.private.join(format!("snapshot-{id}")).exists());
}

#[test]
fn environment_is_bound_to_input_project_and_approval_generation() {
    let f = Fixture::new();
    let create = ["env", "create", "--app", "show"];
    rejected(f.cli().args(create).output().unwrap(), "not approved");
    f.approve();
    let id = f.ok(&create);
    let run = ["env", "run", &id];
    rejected(
        f.cli().args(run).args(["--", "--other"]).output().unwrap(),
        "arguments outside catalog policy",
    );
    rejected(
        f.cli()
            .args(run)
            .args(["--project", "src"])
            .output()
            .unwrap(),
        "different environment project",
    );
    fs::write(f.root.join("src/new"), "change").unwrap();
    rejected(f.cli().args(run).output().unwrap(), "workspace changed");
    assert!(f.ok(&["env", "inspect", &id]).contains("stale"));
    fs::remove_file(f.root.join("src/new")).unwrap();
    f.ok(&["revoke"]);
    rejected(f.cli().args(run).output().unwrap(), "not approved");
    f.approve();
    rejected(f.cli().args(run).output().unwrap(), "approval changed");
    for _ in 0..2 {
        f.ok(&["env", "destroy", &id]);
    }
    rejected(
        f.cli().args(run).output().unwrap(),
        "cannot open environment",
    );
    rejected(
        f.cli()
            .args(["env", "destroy", "../project"])
            .output()
            .unwrap(),
        "invalid environment ID",
    );
}

#[test]
fn environment_interrupted_cleanup_leaves_evidence_and_prevents_reuse() {
    let f = Fixture::new();
    f.approve();
    let id = f.ok(&["env", "create", "--app", "show"]);
    let run = f.private.join(format!("env-{id}/run"));
    fs::create_dir(&run).unwrap();
    fs::write(run.join("scratch"), "/remaining/private-vm").unwrap();
    let inspect = f.ok(&["env", "inspect", &id]);
    assert!(inspect.contains("cleanup_unconfirmed") && inspect.contains("private-vm"));
    for op in ["run", "destroy"] {
        rejected(
            f.cli().args(["env", op, &id]).output().unwrap(),
            "private-vm",
        );
    }
    assert!(run.exists());
}
