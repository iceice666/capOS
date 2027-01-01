use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use capos::exec_result::{CONTROLLED_VERSION, ExecOutcome, Outcome};
use serde_json::{Value, json};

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

struct Channel(BufReader<UnixStream>);

impl Channel {
    fn command(f: &Fixture, env: &str, timeout: &str) -> (Command, Self) {
        let (client, socket) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(25)))
            .unwrap();
        let mut cmd = f.cli();
        cmd.args([
            "env",
            "run",
            env,
            "--timeout",
            timeout,
            "--control-fd",
            &socket.as_raw_fd().to_string(),
        ]);
        // SAFETY: only clear CLOEXEC for our socket in the forked child.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(socket.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        (cmd, Self(BufReader::new(client)))
    }

    fn start(f: &Fixture, env: &str, script: &str) -> (Child, Self, String) {
        let (mut cmd, mut channel) = Self::command(f, env, "20");
        let child = cmd
            .args(["--", "-ec", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(cmd);
        let id = channel.started(env);
        (child, channel, id)
    }

    fn event(&mut self, name: &str) -> Value {
        let mut line = String::new();
        self.0.read_line(&mut line).unwrap();
        assert!(line.ends_with('\n'), "expected {name}, got {line:?}");
        let event: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["event"], name, "{event}");
        event
    }

    fn started(&mut self, env: &str) -> String {
        let id = self.event("started")["process"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(id.starts_with(&format!("{env}:")));
        id
    }

    fn cancel(&mut self, id: &str) {
        writeln!(self.0.get_mut(), "{}", json!({"cancel":id})).unwrap();
    }

    fn finish(mut self, process: Option<&str>) -> ExecOutcome {
        let event = self.event("finished");
        assert_eq!(event["process"], json!(process));
        let result = ExecOutcome::parse(event["result"].to_string().as_bytes()).unwrap();
        assert_eq!(result.version, CONTROLLED_VERSION);
        let mut rest = Vec::new();
        self.0.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "unexpected trailing event {rest:?}");
        result
    }
}

#[test]
fn controlled_streams_transfer_binary_data_until_eof_without_parsing_guest_json() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut child, channel, id) = Channel::start(
        &f,
        &env,
        r#"printf ready; printf '{"event":"finished"}\n' >&2; tee /proc/self/fd/2; exit 23"#,
    );
    let mut ready = [0; 5];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready");
    let mut stdin = child.stdin.take().unwrap();
    let sender = std::thread::spawn(move || stdin.write_all(&super::common::megabytes(5)));
    let output = child.wait_with_output().unwrap();
    sender.join().unwrap().unwrap();
    assert_eq!(output.status.code(), Some(23));
    let data = super::common::megabytes(5);
    assert!(output.stdout == data);
    assert!(
        output
            .stderr
            .strip_prefix(b"{\"event\":\"finished\"}\n")
            .unwrap()
            == data
    );
    assert_eq!(channel.finish(Some(&id)).exit_code, Some(23));
}

