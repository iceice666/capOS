//! Exercise the same CLI race with a simulated export and a real VM.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

#[path = "terminal.rs"]
pub(super) mod terminal;

#[derive(Clone, Copy)]
pub enum Approval {
    Current,
    Revoked,
    Replaced,
}

pub fn setup(helper: &Path, libkrun: &Path, image: &Path) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let private = tmp.path().join("private");
    let notes = root.join("src/notes");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir(&private).unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&notes, "host\n").unwrap();
    fs::write(
        root.join("capos.toml"),
        "[apps.edit]\ncwd = \"src\"\nworkspace = { src = \"review\" }\n",
    )
    .unwrap();
    fs::write(
        private.join("catalog.toml"),
        format!(
            r#"helper = {}
libkrun = {}
[apps.edit]
command = "profile-edit"
entry = "/bin/sh"
rootfs = {}
workspace = "src"
access = "review"
arguments = "any"
"#,
            serde_json::to_string(helper).unwrap(),
            serde_json::to_string(libkrun).unwrap(),
            serde_json::to_string(image).unwrap(),
        ),
    )
    .unwrap();

    tmp
}

pub fn check(helper: &Path, libkrun: &Path, image: &Path, deferred: bool, approval: Approval) {
    let tmp = setup(helper, libkrun, image);
    let root = tmp.path().join("project");
    let private = tmp.path().join("private");
    let notes = root.join("src/notes");
    let cli = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
        cmd.current_dir(&root).arg("--config-dir").arg(&private);
        cmd
    };
    let ok = |args: &[&str]| {
        let out = cli().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let plan = ok(&["plan"]);
    let approve = || {
        ok(&[
            "approve",
            "--fingerprint",
            plan.split_whitespace().last().unwrap(),
        ])
    };
    approve();
    let mut cmd = cli();
    cmd.args(["exec", "--app", "edit"]);
    if deferred {
        cmd.arg("--defer");
    }
    cmd.args(["--", "-ec", "echo guest > notes"]);
    let id = if deferred {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let id = String::from_utf8(out.stderr)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("capos: saved change set "))
            .unwrap()
            .to_owned();
        assert_eq!(id.len(), 64);
        assert!(ok(&["diff", &id]).contains("+guest"));
        let short = &id[..12];
        assert!(ok(&["diff", short]).contains("+guest"));
        assert!(
            !cli()
                .args(["discard", short])
                .output()
                .unwrap()
                .status
                .success()
        );
        cmd = cli();
        cmd.args([
            "apply",
            if matches!(approval, Approval::Current) {
                short
            } else {
                "latest"
            },
        ]);
        Some(id)
    } else {
        None
    };

    let reason = match approval {
        Approval::Current => None,
        Approval::Revoked => Some("not approved"),
        Approval::Replaced => Some("project approval changed"),
    };
    let code = if reason.is_none() {
        0
    } else if deferred {
        2
    } else {
        3
    };
    let log = terminal::terminal_with(&mut cmd, "allow?", b"y\n", code, || {
        assert_eq!(fs::read_to_string(&notes).unwrap(), "host\n");
        if reason.is_some() {
            ok(&["revoke"]);
            if matches!(approval, Approval::Replaced) {
                approve();
            }
        }
    });
    assert!(log.contains("+guest"), "{log}");
    if let Some(reason) = reason {
        assert!(log.contains(reason), "{log}");
        if let Some(id) = &id {
            for action in ["diff", "apply"] {
                let out = cli().args([action, "latest"]).output().unwrap();
                assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stderr).contains(reason),
                    "{out:?}"
                );
            }
            ok(&["discard", id]);
        }
        assert_eq!(fs::read_to_string(notes).unwrap(), "host\n");
    } else {
        assert_eq!(fs::read_to_string(notes).unwrap(), "guest\n");
    }
    if let Some(id) = id {
        assert!(!private.join(format!("changes-{id}")).exists());
    }
}
