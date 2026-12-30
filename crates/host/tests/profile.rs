//! These tests stop at the VM boundary. Actual wrapper execution is covered
//! by the platform smoke test with an isolated HOME.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

const PROJECT: &str = r#"[apps.show]
cwd = "src"
[apps.show.workspace]
src = "ro"
"#;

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
        symlink("/bin/cat", image.join("bin/cat")).unwrap();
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

#[path = "common/terminal.rs"]
mod terminal;

impl Fixture {
    fn review() -> Self {
        let f = Self::new();
        let helper = f.private.join("helper");
        // A successful helper export lets the real CLI reach its review
        // prompt without needing a VM, an image or a hypervisor.
        fs::write(
            &helper,
            r#"#!/bin/sh
set -eu
while [ "$1" != --control ]; do shift; done
/bin/cp "${0%/*}/export.tar" "$2/changes/ws0.tar"
echo ok > "$2/packed"
echo 0 > "$2/exit"
"#,
        )
        .unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        let policy = f.private.join("catalog.toml");
        let catalog = fs::read_to_string(&policy)
            .unwrap()
            .replace(
                r#"helper = "/bin/sh""#,
                &format!(r#"helper = "{}""#, helper.display()),
            )
            .replace(r#"access = "scratch""#, r#"access = "review""#);
        fs::write(policy, catalog).unwrap();
        fs::write(
            f.root.join("capos.toml"),
            PROJECT.replace("\"ro\"", "\"review\""),
        )
        .unwrap();
        fs::write(f.root.join("src/notes"), "host\n").unwrap();
        let mut archive =
            tar::Builder::new(fs::File::create(f.private.join("export.tar")).unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_size(6);
        header.set_mode(0o644);
        archive
            .append_data(&mut header, "notes", &b"guest\n"[..])
            .unwrap();
        archive.finish().unwrap();
        f.approve();
        f
    }
}

#[test]
fn revocation_while_reviewing_prevents_immediate_and_deferred_writes() {
    for deferred in [false, true] {
        for reapprove in [false, true] {
            let f = Fixture::review();
            let args = if deferred {
                f.ok(&["exec", "--app", "show", "--defer"]);
                assert!(f.ok(&["diff", "latest"]).contains("+guest"));
                &["apply", "latest"][..]
            } else {
                &["exec", "--app", "show"][..]
            };
            let log = terminal::terminal_with(
                f.cli().args(args),
                "allow?",
                b"y\n",
                if deferred { 2 } else { 3 },
                || {
                    f.ok(&["revoke"]);
                    if reapprove {
                        f.approve();
                    }
                },
            );
            let reason = if reapprove {
                "project approval changed"
            } else {
                "not approved"
            };
            assert!(log.contains(reason), "{log}");
            assert_eq!(
                fs::read_to_string(f.root.join("src/notes")).unwrap(),
                "host\n"
            );
            if deferred {
                rejected(f.cli().args(["diff", "latest"]).output().unwrap(), reason);
                rejected(f.cli().args(["apply", "latest"]).output().unwrap(), reason);
            }
        }
    }
}

#[test]
fn current_approval_permits_reviewed_edits() {
    let f = Fixture::review();
    terminal::terminal_with(
        f.cli().args(["exec", "--app", "show"]),
        "allow?",
        b"y\n",
        0,
        || {},
    );
    assert_eq!(
        fs::read_to_string(f.root.join("src/notes")).unwrap(),
        "guest\n"
    );
}
