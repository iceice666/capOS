//! Requires the optional guest-rootfs-pip image. All HTTPS traffic is local.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
mod common;

use std::collections::BTreeMap;
use std::fs;
use std::process::{Command, Output};

use common::Upstream;
use sha2::{Digest, Sha256};

// Generate the two test wheels with the standard library. No build backend,
// index access or third-party package is needed on the host.
fn wheel(name: &str) -> Vec<u8> {
    let script = r#"
import io, sys, zipfile, hashlib, base64
name = sys.argv[1]
info = name + '-1.0.dist-info/'
deps = 'Requires-Dist: helper==1.0\n' if name == 'fixture' else ''
files = {
    name+'.py': b'value = 42\n',
    info+'METADATA': f'Metadata-Version: 2.1\nName: {name}\nVersion: 1.0\n{deps}\n'.encode(),
    info+'WHEEL': b'Wheel-Version: 1.0\nGenerator: capos-test\nRoot-Is-Purelib: true\nTag: py3-none-any\n',
}
buf = io.BytesIO()
with zipfile.ZipFile(buf, 'w') as archive:
    record = ''
    for path, data in files.items():
        archive.writestr(zipfile.ZipInfo(path), data)
        digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).decode().rstrip('=')
        record += f'{path},sha256={digest},{len(data)}\n'
    archive.writestr(zipfile.ZipInfo(info+'RECORD'), record + info+'RECORD,,\n')
sys.stdout.buffer.write(buf.getvalue())
"#;
    let out = Command::new("python3")
        .args(["-I", "-c", script, name])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    out.stdout
}

fn registry() -> (Upstream, String) {
    let mut files = BTreeMap::new();
    let mut lock = String::new();
    for name in ["fixture", "helper"] {
        let body = wheel(name);
        let file = format!("{name}-1.0-py3-none-any.whl");
        let index = format!("<!DOCTYPE html><a href='/pkg/simple/files/{file}'>{file}</a>");
        lock += &format!("{name}==1.0 --hash=sha256:{:x}\n", Sha256::digest(&body));
        files.insert(format!("/pkg/simple/{name}/"), index.into_bytes());
        files.insert(format!("/pkg/simple/files/{file}"), body);
    }
    (Upstream::https_files(files), lock)
}

fn build(registry: &Upstream, lock: &str) -> Output {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("wheel project");
    fs::create_dir(&project).unwrap();
    let ca = tmp.path().join("ca.pem");
    fs::write(&ca, registry.authority_pem.as_ref().unwrap()).unwrap();
    fs::write(project.join("requirements.lock"), lock).unwrap();
    let script = r#"
        set -eu
        test ! -e /ctl/ca.pem
        test -z "${HTTPS_PROXY:-}${HTTP_PROXY:-}${SSL_CERT_FILE:-}${REQUESTS_CA_BUNDLE:-}${PIP_TOKEN:-}"
        python3 -c 'import fixture, helper; assert fixture.value == helper.value == 42'
        touch built
        echo built-offline
    "#;
    fs::write(project.join("build.sh"), script).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_capos"))
        .arg("pip-build")
        .arg(&project)
        .arg("--registry")
        .arg(format!("{}/pkg/simple/", registry.origin))
        .arg("--registry-ca")
        .arg(ca)
        .args(["--credential", "bearer@env:PIP_TOKEN", "--timeout", "40"])
        .env("PIP_TOKEN", "host-only-pip-token")
        .output()
        .unwrap();
    assert!(!project.join("built").exists());
    assert!(!format!("{out:?}").contains("host-only-pip-token"));
    out
}

#[test]
#[ignore = "requires guest-rootfs-pip"]
fn hashed_wheels_rebuild_offline_without_credentials_or_shared_state() {
    let (registry, lock) = registry();
    for i in 1..=2 {
        let out = build(&registry, &lock);
        assert!(out.status.success(), "{out:?}, seen {:?}", registry.seen());
        assert!(String::from_utf8_lossy(&out.stdout).contains("built-offline"));
        assert_eq!(registry.seen().len(), 4 * i);
        for request in registry.requests() {
            assert_eq!(
                request.header("authorization"),
                Some("Bearer host-only-pip-token")
            );
        }
    }
}

#[test]
#[ignore = "requires guest-rootfs-pip"]
fn incomplete_wheelhouse_fails_offline_before_project_scripts() {
    let (registry, lock) = registry();
    let out = build(&registry, lock.lines().next().unwrap());
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && log.contains("pip verify (offline)"),
        "{out:?}"
    );
    assert!(!log.contains("pip build (offline)"));
    assert_eq!(registry.seen().len(), 2);
}

#[test]
#[ignore = "requires guest-rootfs-pip"]
fn wrong_wheel_digest_stops_during_download() {
    let (registry, _) = registry();
    let out = build(
        &registry,
        &format!("fixture==1.0 --hash=sha256:{}", "0".repeat(64)),
    );
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success() && !log.contains("pip verify (offline)"),
        "{out:?}"
    );
    assert_eq!(registry.seen().len(), 2);
}

#[test]
#[ignore = "requires guest-rootfs-pip"]
fn index_links_cannot_grant_another_path_or_origin() {
    let other = Upstream::https();
    let file = "fixture-1.0-py3-none-any.whl";
    for url in [
        format!("/private/{file}"),
        format!("{}/pkg/simple/{file}", other.origin),
    ] {
        let page = format!("<!DOCTYPE html><a href='{url}'>{file}</a>");
        let registry = Upstream::https_files(BTreeMap::from([(
            "/pkg/simple/fixture/".into(),
            page.into_bytes(),
        )]));
        let out = build(
            &registry,
            &format!("fixture==1.0 --hash=sha256:{}", "0".repeat(64)),
        );
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("pip verify (offline)"));
        assert_eq!(registry.seen(), ["GET /pkg/simple/fixture/"]);
        assert!(other.seen().is_empty());
    }
}
