//! Host-only changeset cleanup, with a real terminal for confirmation.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

use std::fs::{self, File, Permissions};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use sha2::{Digest, Sha256};

#[path = "common/terminal.rs"]
mod terminal;

const PROMPT: &str = "Git history? [y/N]";
const CONFIRM: &[&str] = &["prune", "--expired", "--confirm"];

fn private_dir() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    fs::set_permissions(tmp.path(), Permissions::from_mode(0o700)).unwrap();
    tmp
}

fn cli(config: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
    cmd.arg("--config-dir").arg(config).args(args);
    cmd
}

fn path(config: &Path, id: &str) -> PathBuf {
    config.join(format!("changes-{id}"))
}

fn save(config: &Path, header: serde_json::Value) -> String {
    let bytes = format!("{header}\nprivate message\nprivate file contents");
    let id = format!("{:x}", Sha256::digest(&bytes));
    fs::write(path(config, &id), bytes).unwrap();
    id
}

fn old_format(config: &Path, target: &str) -> String {
    save(
        config,
        json!({"target":target, "approval":null, "baseline":"hash", "created":1}),
    )
}

#[test]
fn preview_covers_all_projects_but_only_expired_sets() {
    let tmp = private_dir();
    let config = tmp.path();
    let old = old_format(config, "/moved");
    let mut revoked = json!({
        "target":"/other\n\u{1b}project", "baseline":"hash", "created":2,
        "approval":{"project":"/other", "name":"edit", "token":"private token"},
        "codex":true, "incomplete":true, "commits":2, "history_bytes":16
    });
    let history = save(config, revoked.clone());
    revoked["created"] = json!(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    );
    let pending = save(config, revoked);
    let preview = cli(config, &["prune", "--expired"]).output().unwrap();
    assert!(preview.status.success(), "{preview:?}");
    let text = String::from_utf8(preview.stdout).unwrap();
    let bytes = [&old, &history].map(|id| path(config, id).metadata().unwrap().len());
    assert!(text.contains(&format!(
        "2 candidates, {} logical bytes",
        bytes[0] + bytes[1]
    )));
    assert!(text.contains(&old) && text.contains(&history) && !text.contains(&pending));
    assert!(text.contains("/other��project") && text.contains("1970-01-02 00:00:02 UTC"));
    assert!(text.contains("incomplete") && text.contains("2 commits"));
    for secret in [
        "private token",
        "private message",
        "private file contents",
        "\x1b",
    ] {
        assert!(!text.contains(secret));
    }
    let listing = cli(config, &["list"]).output().unwrap();
    let listing = String::from_utf8(listing.stdout).unwrap();
    assert!(listing.starts_with(&pending) && listing.contains("expires in"));
    assert!(listing.contains(&old) && listing.contains(&history));
    assert!(!listing.contains("private token"));
}

#[test]
fn pty_confirmation_shows_and_removes_exactly_the_previewed_sets() {
    let tmp = private_dir();
    let config = tmp.path();
    let old = old_format(config, "/moved");
    let history = save(
        config,
        json!({
            "target":"/other", "baseline":"hash", "created":2,
            "approval":{"project":"/other", "name":"edit", "token":"private token"},
            "codex":true, "incomplete":true, "commits":2, "history_bytes":16
        }),
    );
    let preview = cli(config, &["prune", "--expired"]).output().unwrap();
    let text = String::from_utf8(preview.stdout).unwrap();
    let log = terminal::terminal_with(&mut cli(config, CONFIRM), PROMPT, b"yes\n", 0, || {});
    let (selection, results) = log.split_once(PROMPT).unwrap();
    assert!(selection.contains("all projects") && selection.replace("\r\n", "\n").contains(&text));
    for id in [old, history] {
        assert!(results.contains(&format!("removed {id}")));
        assert!(!path(config, &id).exists());
    }
    assert!(cli(config, CONFIRM).output().unwrap().status.success());
}