#[test]
fn controlled_cancel_only_targets_the_current_run_and_reaps_its_vm() {
    let Some(f) = Fixture::new() else { return };
    let a = f.create();
    let b = f.create();
    let (old, channel, stale) = Channel::start(&f, &a, "exit 0");
    assert!(old.wait_with_output().unwrap().status.success());
    assert_eq!(channel.finish(Some(&stale)).exit_code, Some(0));
    let (mut child, mut channel, id) = Channel::start(&f, &a, "sleep 90 & echo ready; wait");
    let mut ready = [0; 6];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready\n");
    let state = f.inspect(&a);
    let helper = state["residue"]["helper"].as_str().unwrap();
    let (mut other, peer, foreign) = Channel::start(&f, &b, "read line; exit 7");
    for invalid in [&stale, foreign.as_str(), helper] {
        channel.cancel(invalid);
        channel.event("rejected");
    }
    channel.cancel(&id);
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
    assert_eq!(channel.finish(Some(&id)).outcome, Outcome::Cancelled);
    // SAFETY: signal 0 only checks existence; never signal a recycled PID.
    assert_eq!(unsafe { libc::kill(helper.parse().unwrap(), 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert!(!std::path::Path::new(state["residue"]["scratch"].as_str().unwrap()).exists());
    assert_eq!(f.inspect(&a)["state"], "ready");
    other.stdin.take().unwrap().write_all(b"done\n").unwrap();
    assert_eq!(other.wait_with_output().unwrap().status.code(), Some(7));
    assert_eq!(peer.finish(Some(&foreign)).exit_code, Some(7));
}

#[test]
fn controlled_exit_racing_cancellation_has_one_terminal_event() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut child, mut channel, id) = Channel::start(&f, &env, "printf done; exit 9");
    let mut ready = [0; 4];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    // A late request may find the connection already closed.
    let _ = writeln!(channel.0.get_mut(), "{}", json!({"cancel":id}));
    let status = child.wait_with_output().unwrap().status;
    let result = channel.finish(Some(&id));
    match result.outcome {
        Outcome::Completed => {
            assert_eq!(result.exit_code, Some(9));
            assert_eq!(status.code(), Some(9));
        }
        Outcome::Cancelled => assert_eq!(status.code(), Some(2)),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn controlled_downstream_and_owner_disconnects_stop_the_vm() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut child, channel, id) = Channel::start(&f, &env, "yes");
    drop(child.stdout.take());
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
    assert_eq!(channel.finish(Some(&id)).outcome, Outcome::EnvironmentError);
    let (child, channel, _) = Channel::start(&f, &env, "sleep 90");
    let start = Instant::now();
    drop(channel);
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(f.inspect(&env)["state"], "ready");
}

#[test]
fn controlled_terminal_merges_output_resizes_and_restores_after_cancel() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut cmd, mut channel) = Channel::command(&f, &env, "20");
    cmd.args([
        "--tty",
        "--",
        "-ec",
        r#"
        test -t 0 && test -t 1 && test -t 2 || exit 1
        test "$(stty size)" = '31 93'
        echo initial >&2
        until test "$(stty size)" = '25 80'; do sleep 0.05; done
        echo resized; sleep 90
    "#,
    ]);
    let mut session = super::tty::Session::spawn(cmd);
    let id = channel.started(&env);
    session.expect("initial");
    session.resize(25, 80);
    session.expect("resized");
    channel.cancel(&id);
    session.finish(2);
    assert_eq!(channel.finish(Some(&id)).outcome, Outcome::Cancelled);
}

