//! Exercise the host's helper lifecycle without libkrun or a guest image.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use capos::handlers::vm::{VmConfig, VmExecutor};
use capos::handlers::{Error, Executor};

fn check_cleanup(script: &str, seconds: u64, expected: &str) {
    let fixture = tempfile::tempdir().unwrap();
    let helper = fixture.path().join("helper");
    let setup = r#"#!/bin/sh
set -eu
if [ "$#" = 0 ]; then exit 0; fi
while [ "$1" != --control ]; do shift; done
control=$2
test -f "$control/run.sh"
fixture=${0%/*}
echo "$$" > "$fixture/pid"
printf %s "${control%/*}" > "$fixture/scratch"
"#;
    fs::write(&helper, format!("{setup}{script}\n")).unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    // macOS may delay the first execution of a new helper for several
    // seconds. Let it do that before measuring a one-second deadline.
    assert!(
        std::process::Command::new(&helper)
            .status()
            .unwrap()
            .success()
    );
    let vm = VmExecutor::new(VmConfig {
        helper,
        libkrun: fixture.path().join("unused"),
        rootfs: fixture.path().to_owned(),
        cpus: 1,
        ram_mib: 512,
        timeout: Duration::from_secs(seconds),
    })
    .with_control_limit(1);

    let start = Instant::now();
    let error = vm.exec(&["true".into()], vec![]).unwrap_err();
    eprintln!("{error} (returned after {:?})", start.elapsed());
    let reason = match &error {
        Error::Failed(reason) | Error::TimedOut(reason) => reason,
        _ => panic!("{error}"),
    };
    let scratch = fs::read_to_string(fixture.path().join("scratch")).unwrap();
    assert!(!scratch.is_empty());
    if reason.contains("cannot kill helper") {
        assert!(!reason.contains("killed after"), "{error}");
        assert!(reason.contains("cleanup deferred"), "{error}");
        assert!(reason.contains(&scratch), "{error}");
        if seconds == 1 {
            assert!(reason.contains("timed out"), "{error}");
        } else {
            assert!(reason.contains(expected), "{error}");
        }
        // A signal-denying host leaves the helper alive until its natural
        // exit. Do not disturb the background reaper with a second wait.
        assert!(fs::symlink_metadata(&scratch).unwrap().is_dir());
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::path::Path::new(&scratch).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
    } else {
        assert!(reason.contains(expected), "{error}");
    }

    let pid: libc::pid_t = fs::read_to_string(fixture.path().join("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(pid > 0);
    // SAFETY: Poll only the recorded child and request no status buffer.
    let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    assert_eq!(result, -1, "helper still running or not reaped");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );

    assert_eq!(
        fs::symlink_metadata(scratch).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn timeout_reaps_the_helper_and_removes_scratch() {
    check_cleanup("exec sleep 4", 1, "killed after");
}

#[test]
fn missing_result_reaps_the_helper_and_removes_scratch() {
    check_cleanup("exit 7", 10, "ended without a result");
}

#[test]
fn control_limit_reaps_the_helper_and_removes_scratch() {
    check_cleanup(
        r#"printf '%1050000s' x > "$control/stdout"
exec sleep 4"#,
        10,
        "exceeded 1 MiB control limit",
    );
}