#[test]
fn confirmation_requires_an_explicit_terminal_answer_and_expired_flag() {
    let tmp = private_dir();
    let config = tmp.path();
    assert!(cli(config, CONFIRM).output().unwrap().status.success());
    for args in [&["prune", "--confirm"][..], &["prune"]] {
        assert_eq!(cli(config, args).output().unwrap().status.code(), Some(2));
    }
    let id = old_format(config, "/old");
    assert_eq!(
        cli(config, CONFIRM).output().unwrap().status.code(),
        Some(2)
    );
    assert!(path(config, &id).exists());
    fs::set_permissions(config, Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        cli(config, &["prune", "--expired"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
}

#[test]
fn pty_confirmation_defaults_to_no_and_rejects_eof() {
    let tmp = private_dir();
    let config = tmp.path();
    let id = old_format(config, "/old");
    for reply in [b"\n".as_slice(), b"n\n", b"\x04"] {
        terminal::terminal_with(&mut cli(config, CONFIRM), PROMPT, reply, 2, || {});
        assert!(path(config, &id).exists());
    }
}

#[test]
fn pty_confirmed_batch_skips_busy_replaced_missing_and_modified_files() {
    let tmp = private_dir();
    let config = tmp.path();
    let [busy, replaced, missing, edited, linked, ok] =
        ["busy", "replaced", "missing", "edited", "linked", "ok"]
            .map(|name| old_format(config, name));
    let mut lock = None;
    let mut late = String::new();
    let log = terminal::terminal_with(&mut cli(config, CONFIRM), PROMPT, b"y\n", 3, || {
        let file = File::open(path(config, &busy)).unwrap();
        file.try_lock().unwrap();
        lock = Some(file);
        let replacement = config.join("replacement");
        fs::copy(path(config, &replaced), &replacement).unwrap();
        fs::rename(replacement, path(config, &replaced)).unwrap();
        fs::remove_file(path(config, &missing)).unwrap();
        fs::write(path(config, &edited), "changed in place").unwrap();
        fs::hard_link(path(config, &linked), config.join("other")).unwrap();
        late = old_format(config, "late");
    });
    for id in [&busy, &replaced, &missing, &edited, &linked] {
        assert!(log.contains(&format!("skipped {id}")), "{log}");
    }
    for id in [busy, replaced, edited, linked, late] {
        assert!(path(config, &id).exists());
    }
    assert!(log.contains(&format!("removed {ok}")) && !path(config, &ok).exists());
}

#[test]
fn suspect_files_and_unrelated_private_data_are_never_candidates() {
    let tmp = private_dir();
    let config = tmp.path();
    let damaged = "a".repeat(64);
    fs::write(path(config, &damaged), "damaged").unwrap();
    let malformed = save(config, json!({"target":"/bad","created":"private token"}));
    let hard = old_format(config, "/hard");
    fs::hard_link(path(config, &hard), config.join("alias")).unwrap();
    let sym = old_format(config, "/link");
    let original = config.join("original");
    fs::rename(path(config, &sym), &original).unwrap();
    symlink(&original, path(config, &sym)).unwrap();
    let future = save(
        config,
        json!({"target":"/future","baseline":"hash","created":u64::MAX}),
    );
    for name in ["catalog.toml", "cargo-cache", "changes-invalid"] {
        fs::write(config.join(name), "private data").unwrap();
    }
    let output = cli(config, CONFIRM).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = String::from_utf8(output.stderr).unwrap();
    for id in [damaged, malformed, hard, sym, future] {
        assert!(log.contains(&id) && path(config, &id).exists(), "{log}");
    }
    for reason in [
        "damaged",
        "invalid change set header",
        "hard link",
        "future",
        "0 candidates, 0 logical bytes",
    ] {
        assert!(log.contains(reason), "{log}");
    }
    assert!(!log.contains("private token"));
    for name in ["catalog.toml", "cargo-cache", "changes-invalid"] {
        assert!(!log.contains(name));
        assert_eq!(fs::read(config.join(name)).unwrap(), b"private data");
    }
}
