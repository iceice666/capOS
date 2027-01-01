//! Structured result tests for `capos exec --result` that do not start a VM.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use capos::exec_result::{ErrorCode, ExecOutcome, Outcome};

fn capos() -> Command {
    Command::new(env!("CARGO_BIN_EXE_capos"))
}

fn sample_caller() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../probes/exec-result.py")
}

fn parse_result(path: &Path) -> ExecOutcome {
    ExecOutcome::parse(&std::fs::read(path).unwrap()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn validate(result: &Path, cli_status: i32) -> Output {
    Command::new("python3")
        .arg(sample_caller())
        .arg("--validate")
        .arg(result)
        .arg(cli_status.to_string())
        .output()
        .expect("python3 from the development shell must be runnable")
}

#[test]
fn unsupported_options_return_a_denied_result() {
    let temp = tempfile::tempdir().unwrap();
    let review_path = temp.path().join("not-a-workspace");
    let review = format!("ws={}", review_path.display());
    let cases: [(&str, Vec<&str>); 3] = [
        ("tty", vec!["--tty", "--", "true"]),
        ("app", vec!["--app", "demo", "--", "true"]),
        ("review", vec!["--review", &review, "--", "true"]),
    ];
    for (name, extra) in cases {
        let result = temp.path().join(format!("{name}.json"));
        let output = capos()
            .args(["exec", "--result"])
            .arg(&result)
            .args(extra)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{name}: {}", stderr(&output));
        let outcome = parse_result(&result);
        assert_eq!(outcome.outcome, Outcome::Denied, "{name}: {outcome:?}");
        assert_eq!(outcome.exit_code, None, "{name}: {outcome:?}");
        assert_eq!(outcome.error_code, Some(ErrorCode::Denied));
    }
}

#[test]
fn malformed_or_missing_workspaces_return_a_denied_result() {
    let temp = tempfile::tempdir().unwrap();
    for (name, spec) in [
        ("malformed", "without-an-equals-sign".to_string()),
        (
            "missing",
            format!("ws={}", temp.path().join("no-such-directory").display()),
        ),
    ] {
        let result = temp.path().join(format!("{name}.json"));
        let output = capos()
            .args(["exec", "--result"])
            .arg(&result)
            .args(["--workspace", &spec, "--", "true"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{name}: {}", stderr(&output));
        let outcome = parse_result(&result);
        assert_eq!(outcome.outcome, Outcome::Denied, "{name}: {outcome:?}");
        assert_eq!(outcome.exit_code, None);
        assert_eq!(outcome.error_code, Some(ErrorCode::Denied));
    }
}

#[test]
fn missing_vm_configuration_returns_an_environment_error() {
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("result.json");
    let output = capos()
        .args(["exec", "--result"])
        .arg(&result)
        .args(["--", "true"])
        .env_remove("CAPOS_LIBKRUN")
        .env_remove("CAPOS_ROOTFS")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let outcome = parse_result(&result);
    assert_eq!(outcome.outcome, Outcome::EnvironmentError, "{outcome:?}");
    assert_eq!(outcome.exit_code, None, "{outcome:?}");
    assert_eq!(outcome.error_code, Some(ErrorCode::EnvironmentFailed));
}

#[test]
fn helper_failure_returns_an_environment_error_without_an_exit_code() {
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("result.json");
    let output = capos()
        .args(["exec", "--result"])
        .arg(&result)
        .args(["--timeout", "10", "--", "true"])
        .env("CAPOS_LIBKRUN", "/nonexistent/capos-libkrun")
        .env("CAPOS_ROOTFS", "/nonexistent/capos-rootfs")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let outcome = parse_result(&result);
    assert_eq!(outcome.outcome, Outcome::EnvironmentError, "{outcome:?}");
    assert_eq!(outcome.exit_code, None, "{outcome:?}");
    assert_eq!(outcome.error_code, Some(ErrorCode::EnvironmentFailed));
    assert!(stderr(&output).contains("microVM"), "{}", stderr(&output));
}

#[test]
fn result_path_inside_a_workspace_is_refused_without_touching_it() {
    let temp = tempfile::tempdir().unwrap();
    let inside = temp.path().join("inside");
    std::fs::create_dir(&inside).unwrap();
    let original = b"keep this file\n";
    std::fs::write(inside.join("notes.txt"), original).unwrap();
    for (name, option) in [("workspace", "--workspace"), ("scratch", "--scratch")] {
        let output = capos()
            .args(["exec", "--result"])
            .arg(inside.join("notes.txt"))
            .args([option])
            .arg(format!("ws={}", inside.display()))
            .args(["--", "true"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{name}: {}", stderr(&output));
        assert_eq!(
            std::fs::read(inside.join("notes.txt")).unwrap(),
            original,
            "{name}: the result path was truncated"
        );
        assert!(stderr(&output).contains("outside workspace"), "{name}");
    }
}

#[test]
fn result_channel_refuses_directories_and_missing_parents() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("result-dir");
    std::fs::create_dir(&directory).unwrap();
    let output = capos()
        .args(["exec", "--result"])
        .arg(&directory)
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(directory.is_dir());

    let missing = temp.path().join("missing").join("result.json");
    let output = capos()
        .args(["exec", "--result"])
        .arg(&missing)
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(!missing.exists());
}

#[test]
fn sample_caller_rejects_missing_truncated_and_incompatible_results() {
    let temp = tempfile::tempdir().unwrap();
    let valid = temp.path().join("valid.json");
    std::fs::write(&valid, ExecOutcome::completed(0, 4).to_json()).unwrap();
    let output = validate(&valid, 0);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));

    let exit_seven = temp.path().join("exit-seven.json");
    std::fs::write(&exit_seven, ExecOutcome::completed(7, 4).to_json()).unwrap();
    assert_eq!(validate(&exit_seven, 7).status.code(), Some(7));
    assert_eq!(validate(&exit_seven, 0).status.code(), Some(2));

    let incomplete = temp.path().join("incomplete.json");
    std::fs::write(&incomplete, ExecOutcome::export_incomplete(4).to_json()).unwrap();
    assert_eq!(validate(&incomplete, 3).status.code(), Some(3));
    assert_eq!(validate(&incomplete, 0).status.code(), Some(2));

    let denied = temp.path().join("denied.json");
    std::fs::write(&denied, ExecOutcome::denied(4).to_json()).unwrap();
    assert_eq!(validate(&denied, 2).status.code(), Some(2));
    assert_eq!(validate(&denied, 0).status.code(), Some(2));

    let empty = temp.path().join("empty.json");
    std::fs::write(&empty, b"").unwrap();
    let truncated = temp.path().join("truncated.json");
    std::fs::write(&truncated, b"{\"version\":1,\"outcome\":\"completed\"").unwrap();
    let missing = temp.path().join("never-written.json");
    let version_two = temp.path().join("version-two.json");
    let complete = ExecOutcome::completed(0, 4).to_json();
    std::fs::write(
        &version_two,
        complete.replace("\"version\":1", "\"version\":2"),
    )
    .unwrap();
    let non_utf8 = temp.path().join("non-utf8.json");
    std::fs::write(&non_utf8, [0xff, 0xfe, 0x00]).unwrap();
    let zero_for_missing_exit = temp.path().join("zero-exit.json");
    std::fs::write(
        &zero_for_missing_exit,
        "{\"version\":1,\"outcome\":\"denied\",\"exit_code\":0,\"error_code\":\"denied\",\"duration_ms\":0}\n",
    )
    .unwrap();
    let fake_success = temp.path().join("fake-success.json");
    std::fs::write(
        &fake_success,
        "{\"version\":1,\"outcome\":\"completed\",\"exit_code\":0,\"error_code\":null,\"duration_ms\":0}\n",
    )
    .unwrap();

    for (name, path, status) in [
        ("empty", &empty, 0),
        ("truncated", &truncated, 0),
        ("missing", &missing, 0),
        ("version-two", &version_two, 0),
        ("non-utf8", &non_utf8, 0),
        ("zero-for-missing-exit", &zero_for_missing_exit, 0),
        ("fake-success-with-failed-cli", &fake_success, 1),
    ] {
        let output = validate(path, status);
        assert_ne!(output.status.code(), Some(0), "{name}: {}", stderr(&output));
        assert_eq!(output.status.code(), Some(2), "{name}: {}", stderr(&output));
    }
}

#[test]
fn sample_caller_wrapper_runs_capos_and_validates_the_result() {
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("result.json");
    let output = Command::new("python3")
        .arg(sample_caller())
        .arg(env!("CARGO_BIN_EXE_capos"))
        .arg("--workspace")
        .arg("malformed")
        .args(["--", "true"])
        .env("CAPOS_EXEC_RESULT", &result)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let outcome = parse_result(&result);
    assert_eq!(outcome.outcome, Outcome::Denied);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.error_code, Some(ErrorCode::Denied));
}

#[test]
fn hard_quotas_that_cannot_be_enforced_are_denied_before_vm_setup() {
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("meter.json");
    for name in ["host-rss", "processes", "control-total", "disk", "network"] {
        let output = capos()
            .args(["exec", "--resources", "--require-quota", name, "--result"])
            .arg(&result)
            .args(["--", "true"])
            .env_remove("CAPOS_ROOTFS")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let outcome = parse_result(&result);
        assert_eq!(outcome.version, 2);
        assert_eq!(outcome.outcome, Outcome::Denied);
        let r = outcome.resources.unwrap();
        assert_eq!(r.helper_elapsed_ms, None);
        assert_eq!(r.helper_sampled_peak_rss_bytes, None);
        assert_eq!(r.control_sampled_peak_bytes, None);
    }
}

#[test]
fn invalid_vm_configurations_fail_before_launch() {
    for (flag, min, max) in [
        ("--cpus", 1, 2),
        ("--ram-mib", 128, 4096),
        ("--timeout", 1, 600),
        ("--control-mib", 1, 512),
    ] {
        for invalid in [min - 1, max + 1] {
            let output = capos()
                .args(["exec", flag, &invalid.to_string(), "--", "true"])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2));
            assert!(
                stderr(&output).contains("invalid value"),
                "{}",
                stderr(&output)
            );
        }
    }
}