#[test]
fn controlled_timeout_and_stale_input_are_not_cancellation() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut cmd, mut channel) = Channel::command(&f, &env, "1");
    assert_eq!(
        cmd.args(["--", "-c", "sleep 90"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    drop(cmd);
    let id = channel.started(&env);
    assert_eq!(channel.finish(Some(&id)).outcome, Outcome::TimedOut);
    fs::write(f.0.path().join("project/src/notes"), b"changed").unwrap();
    let (mut cmd, channel) = Channel::command(&f, &env, "10");
    assert_eq!(
        cmd.args(["--", "-c", "exit 0"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    drop(cmd);
    assert_eq!(channel.finish(None).outcome, Outcome::Denied);
}

#[test]
fn controlled_cancellation_does_not_wait_for_a_full_stderr_pipe() {
    let Some(f) = Fixture::new() else { return };
    let env = f.create();
    let (mut child, mut channel, id) = Channel::start(&f, &env, "yes >&2");
    child
        .stderr
        .as_mut()
        .unwrap()
        .read_exact(&mut [0; 512])
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    channel.cancel(&id);
    // Do not drain either output until after the final event and CLI exit.
    assert_eq!(channel.finish(Some(&id)).outcome, Outcome::Cancelled);
    assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
}

mod forward {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};

    const SERVICE: &str = r#"
        mkdir /tmp/site
        echo private-service >/tmp/site/index.html
        httpd -f -p 127.0.0.1:8181 -h /tmp/site &
        pid=$!
        read line
        kill "$pid"
        read line
    "#;

    fn start(f: &Fixture, env: &str, host: u16) -> (Child, Channel, String) {
        let (mut cmd, mut channel) = Channel::command(f, env, "20");
        let child = cmd
            .args(["--forward", &format!("{host}:8181"), "--", "-ec", SERVICE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(cmd);
        let id = channel.started(env);
        (child, channel, id)
    }

    fn address(channel: &mut Channel, id: &str) -> SocketAddrV4 {
        let event = channel.event("forwarded");
        assert_eq!(event["process"], id);
        assert_eq!(event["guest"], 8181);
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, event["host"].as_u64().unwrap() as u16)
    }

    fn client(addr: SocketAddrV4) -> TcpStream {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        stream.write_all(b"GET / HTTP/1.0\r\n").unwrap();
        stream
    }

    fn get(addr: SocketAddrV4) {
        let mut stream = client(addr);
        stream.write_all(b"\r\n").unwrap();
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .unwrap_or_else(|e| panic!("{e}: {response:?}"));
        assert!(response.ends_with("private-service\n"), "{response:?}");
    }

    fn closed(addr: SocketAddrV4, mut stream: TcpStream) {
        match stream.read(&mut [0; 1]) {
            Ok(0) => (),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
            other => panic!("forward still connected: {other:?}"),
        }
        assert!(TcpStream::connect(addr).is_err());
    }

    #[test]
    fn forward_requires_a_control_connection_and_exact_port_pair() {
        for value in [
            "0:8080",
            "0:0",
            "8080:65536",
            "0.0.0.0:8080:8080",
            "8080:host:80",
        ] {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
            cmd.args(["env", "run", "bad-id", "--forward", value]);
            if value != "0:8080" {
                cmd.args(["--control-fd", "3"]);
            }
            let out = cmd.output().unwrap();
            assert_eq!(out.status.code(), Some(2));
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("--forward"),
                "{out:?}"
            );
        }
    }

    #[test]
    fn service_exit_withdraws_the_listener_and_current_connections() {
        let Some(f) = Fixture::new() else { return };
        let env = f.create();
        let (mut child, mut channel, id) = start(&f, &env, 0);
        let addr = address(&mut channel, &id);
        let open = client(addr);
        for _ in 0..6 {
            get(addr);
        }
        child.stdin.as_mut().unwrap().write_all(b"stop\n").unwrap();
        closed(addr, open);
        assert!(child.try_wait().unwrap().is_none());
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
        assert_eq!(channel.finish(Some(&id)).exit_code, Some(0));
    }

    #[test]
    fn revocation_and_disconnect_stop_forwarding_and_the_vm() {
        for revoke in [false, true] {
            let Some(f) = Fixture::new() else { return };
            let env = f.create();
            let (child, mut channel, id) = start(&f, &env, 0);
            let addr = address(&mut channel, &id);
            let open = client(addr);
            get(addr);
            if revoke {
                f.ok(&["revoke"]);
                assert_eq!(channel.finish(Some(&id)).outcome, Outcome::EnvironmentError);
            } else {
                drop(channel);
            }
            closed(addr, open);
            assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
            assert!(f.inspect(&env)["residue"].is_null());
        }
    }

    #[test]
    fn port_conflict_does_not_replace_a_different_environment() {
        let Some(f) = Fixture::new() else { return };
        let (first, mut peer, a) = start(&f, &f.create(), 0);
        let addr = address(&mut peer, &a);
        let (other, channel, b) = start(&f, &f.create(), addr.port());
        assert_eq!(channel.finish(Some(&b)).outcome, Outcome::EnvironmentError);
        assert_eq!(other.wait_with_output().unwrap().status.code(), Some(2));
        get(addr);
        peer.cancel(&a);
        assert_eq!(peer.finish(Some(&a)).outcome, Outcome::Cancelled);
        assert_eq!(first.wait_with_output().unwrap().status.code(), Some(2));
        assert!(TcpStream::connect(addr).is_err());
    }

    #[test]
    fn guest_http_is_private_and_cannot_dial_the_host_or_other_vms() {
        let Some(f) = Fixture::new() else { return };
        let host = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = host.local_addr().unwrap().port();
        let env = f.create();
        let script = format!(
            r#"
            mkdir /tmp/site
            echo local-only >/tmp/site/index.html
            httpd -p 127.0.0.1:{port} -h /tmp/site
            curl -fsS --max-time 2 http://127.0.0.1:{port}/
            read line
        "#
        );
        let (mut child, mut channel, id) = Channel::start(&f, &env, &script);
        let mut output = [0; 11];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut output)
            .unwrap();
        assert_eq!(&output, b"local-only\n");
        // Simultaneous binds already prove the sockets are in different stacks.
        let denied = format!(
            r#"for addr in TCP4:127.0.0.1:{port} TCP4:192.168.1.1:80 TCP4:192.0.2.1:443 VSOCK-CONNECT:2:1030 VSOCK-CONNECT:2:1031; do
            if timeout 2 socat -u /dev/null "$addr"; then exit 9; fi
        done"#
        );
        f.ok(&["env", "run", &f.create(), "--", "-ec", &denied]);
        host.set_nonblocking(true).unwrap();
        assert!(host.accept().is_err());
        drop(host);
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());
        channel.cancel(&id);
        assert_eq!(channel.finish(Some(&id)).outcome, Outcome::Cancelled);
        assert_eq!(child.wait_with_output().unwrap().status.code(), Some(2));
    }
}
