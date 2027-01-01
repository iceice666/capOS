use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Option<Self> {
        let vm = super::vm_config()?;
        let f = Self(super::review::setup(&vm.helper, &vm.libkrun, &vm.rootfs));
        let plan = f.ok(&["plan", "--full"]);
        f.ok(&[
            "approve",
            "--fingerprint",
            plan.split_whitespace().last().unwrap(),
        ]);
        Some(f)
    }
    fn cli(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capos"));
        command
            .current_dir(self.0.path().join("project"))
            .arg("--config-dir")
            .arg(self.0.path().join("private"));
        command
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.cli().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    fn create(&self) -> String {
        self.ok(&["env", "create", "--app", "edit"])
    }
    fn inspect(&self, id: &str) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["env", "inspect", id])).unwrap()
    }
}

#[test]
fn environment_starts_clean_each_time_and_only_keeps_explicit_outputs() {
    let Some(f) = Fixture::new() else { return };
    let a = f.create();
    let b = f.create();
    assert_ne!(a, b);
    f.ok(&["env","run", &a,"--artifact","report", "--", "-ec", r#"echo guest > notes; touch local "$HOME/memo" "$TMPDIR/data" "$CARGO_TARGET_DIR/build"; cp notes /work/artifacts/report"#]);
    for id in [&b, &a] {
        assert_eq!(f.ok(&["env","run", id, "--", "-ec", r#"test ! -e local; test ! -e "$HOME/memo"; test ! -e "$TMPDIR/data"; test ! -e "$CARGO_TARGET_DIR/build"; test ! -e /work/artifacts; cat notes"#]),"host");
        assert_eq!(f.inspect(id)["state"], "ready");
        f.ok(&["env", "destroy", id]);
    }
    assert_eq!(
        fs::read(f.0.path().join("project/src/notes")).unwrap(),
        b"host\n"
    );
    assert!(f.ok(&["artifact", "list"]).contains(&a));
}

#[test]
fn environment_interrupt_stops_the_helper_before_releasing_the_lock() {
    let Some(f) = Fixture::new() else { return };
    let id = f.create();
    let mut child = f
        .cli()
        .args(["env", "run", &id, "--timeout", "12", "--", "-c", "sleep 30"])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let active = loop {
        let state = f.inspect(&id);
        if state["residue"]["helper"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        {
            break state;
        }
        if child.try_wait().unwrap().is_some() {
            panic!(
                "env run exited during startup: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        assert!(Instant::now() < deadline, "{state}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(active["state"], "busy");
    assert!(
        !f.cli()
            .args(["env", "destroy", &id])
            .output()
            .unwrap()
            .status
            .success()
    );
    // SAFETY: signal our own live CLI child only.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success() && String::from_utf8_lossy(&out.stderr).contains("owner interrupted"),
        "{out:?}"
    );
    assert!(!std::path::Path::new(active["residue"]["scratch"].as_str().unwrap()).exists());
    assert_eq!(f.inspect(&id)["state"], "ready");
    f.ok(&["env", "destroy", &id]);
}
