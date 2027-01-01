//! Requires the optional guest-rootfs-npm image. Run with just macos-npm.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod common;

use std::fs;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use common::Upstream;
use sha2::{Digest, Sha512};

fn build(registry: &Upstream, resolved: &str) -> Output {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("example project");
    fs::create_dir(&project).unwrap();
    let ca = tmp.path().join("registry.pem");
    fs::write(&ca, registry.authority_pem.as_ref().unwrap()).unwrap();
    fs::write(
        project.join("package.json"),
        r#"{
        "name":"demo","version":"1.0.0",
        "dependencies":{"fixture":"1.0.0"},
        "scripts":{"build":"sh check.sh"}
    }"#,
    )
    .unwrap();
    fs::write(
        project.join("check.sh"),
        r#"
        set -eu
        test -f node_modules/fixture/offline-install
        test ! -e /ctl/ca.pem
        test -z "${HTTPS_PROXY:-}${HTTP_PROXY:-}${NODE_EXTRA_CA_CERTS:-}${NPM_TOKEN:-}"
        touch generated
        echo built-offline
    "#,
    )
    .unwrap();
    let integrity =
        base64::engine::general_purpose::STANDARD.encode(Sha512::digest(common::npm_package()));
    fs::write(project.join("package-lock.json"), format!(r#"{{
        "name":"demo","version":"1.0.0","lockfileVersion":3,
        "packages":{{
            "":{{"name":"demo","version":"1.0.0","dependencies":{{"fixture":"1.0.0"}}}},
            "node_modules/fixture":{{"version":"1.0.0","resolved":"{resolved}","integrity":"sha512-{integrity}","hasInstallScript":true}}
        }}
    }}"#)).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_capos"))
        .arg("npm-build")
        .arg(&project)
        .arg("--registry")
        .arg(format!("{}/pkg/", registry.origin))
        .arg("--registry-ca")
        .arg(ca)
        .args(["--credential", "bearer@env:NPM_TOKEN", "--timeout", "40"])
        .env("NPM_TOKEN", "local-test-only-token")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if resolved.ends_with("/paused.tgz") {
        let deadline = Instant::now() + Duration::from_secs(10);
        while registry.seen().is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        for file in ["package.json", "package-lock.json", "check.sh"] {
            fs::write(project.join(file), "changed after download began").unwrap();
        }
        registry.release();
    }
    let output = child.wait_with_output().unwrap();
    assert!(!project.join("generated").exists());
    assert!(!project.join("node_modules").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("local-test-only-token"));
    output
}

#[test]
#[ignore = "requires guest-rootfs-npm"]
fn downloads_through_the_granted_registry_then_runs_scripts_offline() {
    let registry = Upstream::https();
    let output = build(&registry, &format!("{}/pkg/download.tgz", registry.origin));
    assert!(
        output.status.success(),
        "{output:?} seen {:?}",
        registry.seen()
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("built-offline"));
    assert_eq!(
        registry.seen(),
        ["GET /pkg/download.tgz", "GET /pkg/fixture.tgz"]
    );
    for request in registry.requests() {
        assert_eq!(
            request.header("authorization"),
            Some("Bearer local-test-only-token")
        );
    }
}

#[test]
#[ignore = "requires guest-rootfs-npm"]
fn refuses_redirects_outside_the_prefix_and_ungranted_origins() {
    let registry = Upstream::https();
    let other = Upstream::https();
    let redirect = build(&registry, &format!("{}/pkg/redirect", registry.origin));
    assert_download_failed(&redirect);
    let foreign = build(&registry, &format!("{}/pkg/fixture.tgz", other.origin));
    assert!(!foreign.status.success());
    let log = String::from_utf8_lossy(&foreign.stderr);
    assert!(log.contains("outside the granted registry") && !log.contains("exec on executor"));
    assert_eq!(registry.seen(), ["GET /pkg/redirect"]);
    assert!(other.seen().is_empty());
}

fn assert_download_failed(output: &Output) {
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr)
            .matches("exec on executor")
            .count(),
        1,
        "{output:?}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("built-offline"));
}

#[test]
#[ignore = "requires guest-rootfs-npm"]
fn wrong_ca_or_corrupted_tarball_stops_before_the_build_vm() {
    let mut registry = Upstream::https();
    let url = format!("{}/pkg/fixture.tgz", registry.origin);
    let ca = registry
        .authority_pem
        .replace(Upstream::https().authority_pem.unwrap());
    let output = build(&registry, &url);
    assert_download_failed(&output);
    assert!(registry.seen().is_empty());

    registry.authority_pem = ca;
    let output = build(&registry, &format!("{}/pkg/corrupt.tgz", registry.origin));
    assert_download_failed(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("EINTEGRITY"),
        "{output:?}"
    );
    assert!(!registry.seen().is_empty());
}

#[test]
#[ignore = "requires guest-rootfs-npm"]
fn changing_both_manifests_and_sources_during_download_does_not_change_the_build() {
    let registry = Upstream::https();
    let output = build(&registry, &format!("{}/pkg/paused.tgz", registry.origin));
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("built-offline"));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr)
            .matches("exec on executor")
            .count(),
        3
    );
}
