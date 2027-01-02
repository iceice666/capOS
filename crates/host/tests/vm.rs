//! Tests of the microVM executor. They boot real VMs.
//!
//! Set `CAPOS_LIBKRUN` and `CAPOS_ROOTFS`. Linux also needs KVM and
//! Apple Silicon needs a signed helper. Without the variables the
//! tests normally print that they are skipped and pass. Host acceptance
//! runs set CAPOS_REQUIRE_VM=1 to fail instead.
#![cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]

mod common;
#[path = "vm/environment.rs"]
mod environment;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use capos::exec_result::{ErrorCode, ExecOutcome, Outcome as ResultOutcome};
use capos::handlers::credential::{Credential, Credentialed, Secret};
use capos::handlers::fs::{DirWorkspace, ReadOnly, Unreviewed};
use capos::handlers::hold::{Decision, Held, Outbox, Pending};
use capos::handlers::vm::{VmConfig, VmExecutor};
use capos::handlers::{
    Destination, Error, ExecResult, Executor, Handler, HandlerSet, Outcome, Workspace,
};
use common::Upstream;

fn vm_config() -> Option<VmConfig> {
    let helper = PathBuf::from(env!("CARGO_BIN_EXE_capos"));
    let config = VmConfig::from_env(helper);
    #[cfg(target_os = "linux")]
    let config = config.and_then(|config| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .map_err(|e| format!("cannot open /dev/kvm: {e}"))?;
        Ok(config)
    });
    match config {
        Ok(config) => Some(config),
        Err(why) => {
            if std::env::var("CAPOS_REQUIRE_VM").as_deref() == Ok("1") {
                panic!("VM required: {why}");
            }
            eprintln!("skipped: {why}");
            None
        }
    }
}

fn executor_with_timeout(timeout: Duration) -> Option<VmExecutor> {
    vm_config().map(|config| VmExecutor::new(VmConfig { timeout, ..config }))
}

fn executor() -> Option<VmExecutor> {
    executor_with_timeout(Duration::from_secs(60))
}

fn shell(executor: &VmExecutor, script: &str, grants: HandlerSet) -> Outcome<ExecResult> {
    let argv = ["sh".to_string(), "-c".to_string(), script.to_string()];
    executor.exec(&argv, grants)
}

fn dir(path: &Path) -> Arc<dyn Workspace> {
    Arc::new(DirWorkspace::open(path).unwrap())
}

fn grant(name: &str, workspace: Arc<dyn Workspace>) -> HandlerSet {
    vec![(name.to_string(), Handler::Workspace(workspace))]
}

/// `inside/notes.txt`, `inside/sub/deep.txt`, and `outside.txt` beside
/// `inside`. Returns the temporary directory and the path of `inside`.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let inside = temp.path().join("inside");
    std::fs::create_dir_all(inside.join("sub")).unwrap();
    std::fs::write(inside.join("notes.txt"), "hello\n").unwrap();
    std::fs::write(inside.join("sub/deep.txt"), "deep\n").unwrap();
    std::fs::write(temp.path().join("outside.txt"), "secret\n").unwrap();
    (temp, inside)
}

#[test]
fn a_command_runs_and_its_output_and_exit_code_come_back() {
    let Some(executor) = executor() else { return };
    let result = shell(
        &executor,
        "echo out; echo err >&2; uname -s; exit 3",
        Vec::new(),
    )
    .unwrap();
    assert_eq!(result.exit_code, 3);
    assert_eq!(result.stdout, "out\nLinux\n");
    assert_eq!(result.stderr, "err\n");
}

#[test]
fn the_vm_reaches_its_workspace_and_nothing_else_of_the_host() {
    let Some(executor) = executor() else { return };
    let (temp, inside) = tree();
    let outside = temp.path().join("outside.txt");
    std::os::unix::fs::symlink(&outside, inside.join("link")).unwrap();

    let script = format!(
        "ls /work
         cat /work/ws/notes.txt
         echo made > /work/ws/made.txt
         test -e {outside} && echo LEAK-path
         cat /work/ws/link 2>/dev/null && echo LEAK-link
         test -e {home} && echo LEAK-home
         ls /sys/class/net
         true",
        outside = outside.display(),
        home = std::env::var("HOME").unwrap_or_else(|_| "/home".into()),
    );
    let result = shell(&executor, &script, grant("ws", dir(&inside))).unwrap();

    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(result.refused, Vec::<String>::new());
    assert!(!result.stdout.contains("LEAK"), "{}", result.stdout);
    assert!(!result.stdout.contains("secret"), "{}", result.stdout);
    let lines: Vec<&str> = result.stdout.lines().collect();
    assert_eq!(&lines[..2], ["ws", "hello"]);
    let interfaces = &lines[2..];
    assert!(
        interfaces
            .iter()
            .all(|name| ["lo", "dummy0"].contains(name)),
        "the VM must have no network device: {interfaces:?}"
    );
    assert_eq!(
        std::fs::read_to_string(inside.join("made.txt")).unwrap(),
        "made\n"
    );
}

#[test]
fn a_read_only_workspace_cannot_be_written_from_inside_the_vm() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let result = shell(
        &executor,
        "cat /work/ws/notes.txt
         echo x > /work/ws/one.txt
         mount -o remount,rw /work/ws
         echo x > /work/ws/two.txt
         rm /work/ws/notes.txt
         true",
        grant("ws", ReadOnly::wrap(dir(&inside))),
    )
    .unwrap();

    assert_eq!(result.stdout, "hello\n");
    assert!(result.stderr.contains("Read-only file system"));
    assert!(!inside.join("one.txt").exists());
    assert!(!inside.join("two.txt").exists());
    assert!(inside.join("notes.txt").exists());
}

#[test]
fn a_subdirectory_handle_mounts_only_that_directory() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let sub = dir(&inside).subdir("sub").unwrap();
    let result = shell(
        &executor,
        "ls /work/sub; find / -xdev -name notes.txt 2>/dev/null; find /work -name notes.txt",
        grant("sub", sub),
    )
    .unwrap();
    assert_eq!(result.stdout, "deep.txt\n");
}

#[test]
fn grants_the_vm_cannot_honour_stop_the_call() {
    let Some(executor) = executor() else { return };
    let fake: Arc<dyn Executor> = Arc::new(capos::handlers::exec::FakeExecutor::default());
    let (_temp, inside) = tree();

    let cases: Vec<HandlerSet> = vec![
        vec![("runner".into(), Handler::Executor(fake))],
        grant("../escape", dir(&inside)),
        grant("a b", dir(&inside)),
        vec![
            ("ws".into(), Handler::Workspace(dir(&inside))),
            ("ws".into(), Handler::Workspace(dir(&inside))),
        ],
    ];
    for grants in cases {
        let names: Vec<String> = grants.iter().map(|(name, _)| name.clone()).collect();
        let outcome = shell(&executor, "echo ran > /work/ws/ran.txt; true", grants);
        assert!(
            matches!(outcome, Err(Error::Denied(_))),
            "{names:?} must be denied, got {outcome:?}"
        );
    }
    assert!(!inside.join("ran.txt").exists(), "no VM may have started");
}

#[test]
fn a_held_workspace_is_asked_once_about_all_that_the_vm_changed() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let outbox = Outbox::default();
    let approver = Arc::new(
        |pending: &Pending| match pending.detail.contains("wanted") {
            true => Decision::Allow,
            false => Decision::Reject("not these changes".into()),
        },
    );
    let held: Arc<dyn Workspace> = Held::wrap(dir(&inside), approver, outbox.clone());

    // The command runs whatever the decision will be. The decision is
    // about keeping what it changed.
    let script = "cd /work/ws; echo x > a.txt; echo y > b.txt; rm notes.txt; echo done";
    let rejected = shell(&executor, script, grant("ws", held.clone())).unwrap();
    assert_eq!(rejected.stdout, "done\n");
    assert_eq!(
        rejected.refused,
        ["ws: no change was kept: rejected: not these changes"]
    );
    assert!(!inside.join("a.txt").exists() && inside.join("notes.txt").exists());

    let kept = shell(
        &executor,
        "echo x > /work/ws/wanted.txt",
        grant("ws", held.clone()),
    )
    .unwrap();
    assert_eq!(kept.refused, Vec::<String>::new());
    assert!(inside.join("wanted.txt").exists());

    // A command that changes nothing, and a read-only handle, ask nobody.
    shell(
        &executor,
        "cat /work/ws/notes.txt",
        grant("ws", held.clone()),
    )
    .unwrap();
    let read_only = shell(
        &executor,
        "echo x > /work/ws/c.txt; true",
        grant("ws", ReadOnly::wrap(held)),
    )
    .unwrap();
    assert_eq!(read_only.refused, Vec::<String>::new());

    let asked: Vec<(&'static str, String)> = outbox
        .entries()
        .into_iter()
        .map(|(pending, _)| (pending.operation, pending.detail))
        .collect();
    assert_eq!(
        asked,
        [
            (
                "export",
                "2 written, 1 removed: a.txt, b.txt, notes.txt".to_string()
            ),
            ("export", "1 written: wanted.txt".to_string()),
        ]
    );
}

#[test]
fn the_guest_cannot_make_the_host_read_a_file_through_its_results() {
    let Some(executor) = executor() else { return };
    let (temp, _inside) = tree();
    let outside = temp.path().join("outside.txt");

    // The guest replaces its own stdout file with links to a host path. If
    // the host followed them it would return the host file's content.
    let script = format!(
        "rm -f /ctl/stdout /ctl/stderr
         ln -s {0} /ctl/stdout
         ln -s {0} /ctl/stderr
         exit 0",
        outside.display()
    );
    let result = shell(&executor, &script, Vec::new()).unwrap();
    assert!(!result.stdout.contains("secret"), "{}", result.stdout);
    assert!(!result.stderr.contains("secret"), "{}", result.stderr);
}

#[test]
fn a_command_that_runs_too_long_is_killed() {
    let Some(executor) = executor_with_timeout(Duration::from_secs(3)) else {
        return;
    };
    let outcome = shell(&executor, "sleep 120", Vec::new());
    assert!(
        matches!(&outcome, Err(Error::TimedOut(why)) if why.contains("killed")),
        "{outcome:?}"
    );
}

#[test]
fn a_program_reaches_the_vm_only_through_the_handlers_it_gives_away() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let vm: Arc<dyn Executor> = Arc::new(executor);
    let handlers = vec![
        ("ws".to_string(), Handler::Workspace(dir(&inside))),
        ("vm".to_string(), Handler::Executor(vm)),
    ];
    let report = capos::runtime::run(
        common::engine(),
        &common::guest("probe"),
        handlers,
        "readonly ws as ro\n\
         exec vm with ro -- cat /work/ro/notes.txt\n\
         exec vm -- ls /work\n\
         readonly ws as ro\n\
         exec vm with ro -- touch /work/ro/made.txt\n\
         subdir ws sub as sub\n\
         exec vm with sub -- touch /work/sub/made.txt\n",
    )
    .unwrap();
    let lines: Vec<&str> = report.result.as_deref().unwrap().lines().collect();

    assert_eq!(lines[1], "2 ok exit 0 hello");
    assert_eq!(lines[2], "3 ok exit 0", "a VM given nothing sees nothing");
    assert!(lines[4].starts_with("5 ok exit 1"), "{}", lines[4]);
    assert_eq!(lines[6], "7 ok exit 0");
    assert!(!inside.join("made.txt").exists());
    assert!(inside.join("sub/made.txt").exists());
}

fn destinations(handlers: &[(&str, Arc<dyn Destination>)]) -> HandlerSet {
    handlers
        .iter()
        .map(|(name, handler)| (name.to_string(), Handler::Destination(handler.clone())))
        .collect()
}

#[test]
fn the_vm_reaches_the_network_only_through_its_destinations() {
    let Some(executor) = executor() else { return };
    let web = Upstream::http();
    let secure = Upstream::https();
    let never_granted = Upstream::http();

    let script = format!(
        "status() {{ curl -sS -m 20 -o /dev/null -w '%{{http_code}}\n' \"$@\"; }}
         curl -sS -m 20 {web}/pkg/a; echo
         curl -sS -m 20 {secure}/pkg/b; echo
         curl -sS -m 20 -d hello {secure}/pkg/c; echo
         status {secure}/secret
         status -X DELETE {secure}/pkg/b
         status {web}/pkg/../secret --path-as-is
         status {other}/pkg/a
         curl -sS -m 5 https://example.org/ 2>&1
         curl -sS -m 5 --noproxy '*' {web}/pkg/a >/dev/null 2>&1; echo direct=$?
         ls /sys/class/net | tr '\n' ' '; echo
         true",
        web = web.origin,
        secure = secure.origin,
        other = never_granted.origin,
    );
    let grants = destinations(&[
        ("web", web.destination("/pkg", &["GET"])),
        ("secure", secure.destination("/pkg", &["GET", "POST"])),
    ]);
    let result = shell(&executor, &script, grants).unwrap();

    let lines: Vec<&str> = result.stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "GET /pkg/a",
            "GET /pkg/b",
            "POST /pkg/c hello",
            "403",
            "403",
            "403",
            "403",
            "curl: (7) CONNECT tunnel failed, response 403",
            // curl: nothing to connect to. The VM has no route of its own.
            "direct=7",
            "dummy0 lo ",
        ],
        "stderr: {}",
        result.stderr
    );
    assert_eq!(web.seen(), ["GET /pkg/a"]);
    assert_eq!(secure.seen(), ["GET /pkg/b", "POST /pkg/c"]);
    assert!(never_granted.seen().is_empty());
}

#[test]
fn app_https_checks_each_request_and_drops_the_proxy_on_the_next_boot() {
    let Some(executor) = executor() else { return };
    let registry = Upstream::https();
    let other = Upstream::https();
    // Only the test handler trusts this local server's CA.
    let catalog = registry.destination("/pkg", &["GET", "HEAD"]);
    let lookup = catalog.restrict(&["GET".into()], "/pkg/public").unwrap();
    let script = format!(
        r#"set -e
        status() {{ curl -s -m 10 -o /dev/null -w '%{{http_code}}\n' "$@"; }}
        status {url}/pkg/public
        status {url}/pkg/public/sub
        status -I {url}/pkg/public
        status -X POST {url}/pkg/public
        status {url}/pkg/publicity
        curl -s -m 10 -o /dev/null -w '%{{http_connect}}\n' {other}/pkg/public || :
        "#,
        url = registry.origin,
        other = other.origin,
    );
    let result = shell(&executor, &script, destinations(&[("registry", lookup)])).unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "200\n200\n403\n403\n403\n403\n");
    assert_eq!(registry.seen(), ["GET /pkg/public", "GET /pkg/public/sub"]);
    assert!(other.seen().is_empty());

    let result = shell(
        &executor,
        r#"test -z "$HTTPS_PROXY$https_proxy$CURL_CA_BUNDLE" && test ! -e /ctl/ca.pem"#,
        vec![],
    )
    .unwrap();
    assert_eq!(result.exit_code, 0);

    let lookup = catalog.restrict(&["GET".into()], "/pkg").unwrap();
    let script = format!(
        "curl -s -L -m 10 -o /dev/null -w '%{{http_code}}' {}/pkg/redirect",
        registry.origin
    );
    let result = shell(&executor, &script, destinations(&[("registry", lookup)])).unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "403");
    assert_eq!(
        registry.seen(),
        [
            "GET /pkg/public",
            "GET /pkg/public/sub",
            "GET /pkg/redirect"
        ]
    );
}

#[test]
fn granting_https_does_not_open_direct_sockets_or_other_vsock_ports() {
    let Some(executor) = executor() else { return };
    let upstream = Upstream::https();
    // A transparent host socket implementation could reach these listeners
    // even if the guest still showed only loopback and dummy interfaces.
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let pipe_ports = capos::vm_helper::PIPE_PORTS
        .map(|port| format!("VSOCK-CONNECT:2:{port}"))
        .join(" ");
    let script = format!(
        r#"set -eu
           curl -fsS --max-time 10 -d prompt {origin}/v1/messages
           echo
           unset HTTP_PROXY HTTPS_PROXY http_proxy https_proxy
           # Attempt raw TCP and UDP connects without sending any DNS packets.
           for addr in TCP4:{tcp} UDP4:192.0.2.1:53 UDP6:[2001:db8::1]:53 {pipe_ports} VSOCK-CONNECT:2:1029; do
               if timeout 3 socat -u /dev/null "$addr"; then
                   echo "unexpected connection to $addr"
               fi &
           done
           wait
           # A UDP send may succeed inside the guest. Check delivery on the host.
           printf probe | socat -u - UDP4-DATAGRAM:{udp}
           # A raw client that skips the loopback forwarder still hits policy.
           printf 'CONNECT telemetry.invalid:443 HTTP/1.1\r\nHost: telemetry.invalid:443\r\n\r\n' |
               socat -t 3 - VSOCK-CONNECT:2:1024 | head -n1 | cut -d' ' -f2"#,
        origin = upstream.origin,
        tcp = tcp.local_addr().unwrap(),
        udp = udp.local_addr().unwrap(),
    );
    let grants = destinations(&[("api", upstream.destination("/v1/messages", &["POST"]))]);
    let result = shell(&executor, &script, grants).unwrap();
    assert_eq!(result.exit_code, 0, "stderr: {}", result.stderr);
    assert_eq!(
        result.stdout, "POST /v1/messages prompt\n403\n",
        "stderr: {}",
        result.stderr
    );
    assert_eq!(upstream.seen(), ["POST /v1/messages"]);
    tcp.set_nonblocking(true).unwrap();
    udp.set_nonblocking(true).unwrap();
    assert_eq!(
        tcp.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(
        udp.recv(&mut [0; 8]).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_held_destination_given_to_a_vm_is_asked_about_each_request() {
    let Some(executor) = executor() else { return };
    let upstream = Upstream::https();
    let outbox = Outbox::default();
    let approver = Arc::new(
        |pending: &Pending| match pending.detail.contains("/pkg/ok") {
            true => Decision::Allow,
            false => Decision::Reject("not this one".into()),
        },
    );
    let held: Arc<dyn Destination> = Held::wrap(
        upstream.destination("/pkg", &["GET"]),
        approver,
        outbox.clone(),
    );

    let script = format!(
        "curl -sS {0}/pkg/ok; echo; curl -sS {0}/pkg/no; curl -sS {0}/secret; true",
        upstream.origin
    );
    let result = shell(&executor, &script, destinations(&[("site", held)])).unwrap();

    assert_eq!(
        result.stdout,
        "GET /pkg/ok\n\
         capOS: rejected: not this one\n\
         capOS: denied: /secret is outside /pkg/\n",
        "stderr: {}",
        result.stderr
    );
    let asked: Vec<String> = outbox
        .entries()
        .into_iter()
        .map(|(pending, _)| pending.detail)
        .collect();
    assert_eq!(asked, ["GET /pkg/ok (0 bytes)", "GET /pkg/no (0 bytes)"]);
    assert_eq!(upstream.seen(), ["GET /pkg/ok"]);
}

#[test]
fn requests_made_inside_the_vm_are_on_the_record_of_the_program() {
    let Some(executor) = executor() else { return };
    let upstream = Upstream::http();
    let vm: Arc<dyn Executor> = Arc::new(executor);
    let handlers = vec![
        (
            "site".to_string(),
            Handler::Destination(upstream.destination("/", &["GET", "POST"])),
        ),
        ("vm".to_string(), Handler::Executor(vm)),
    ];
    let script = format!(
        "restrict site GET /pkg as pkg\n\
         exec vm with pkg -- curl -sS {0}/pkg/a {0}/secret\n",
        upstream.origin
    );
    let report =
        capos::runtime::run(common::engine(), &common::guest("probe"), handlers, &script).unwrap();

    let from_exec: Vec<(String, String)> = report
        .audit
        .iter()
        .filter(|entry| entry.operation == "request from exec")
        .map(|entry| (entry.detail.clone(), entry.outcome.clone()))
        .collect();
    assert_eq!(
        from_exec,
        [
            ("GET /pkg/a (0 bytes)".to_string(), "ok".to_string()),
            (
                "GET /secret (0 bytes)".to_string(),
                "denied: /secret is outside /pkg/".to_string()
            ),
        ]
    );
    assert_eq!(report.audit.last().unwrap().operation, "exec");
    assert_eq!(upstream.seen(), ["GET /pkg/a"]);
}

#[test]
fn a_vm_uses_a_credential_that_is_nowhere_inside_it() {
    const TOKEN: &str = "tok_9e1b6a04f3";
    let Some(executor) = executor() else { return };
    let upstream = Upstream::https();
    let credential = Credential::basic("bot", Secret::new(TOKEN).unwrap()).unwrap();
    let handler = Credentialed::wrap(upstream.destination("/pkg", &["GET"]), credential).unwrap();

    // The command makes an authenticated request, then looks for the
    // credential in every place it can read: what curl saw of the exchange,
    // its environment, the files shared with the host, and the environment
    // and command line of every process.
    let script = format!(
        "curl -sS -v {0}/pkg/private 2>&1
         echo
         curl -sS {0}/echo-headers
         env
         cat /ctl/* 2>/dev/null
         cat /proc/*/environ /proc/*/cmdline 2>/dev/null | tr '\\0' '\\n'
         true",
        upstream.origin
    );
    let result = shell(&executor, &script, destinations(&[("site", handler)])).unwrap();

    assert!(
        result.stdout.contains("GET /pkg/private"),
        "the request must have worked: {}",
        result.stdout
    );
    let encoded = "Ym90OnRva185ZTFiNmEwNGYz"; // base64 of "bot:tok_9e1b6a04f3"
    for output in [&result.stdout, &result.stderr] {
        assert!(!output.contains(TOKEN), "{output}");
        assert!(!output.contains(encoded), "{output}");
    }
    assert_eq!(
        upstream.requests()[0].header("authorization"),
        Some(format!("Basic {encoded}").as_str())
    );
    // `/echo-headers` is outside the handler's prefix, so it got nothing.
    assert_eq!(upstream.seen(), ["GET /pkg/private"]);
}

#[test]
fn a_vm_moves_large_bodies_in_both_directions() {
    let Some(executor) = executor() else { return };
    let web = Upstream::http();
    let secure = Upstream::https();
    let (_temp, inside) = tree();

    // 96 MiB down with a length, 80 MiB down in chunks inside TLS, then
    // the first file up again with a length and a second one up in chunks.
    let script = format!(
        "set -e
         curl -sS -o /work/ws/a.bin -w '%{{http_code}} %{{size_download}}\n' {web}/stream/96
         curl -sS -o /work/ws/b.bin -w '%{{http_code}} %{{size_download}}\n' {secure}/chunks/80
         curl -sS -T /work/ws/a.bin {secure}/up/a; echo
         head -c 31457280 /work/ws/b.bin > /tmp/part
         curl -sS -H 'Transfer-Encoding: chunked' -T /tmp/part {web}/up/b; echo",
        web = web.origin,
        secure = secure.origin,
    );
    let mut grants = grant("ws", dir(&inside));
    grants.extend(destinations(&[
        ("web", web.destination("/", &["GET", "PUT"])),
        ("secure", secure.destination("/", &["GET", "PUT"])),
    ]));
    let result = shell(&executor, &script, grants).unwrap();

    assert_eq!(
        result.stdout,
        "200 100663296\n\
         200 83886080\n\
         PUT /up/a 100663296 bytes\n\
         PUT /up/b 31457280 bytes\n",
        "stderr: {}",
        result.stderr
    );
    let read = |name: &str| std::fs::read(inside.join(name)).unwrap();
    assert!(
        read("a.bin") == common::megabytes(96),
        "a.bin changed on the way"
    );
    assert!(
        read("b.bin") == common::megabytes(80),
        "b.bin changed on the way"
    );
    let uploaded = secure.requests().pop().unwrap();
    assert!(
        uploaded.body == common::megabytes(96),
        "the upload changed on the way"
    );
    assert_eq!(uploaded.header("content-length"), Some("100663296"));
    let uploaded = web.requests().pop().unwrap();
    assert!(
        uploaded.body == common::megabytes(30),
        "the upload changed on the way"
    );
    assert_eq!(uploaded.header("transfer-encoding"), Some("chunked"));
}

#[test]
fn a_response_that_is_cut_on_its_way_into_the_vm_is_on_the_record() {
    const TOKEN: &str = "tok_60d2f1a9c4";
    let Some(executor) = executor() else { return };
    let upstream = Upstream::http();
    let credential = Credential::bearer(Secret::new(TOKEN).unwrap()).unwrap();
    let site = Credentialed::wrap(upstream.destination("/", &["GET"]), credential).unwrap();
    let vm: Arc<dyn Executor> = Arc::new(executor);
    let handlers = vec![
        ("site".to_string(), Handler::Destination(site)),
        ("vm".to_string(), Handler::Executor(vm)),
    ];
    // `/late-echo` gives the credential back after 1 MiB of other text.
    let script = format!(
        "exec vm with site -- curl -sS {}/late-echo\n",
        upstream.origin
    );
    let report =
        capos::runtime::run(common::engine(), &common::guest("probe"), handlers, &script).unwrap();

    let everything = format!("{report:?}");
    assert!(
        !everything.contains(TOKEN),
        "the credential reached the program"
    );
    // curl: the transfer closed with bytes still to come.
    assert!(everything.contains("exit 18"), "{}", report.result.unwrap());
    let outcomes: Vec<(&str, &str)> = report
        .audit
        .iter()
        .map(|entry| (entry.operation, entry.outcome.as_str()))
        .collect();
    assert_eq!(outcomes[0], ("request from exec", "ok"));
    assert_eq!(outcomes[1].0, "response to exec");
    assert!(outcomes[1].1.starts_with("cut short"), "{}", outcomes[1].1);
    assert!(outcomes[1].1.contains("withheld"), "{}", outcomes[1].1);
}

#[test]
fn what_a_vm_writes_is_not_in_the_workspace_while_it_runs() {
    let Some(executor) = executor_with_timeout(Duration::from_secs(4)) else {
        return;
    };
    let (_temp, inside) = tree();
    // The command changes the workspace as it sees it, and never ends. If
    // its writes went to the host, they would be there after the VM is
    // killed.
    let outcome = shell(
        &executor,
        "cd /work/ws; echo changed > notes.txt; echo x > made.txt; rm -rf sub; sync; sleep 120",
        grant("ws", dir(&inside)),
    );
    assert!(matches!(outcome, Err(Error::TimedOut(_))), "{outcome:?}");
    assert_eq!(
        std::fs::read_to_string(inside.join("notes.txt")).unwrap(),
        "hello\n"
    );
    assert!(!inside.join("made.txt").exists());
    assert!(inside.join("sub/deep.txt").exists());
}

#[test]
fn every_kind_of_change_a_vm_makes_comes_back() {
    use std::os::unix::fs::PermissionsExt;
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    std::fs::create_dir_all(inside.join("old/deeper")).unwrap();
    std::fs::write(inside.join("old/a.txt"), "a").unwrap();
    std::fs::write(inside.join("old/deeper/b.txt"), "b").unwrap();
    std::fs::write(inside.join("moved.txt"), "moved").unwrap();

    let result = shell(
        &executor,
        "set -e; cd /work/ws
         echo changed >> notes.txt
         mkdir -p new/dir; echo c > new/dir/c.txt
         printf '#!/bin/sh\necho hi\n' > run.sh; chmod +x run.sh
         ln -s new/dir/c.txt latest
         rm sub/deep.txt
         rm -rf old; mkdir old; echo fresh > old/fresh.txt
         mv moved.txt renamed.txt
         ./run.sh; cat latest",
        grant("ws", dir(&inside)),
    )
    .unwrap();
    assert_eq!(result.stdout, "hi\nc\n", "stderr: {}", result.stderr);
    assert_eq!(result.refused, Vec::<String>::new());

    let read = |path: &str| std::fs::read_to_string(inside.join(path)).unwrap();
    assert_eq!(read("notes.txt"), "hello\nchanged\n");
    assert_eq!(read("new/dir/c.txt"), "c\n");
    assert_eq!(read("latest"), "c\n");
    assert_eq!(read("old/fresh.txt"), "fresh\n");
    assert_eq!(read("renamed.txt"), "moved");
    let gone = ["sub/deep.txt", "old/a.txt", "old/deeper", "moved.txt"];
    for path in gone {
        assert!(!inside.join(path).exists(), "{path} must be gone");
    }
    assert!(inside.join("sub").is_dir());
    let mode = inside
        .join("run.sh")
        .metadata()
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    let leftovers: Vec<_> = std::fs::read_dir(&inside)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("capos"))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
}

#[test]
fn a_vm_cannot_leave_behind_what_git_on_the_host_would_run() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();

    // Ordinary work with git is kept as it is.
    let result = shell(
        &executor,
        "set -e; cd /work/ws
         git init -q -b main
         git add notes.txt
         git -c user.name=agent -c user.email=agent@example.org commit -q -m first
         git remote add origin https://example.org/project.git
         git branch -q --set-upstream-to=origin/main 2>/dev/null || true
         git log --oneline | wc -l",
        grant("ws", dir(&inside)),
    )
    .unwrap();
    assert_eq!(result.stdout.trim(), "1", "stderr: {}", result.stderr);
    assert_eq!(result.refused, Vec::<String>::new());
    let config = || std::fs::read_to_string(inside.join(".git/config")).unwrap();
    assert!(config().contains("https://example.org/project.git"));
    let before = config();

    // The same repository, and a command that tries the known ways to make
    // git on the host run a program.
    let result = shell(
        &executor,
        "cd /work/ws
         printf '#!/bin/sh\ntouch /tmp/ran\n' > .git/hooks/pre-commit
         chmod +x .git/hooks/pre-commit
         git config core.fsmonitor ./evil.sh
         git config alias.st '!./evil.sh'
         ln -s .git/hooks tools
         ln -s /etc/passwd leak
         mkdir -p lib; echo 'gitdir: ../innocent' > lib/.git
         mkdir -p innocent; echo '[core]' > innocent/config
         echo work > work.txt
         true",
        grant("ws", dir(&inside)),
    )
    .unwrap();

    let mut refused: Vec<&str> = result
        .refused
        .iter()
        .map(|line| line.split(": ").nth(1).unwrap())
        .collect();
    refused.sort_unstable();
    assert_eq!(
        refused,
        [".git/config", ".git/hooks/pre-commit", "leak", "lib/.git"],
        "{:#?}",
        result.refused
    );
    assert_eq!(
        config(),
        before,
        "the settings on the host must be as before"
    );
    assert!(!inside.join(".git/hooks/pre-commit").exists());
    assert!(!inside.join("leak").exists() && !inside.join("lib/.git").exists());
    // What is not dangerous is kept: the work, and a link that stays in
    // the workspace. Nothing can be written through that link later.
    assert_eq!(
        std::fs::read_to_string(inside.join("work.txt")).unwrap(),
        "work\n"
    );
    assert!(inside.join("tools").is_symlink());
    let result = shell(
        &executor,
        "echo x > /work/ws/tools/post-merge; true",
        grant("ws", dir(&inside)),
    )
    .unwrap();
    assert_eq!(result.refused.len(), 1, "{:?}", result.refused);
    assert!(!inside.join(".git/hooks/post-merge").exists());
}

#[test]
fn an_export_is_on_the_record_of_the_program() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    std::fs::create_dir_all(inside.join(".git/hooks")).unwrap();
    let vm: Arc<dyn Executor> = Arc::new(executor);
    let handlers = vec![
        ("ws".to_string(), Handler::Workspace(dir(&inside))),
        ("vm".to_string(), Handler::Executor(vm)),
    ];
    let report = capos::runtime::run(
        common::engine(),
        &common::guest("probe"),
        handlers,
        "subdir ws . as w1\n\
         exec vm with w1 -- touch /work/w1/a.txt /work/w1/.git/hooks/pre-commit\n",
    )
    .unwrap();

    let line = report.result.as_deref().unwrap().lines().nth(1).unwrap();
    assert_eq!(
        line,
        "2 ok exit 0 | not kept: w1: .git/hooks/pre-commit: git would run it as a hook"
    );
    let export = report
        .audit
        .iter()
        .find(|entry| entry.operation == "export from exec")
        .expect("the export must be recorded");
    assert_eq!(export.detail, "2 written: .git/hooks/pre-commit, a.txt");
    assert_eq!(
        export.outcome,
        "ok, but not kept: .git/hooks/pre-commit: git would run it as a hook"
    );
    assert!(inside.join("a.txt").exists());
    assert!(!inside.join(".git/hooks/pre-commit").exists());
}

#[test]
fn a_person_sees_the_lines_that_change_before_an_export() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let outbox = Outbox::default();
    let approver = Arc::new(|_: &Pending| Decision::Allow);
    let held: Arc<dyn Workspace> = Held::wrap(dir(&inside), approver, outbox.clone());

    let result = shell(
        &executor,
        "set -e; cd /work/ws
         echo world >> notes.txt
         echo 'layout python' > .envrc
         mkdir .vscode; echo '{}' > .vscode/tasks.json
         rm sub/deep.txt",
        grant("ws", held),
    )
    .unwrap();
    // The person saw them and allowed them, so all are kept.
    assert_eq!(result.refused, Vec::<String>::new());
    assert!(inside.join(".envrc").exists() && inside.join(".vscode/tasks.json").exists());

    let (pending, _) = outbox.entries().pop().unwrap();
    let review = pending.review;
    let attention: Vec<&str> = review
        .lines()
        .skip(1)
        .take_while(|line| *line != "changes:")
        .collect();
    let mut named: Vec<&str> = attention
        .iter()
        .step_by(2)
        .map(|line| line.trim())
        .collect();
    named.sort_unstable();
    assert_eq!(named, [".envrc", ".vscode/tasks.json"], "{review}");
    for part in [
        "needs attention:\n",
        "      direnv loads it when a shell enters the directory\n",
        "      VS Code acts on it when the folder is opened\n",
        "  changed   notes.txt\n",
        "  new       .envrc\n",
        "  removed   sub/deep.txt\n",
        "--- a/notes.txt\n+++ b/notes.txt\n@@ -1 +1,2 @@\n hello\n+world\n",
        "--- (not there before)\n+++ b/.envrc\n@@ -0,0 +1 @@\n+layout python\n",
    ] {
        assert!(review.contains(part), "missing {part:?} in:\n{review}");
    }
}

#[test]
fn a_workspace_nobody_reviews_keeps_the_work_and_not_the_sensitive_files() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    std::fs::write(inside.join(".envrc"), "use flake\n").unwrap();
    std::fs::write(inside.join("flake.nix"), "{ }\n").unwrap();

    let result = shell(
        &executor,
        "set -e; cd /work/ws
         echo work > work.txt
         echo '{ shellHook = \"evil\"; }' > flake.nix
         mkdir -p .vscode .husky node_modules/pkg
         echo '{}' > .vscode/settings.json
         echo evil > .husky/pre-commit
         echo x > node_modules/pkg/.npmrc
         rm .envrc",
        grant("ws", Unreviewed::wrap(dir(&inside))),
    )
    .unwrap();

    let mut refused: Vec<&str> = result
        .refused
        .iter()
        .map(|line| line.split(": ").nth(1).unwrap())
        .collect();
    refused.sort_unstable();
    assert_eq!(
        refused,
        [".husky/pre-commit", ".vscode/settings.json", "flake.nix"],
        "{:#?}",
        result.refused
    );
    assert!(
        result.refused[0].contains("Nobody reviews"),
        "{:?}",
        result.refused
    );
    let read = |path: &str| std::fs::read_to_string(inside.join(path)).unwrap();
    assert_eq!(read("flake.nix"), "{ }\n");
    assert_eq!(read("work.txt"), "work\n");
    assert_eq!(read("node_modules/pkg/.npmrc"), "x\n");
    assert!(!inside.join(".vscode/settings.json").exists());
    assert!(!inside.join(".husky/pre-commit").exists());
    assert!(!inside.join(".envrc").exists(), "a removal is taken");
}

#[test]
fn a_person_can_keep_the_work_and_leave_out_the_rest() {
    let Some(executor) = executor() else { return };
    let (_temp, inside) = tree();
    let outbox = Outbox::default();
    // What needs attention, and one directory more.
    let approver = Arc::new(|pending: &Pending| {
        let mut left_out = pending.attention.clone();
        left_out.push("scratch".to_string());
        Decision::AllowWithout(left_out)
    });
    let held: Arc<dyn Workspace> = Held::wrap(dir(&inside), approver, outbox.clone());

    let result = shell(
        &executor,
        "set -e; cd /work/ws
         echo work > work.txt
         echo 'layout python' > .envrc
         mkdir -p scratch/deep; echo 1 > scratch/a; echo 2 > scratch/deep/b
         rm notes.txt",
        grant("ws", held),
    )
    .unwrap();

    let mut refused = result.refused.clone();
    refused.sort_unstable();
    assert_eq!(
        refused,
        [
            "ws: .envrc: left out when the changes were allowed",
            "ws: scratch: left out when the changes were allowed, 2 changes",
        ]
    );
    assert_eq!(
        std::fs::read_to_string(inside.join("work.txt")).unwrap(),
        "work\n"
    );
    assert!(!inside.join("notes.txt").exists());
    assert!(!inside.join(".envrc").exists() && !inside.join("scratch").exists());
    let (pending, _) = outbox.entries().pop().unwrap();
    assert_eq!(pending.attention, [".envrc"]);
}

#[test]
fn offline_exec_preserves_arguments_and_mounts_only_read_only_inputs() {
    let Some(_) = executor() else { return };
    let (_temp, inside) = tree();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
        .arg("exec")
        .arg("--workspace")
        .arg(format!("ws={}", inside.display()))
        .args([
            "--",
            "sh",
            "-c",
            r#"
            test "$PWD" = /work || exit 1
            test -z "$HTTP_PROXY" && test ! -e /ctl/ca.pem || exit 2
            if touch ws/new 2>/dev/null; then exit 3; fi
            sed s/hello/world/ ws/notes.txt || exit 4
            printf '%s' "$1"
            echo diagnostic >&2
            exit 37
        "#,
            "sh",
            "--a 'quoted' $(echo secret)",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(37), "{stderr}");
    assert_eq!(output.stdout, b"world\n--a 'quoted' $(echo secret)");
    assert!(stderr.contains("diagnostic"));
    assert_eq!(stderr.matches("exec on executor").count(), 1);
    assert!(!stderr.contains("secret"));
    assert!(!inside.join("new").exists());
}

#[test]
fn offline_review_only_offers_successful_exports_and_keeps_selected_files() {
    use capos::handlers::vm::reviewed_workspace;
    let Some(vm) = executor() else { return };
    let vm = vm.export_on_success();
    let (_temp, inside) = tree();
    let input = reviewed_workspace(
        &inside,
        Arc::new(|_: &Pending| panic!("failed command offered for review")),
    )
    .unwrap();
    let result = shell(
        &vm,
        "echo failed > ws/notes.txt; exit 17",
        grant("ws", input),
    )
    .unwrap();
    assert_eq!(result.exit_code, 17);
    assert!(!result.refused.is_empty());
    assert_eq!(
        std::fs::read_to_string(inside.join("notes.txt")).unwrap(),
        "hello\n"
    );

    let input = reviewed_workspace(
        &inside,
        Arc::new(|p: &Pending| {
            assert!(
                p.review.contains("-hello") && p.review.contains("+changed"),
                "{}",
                p.review
            );
            Decision::AllowWithout(vec!["skip".into()])
        }),
    )
    .unwrap();
    let result = shell(
        &vm,
        "echo changed > ws/notes.txt; echo no > ws/skip",
        grant("ws", input),
    )
    .unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(
        std::fs::read_to_string(inside.join("notes.txt")).unwrap(),
        "changed\n",
        "{result:?}"
    );
    assert!(!inside.join("skip").exists());
    assert_eq!(result.refused.len(), 1);
    assert!(result.refused[0].contains("skip"));
}

#[test]
fn scratch_is_writable_only_for_one_boot_and_preserves_binary_output() {
    let Some(_) = executor() else { return };
    let (_temp, inside) = tree();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_capos"));
    command
        .args([
            "exec",
            "--cpus",
            "1",
            "--ram-mib",
            "512",
            "--timeout",
            "60",
            "--scratch",
        ])
        .arg(format!("ws={}", inside.display()))
        .args([
            "--",
            "sh",
            "-ec",
            r#"
            test "$(cat ws/notes.txt)" = hello
            test ! -e "$HOME/state"
            touch "$CARGO_TARGET_DIR/first-output"
            test ! /ctl/run.sh -nt "$CARGO_TARGET_DIR/first-output"
            test ! ws/notes.txt -nt "$CARGO_TARGET_DIR/first-output"
            echo changed > ws/notes.txt
            test "$(cat ws/notes.txt)" = changed
            touch "$HOME/state" "$TMPDIR/state" "$CARGO_TARGET_DIR/state"
            test -z "$(ls -A /ctl/changes)"
            printf '\000\377\200'
            printf '\376' >&2
        "#,
        ]);
    for _ in 0..2 {
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(output.stdout, [0, 255, 128]);
        assert!(output.stderr.ends_with(&[254]));
        assert!(!stderr.contains("export from exec"), "{stderr}");
        assert_eq!(
            std::fs::read_to_string(inside.join("notes.txt")).unwrap(),
            "hello\n"
        );
    }
}

#[test]
fn offline_exec_reports_truncation_and_enforces_the_boot_deadline() {
    let Some(_) = executor() else { return };
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .arg("exec")
            .args(args)
            .output()
            .unwrap()
    };
    let output = run(&["--", "head", "-c", "4194305", "/dev/zero"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(output.stdout.len(), 4 * 1024 * 1024);
    assert!(stderr.contains("stdout truncated"), "{stderr}");
    let output = run(&["--timeout", "1", "--", "sleep", "30"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("killed after 1"));
}

#[test]
fn pipe_streams_before_eof_and_transfers_large_binary_input() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    let Some(_) = executor() else { return };
    let mut child = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args([
            "exec",
            "--pipe",
            "--timeout",
            "20",
            "--",
            "sh",
            "-ec",
            r#"
            if touch /ctl/no 2>/dev/null; then exit 99; fi
            printf ready
            cat
            printf '\377done' >&2
            exit 23
        "#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 5];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut ready)
        .unwrap();
    assert_eq!(&ready, b"ready");
    let mut stdin = child.stdin.take().unwrap();
    let data = common::megabytes(5);
    let sender = std::thread::spawn(move || stdin.write_all(&data));
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(23), "{stderr}");
    sender.join().unwrap().unwrap();
    assert!(output.stderr.starts_with(b"\xffdone"), "{stderr}");
    assert_eq!(output.stdout.len(), 5 * 1024 * 1024);
    assert!(output.stdout == common::megabytes(5));
}

#[test]
fn pipe_does_not_need_eof_when_a_command_exits_or_times_out() {
    use std::process::{Command, Stdio};
    let Some(_) = executor() else { return };
    for (timeout, command, expected) in [("10", "exit 9", 9), ("2", "cat", 2)] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_capos"))
            .args([
                "exec",
                "--pipe",
                "--timeout",
                timeout,
                "--",
                "sh",
                "-c",
                command,
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _open = child.stdin.take().unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(expected), "{output:?}");
        if expected == 2 {
            assert!(String::from_utf8_lossy(&output.stderr).contains("killed after"));
        }
    }
}

#[test]
fn aggregate_control_limit_stops_the_helper_before_completion() {
    let Some(_) = executor() else { return };
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
        .args([
            "exec",
            "--control-mib",
            "1",
            "--timeout",
            "10",
            "--",
            "sh",
            "-ec",
            "head -c 600000 /dev/zero; head -c 600000 /dev/zero >&2; sleep 20",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("exceeded 1 MiB control limit"));
}

#[test]
fn pipe_stops_if_the_downstream_reader_disconnects() {
    use std::process::{Command, Stdio};
    let Some(_) = executor() else { return };
    let mut child = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--pipe", "--timeout", "10", "--", "yes"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Broken pipe"),
        "{output:?}"
    );
}

fn sample_caller() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../probes/exec-result.py")
}

#[test]
fn structured_result_script_distinguishes_all_outcomes() {
    let Some(_) = vm_config() else { return };
    let temp = tempfile::tempdir().unwrap();
    let script = sample_caller();
    let run = |name: &str, args: &[&str], envs: &[(&str, &str)]| {
        let result = temp.path().join(format!("{name}.json"));
        let mut command = std::process::Command::new("python3");
        command
            .arg(&script)
            .arg(env!("CARGO_BIN_EXE_capos"))
            .args(args)
            .env("CAPOS_EXEC_RESULT", &result);
        for (key, value) in envs {
            command.env(key, value);
        }
        let output = command.output().unwrap();
        let outcome = ExecOutcome::parse(&std::fs::read(&result).unwrap()).unwrap();
        (output, outcome)
    };

    let (output, outcome) = run(
        "success",
        &["--timeout", "60", "--", "sh", "-c", "exit 0"],
        &[],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.error_code, None);

    let (output, outcome) = run(
        "exit-1",
        &["--timeout", "60", "--", "sh", "-c", "exit 1"],
        &[],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(1));
    assert_eq!(outcome.error_code, None);

    let (output, outcome) = run(
        "self-124",
        &["--timeout", "60", "--", "sh", "-c", "exit 124"],
        &[],
    );
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(124));
    assert_eq!(outcome.error_code, None);

    let (output, outcome) = run("timeout", &["--timeout", "1", "--", "sleep", "30"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(outcome.outcome, ResultOutcome::TimedOut);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.error_code, Some(ErrorCode::Timeout));
    assert!(outcome.duration_ms >= 1000, "{outcome:?}");

    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    let refused = format!("bad/name={}", workspace.display());
    let (output, outcome) = run("refused", &["--workspace", &refused, "--", "true"], &[]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(outcome.outcome, ResultOutcome::Denied);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.error_code, Some(ErrorCode::Denied));

    let (output, outcome) = run(
        "helper",
        &["--timeout", "10", "--", "true"],
        &[
            ("CAPOS_LIBKRUN", "/nonexistent/capos-libkrun"),
            ("CAPOS_ROOTFS", "/nonexistent/capos-rootfs"),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(outcome.outcome, ResultOutcome::EnvironmentError);
    assert_eq!(outcome.exit_code, None);
    assert_eq!(outcome.error_code, Some(ErrorCode::EnvironmentFailed));
}

#[test]
fn structured_result_survives_untrusted_output() {
    use std::process::Stdio;
    let Some(_) = vm_config() else { return };
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("result.json");
    let fake =
        r#"{"version":1,"outcome":"completed","exit_code":0,"error_code":null,"duration_ms":0}"#;
    let script = format!(
        "printf '%s\\n' '{fake}'
         printf '\\377\\376\\n'
         head -c 4194305 /dev/zero
         printf '%s\\n' '{fake}' >&2
         printf '\\376\\377\\n' >&2
         head -c 4194305 /dev/zero >&2
         exit 7"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--result"])
        .arg(&result)
        .args(["--timeout", "60", "--", "sh", "-c", &script])
        .output()
        .unwrap();
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(7), "{stderr_text}");
    let outcome = ExecOutcome::parse(&std::fs::read(&result).unwrap()).unwrap();
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(7));
    assert_eq!(outcome.error_code, None);
    let text = std::fs::read_to_string(&result).unwrap();
    assert!(
        text.starts_with("{\"version\":1,\"outcome\":\"completed\",\"exit_code\":7,"),
        "{text}"
    );
    assert!(output.stdout.starts_with(fake.as_bytes()));
    assert!(output.stdout.windows(2).any(|pair| pair == [0xff, 0xfe]));
    assert!(output.stdout.len() == 4 * 1024 * 1024);
    assert!(output.stderr.windows(2).any(|pair| pair == [0xfe, 0xff]));
    assert!(stderr_text.contains("stderr truncated at 4194304 bytes"));
    assert!(stderr_text.contains(fake));

    let pipe_result = temp.path().join("pipe.json");
    let pipe_script = format!(
        "printf '%s\\n' '{fake}'
         printf '\\377\\376\\n'
         head -c 1048576 /dev/zero
         printf '%s\\n' '{fake}' >&2
         printf '\\376\\377\\n' >&2
         head -c 1048576 /dev/zero >&2
         exit 9"
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--result"])
        .arg(&pipe_result)
        .args(["--pipe", "--timeout", "60", "--", "sh", "-c", &pipe_script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(9),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let outcome = ExecOutcome::parse(&std::fs::read(&pipe_result).unwrap()).unwrap();
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(9));
    let text = std::fs::read_to_string(&pipe_result).unwrap();
    assert!(
        text.starts_with("{\"version\":1,\"outcome\":\"completed\",\"exit_code\":9,"),
        "{text}"
    );
    assert!(output.stdout.starts_with(fake.as_bytes()));
    assert!(output.stdout.windows(2).any(|pair| pair == [0xff, 0xfe]));
    assert!(output.stdout.len() > 1048576);
    assert!(output.stderr.starts_with(fake.as_bytes()));
    assert!(output.stderr.windows(2).any(|pair| pair == [0xfe, 0xff]));
}

#[test]
fn structured_result_keeps_deferred_review_exports() {
    use std::os::unix::fs::PermissionsExt;
    let Some(_) = vm_config() else { return };
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("notes.txt"), "hello\n").unwrap();
    let result = temp.path().join("result.json");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
        .arg("--config-dir")
        .arg(&config)
        .args(["exec", "--result"])
        .arg(&result)
        .arg("--review")
        .arg(format!("ws={}", workspace.display()))
        .args([
            "--defer",
            "--timeout",
            "60",
            "--",
            "sh",
            "-c",
            "echo changed > ws/notes.txt; exit 0",
        ])
        .output()
        .unwrap();
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr_text}");
    let outcome = ExecOutcome::parse(&std::fs::read(&result).unwrap()).unwrap();
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(0));
    assert_eq!(outcome.error_code, None);
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes.txt")).unwrap(),
        "hello\n"
    );
    assert!(stderr_text.contains("saved change set"), "{stderr_text}");
}

#[test]
fn structured_result_preserves_cli_output_order_and_exit_status() {
    use std::process::{Command, Stdio};
    let Some(_) = vm_config() else { return };
    let temp = tempfile::tempdir().unwrap();
    let result = temp.path().join("result.json");
    let script = "printf 'one\\n'; printf 'two\\n' >&2; printf 'three\\n'; exit 23";
    let baseline = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--timeout", "60", "--", "sh", "-c", script])
        .output()
        .unwrap();
    let with_result = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--result"])
        .arg(&result)
        .args(["--timeout", "60", "--", "sh", "-c", script])
        .output()
        .unwrap();
    let stderr_text = String::from_utf8_lossy(&with_result.stderr);
    assert_eq!(baseline.status.code(), Some(23), "{stderr_text}");
    assert_eq!(with_result.status.code(), Some(23), "{stderr_text}");
    assert_eq!(baseline.stdout, b"one\nthree\n");
    assert_eq!(with_result.stdout, baseline.stdout);
    assert_eq!(with_result.stderr, baseline.stderr);
    let position = |needle: &str| {
        stderr_text
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle:?} in {stderr_text:?}"))
    };
    assert!(position("exec on executor") < position("two\n"));
    let outcome = ExecOutcome::parse(&std::fs::read(&result).unwrap()).unwrap();
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(23));
    assert_eq!(outcome.error_code, None);

    let pipe_result = temp.path().join("pipe.json");
    let pipe_script = "printf 'alpha\\n'; printf 'beta\\n' >&2; exit 5";
    let baseline = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args([
            "exec",
            "--pipe",
            "--timeout",
            "60",
            "--",
            "sh",
            "-c",
            pipe_script,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let with_result = Command::new(env!("CARGO_BIN_EXE_capos"))
        .args(["exec", "--result"])
        .arg(&pipe_result)
        .args(["--pipe", "--timeout", "60", "--", "sh", "-c", pipe_script])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(baseline.status.code(), Some(5));
    assert_eq!(with_result.status.code(), Some(5));
    assert_eq!(with_result.stdout, baseline.stdout);
    assert_eq!(with_result.stderr, baseline.stderr);
    assert!(with_result.stdout.starts_with(b"alpha\n"));
    assert!(with_result.stderr.starts_with(b"beta\n"));
    let outcome = ExecOutcome::parse(&std::fs::read(&pipe_result).unwrap()).unwrap();
    assert_eq!(outcome.outcome, ResultOutcome::Completed);
    assert_eq!(outcome.exit_code, Some(5));
}

#[path = "common/review.rs"]
mod review;

fn review_vm_export(deferred: bool) {
    let Some(runtime) = vm_config() else { return };
    for state in [
        review::Approval::Current,
        review::Approval::Revoked,
        review::Approval::Replaced,
    ] {
        review::check(
            &runtime.helper,
            &runtime.libkrun,
            &runtime.rootfs,
            deferred,
            state,
        );
    }
}

#[test]
fn revocation_while_reviewing_blocks_immediate_vm_exports() {
    review_vm_export(false);
}

#[test]
fn revocation_while_reviewing_preserves_but_blocks_deferred_vm_exports() {
    review_vm_export(true);
}

mod tty {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::process::{Child, Command};
    use std::ptr::null_mut;
    use std::time::Instant;

    pub(super) struct Session {
        master: File,
        slave: File,
        saved: libc::termios,
        child: Child,
    }

    fn attributes(file: &File) -> libc::termios {
        // SAFETY: tcgetattr fills the provided termios for an open descriptor.
        unsafe {
            let mut attrs = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(file.as_raw_fd(), &mut attrs), 0);
            attrs
        }
    }

    impl Session {
        fn new(script: &str, timeout: &str) -> Self {
            Self::start(script, timeout, None)
        }

        fn start(script: &str, timeout: &str, scratch: Option<&Path>) -> Self {
            let mut command = Command::new(env!("CARGO_BIN_EXE_capos"));
            command.args(["exec", "--tty", "--timeout", timeout]);
            if let Some(path) = scratch {
                command
                    .arg("--scratch")
                    .arg(format!("src={}", path.display()));
            }
            command.args(["--", "sh", "-ec", script]);
            Self::spawn(command)
        }

        pub(super) fn spawn(mut command: Command) -> Self {
            let (mut master, mut slave) = (-1, -1);
            let mut size = libc::winsize {
                ws_row: 31,
                ws_col: 93,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty returns two distinct owned descriptors on success.
            let (master, slave) = unsafe {
                assert_eq!(
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        null_mut(),
                        null_mut(),
                        std::ptr::from_mut(&mut size),
                    ),
                    0
                );
                (File::from_raw_fd(master), File::from_raw_fd(slave))
            };
            let saved = attributes(&slave);
            let child = command
                .stdin(slave.try_clone().unwrap())
                .stdout(slave.try_clone().unwrap())
                .stderr(slave.try_clone().unwrap())
                .spawn()
                .unwrap();
            Self {
                master,
                slave,
                saved,
                child,
            }
        }

        pub(super) fn resize(&self, rows: u16, cols: u16) {
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: TIOCSWINSZ reads the supplied winsize from a live pointer.
            assert_eq!(
                unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) },
                0
            );
        }

        pub(super) fn expect(&mut self, expected: &str) {
            let mut output = Vec::new();
            let until = Instant::now() + Duration::from_secs(12);
            while !String::from_utf8_lossy(&output).contains(expected) {
                let mut poll = libc::pollfd {
                    fd: self.master.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: poll borrows one valid descriptor entry.
                let ready = unsafe { libc::poll(&mut poll, 1, 100) };
                if ready > 0 {
                    let mut buf = [0; 512];
                    let n = self.master.read(&mut buf).unwrap();
                    output.extend_from_slice(&buf[..n]);
                } else {
                    assert!(
                        self.child.try_wait().unwrap().is_none() && Instant::now() < until,
                        "waiting for {expected}: {}",
                        String::from_utf8_lossy(&output)
                    );
                }
            }
        }

        pub(super) fn finish(mut self, code: i32) {
            // Leave the PTY output unread. Restoration must not wait for a drain.
            let until = Instant::now() + Duration::from_secs(8);
            while self.child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < until, "terminal did not close");
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(self.child.wait().unwrap().code(), Some(code));
            let attrs = attributes(&self.slave);
            assert_eq!(attrs.c_lflag, self.saved.c_lflag);
            assert_eq!(attrs.c_iflag, self.saved.c_iflag);
            assert_eq!(attrs.c_oflag, self.saved.c_oflag);
            assert_eq!(attrs.c_cflag, self.saved.c_cflag);
            assert_eq!(attrs.c_cc, self.saved.c_cc);
        }
    }

    #[test]
    fn deferred_review_checks_conflicts_and_consumes_only_after_approval() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let Some(_) = executor() else { return };
        let (temp, inside) = tree();
        let config = temp.path().join("private");
        fs::create_dir(&config).unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        let cli = || {
            let mut command = Command::new(env!("CARGO_BIN_EXE_capos"));
            command.arg("--config-dir").arg(&config);
            command
        };
        let run = |script: &str, timeout: &str| {
            cli()
                .args([
                    "exec",
                    "--timeout",
                    timeout,
                    "--defer",
                    "--review",
                    &format!("src={}", inside.display()),
                    "--",
                    "sh",
                    "-ec",
                    script,
                ])
                .output()
                .unwrap()
        };
        let file = inside.join("notes.txt");
        assert_eq!(
            run("echo failed > src/notes.txt; exit 4", "60")
                .status
                .code(),
            Some(4)
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello\n");
        let timed_out = run("echo changed > src/notes.txt; sleep 30", "3");
        assert!(!timed_out.status.success());
        assert!(
            String::from_utf8_lossy(&timed_out.stderr).contains("killed after 3"),
            "{timed_out:?}"
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello\n");
        let save = || {
            let out = run("echo changed > src/notes.txt", "60");
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stderr)
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .strip_prefix("capos: saved change set ")
                .unwrap()
                .to_owned()
        };
        let id = save();
        let action = |name: &str| {
            let mut command = cli();
            command.args([name, &id]);
            command
        };
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello\n");
        let diff = action("diff").output().unwrap();
        assert!(diff.status.success(), "{diff:?}");
        let text = String::from_utf8(diff.stdout).unwrap();
        assert!(
            text.contains("-hello") && text.contains("+changed"),
            "{text}"
        );
        assert!(!action("apply").output().unwrap().status.success());
        let mut session = Session::spawn(action("apply"));
        session.expect("allow?");
        assert!(!action("discard").output().unwrap().status.success());
        fs::write(&file, "later").unwrap();
        session.master.write_all(b"y\n").unwrap();
        session.finish(2);
        assert_eq!(fs::read_to_string(&file).unwrap(), "later");
        assert!(!action("diff").output().unwrap().status.success());
        fs::write(&file, "hello\n").unwrap();
        for (answer, code) in [("n\n", 2), ("y\n", 0)] {
            let mut session = Session::spawn(action("apply"));
            session.expect("allow?");
            session.master.write_all(answer.as_bytes()).unwrap();
            session.finish(code);
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed\n");
        assert!(!action("diff").output().unwrap().status.success());
        fs::write(&file, "hello\n").unwrap();
        let other = save();
        fs::write(config.join(format!("changes-{other}")), "damaged").unwrap();
        assert!(
            !cli()
                .args(["diff", &other])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            cli()
                .args(["discard", &other])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(fs::read_dir(&config).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello\n");
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn guest_receives_resize_and_ctrl_c_and_the_host_recovers() {
        let Some(_) = executor() else { return };
        let mut s = Session::new(
            r#"
            test -t 0 && test -t 1 && test -t 2 || exit 1
            test "$(stty size)" = "31 93"
            echo ready
            read -r text
            test "$text" = hello
            until test "$(stty size)" = "25 80"; do sleep 0.05; done
            echo resized
            exec sleep 90
        "#,
            "20",
        );
        s.expect("ready");
        s.resize(25, 80);
        s.master.write_all(b"hello\r").unwrap();
        s.expect("resized");
        s.master.write_all(&[3]).unwrap();
        s.finish(130);
    }

    #[test]
    fn interactive_shell_discards_scratch_changes_on_ctrl_d() {
        let Some(_) = executor() else { return };
        let (_temp, path) = tree();
        let mut s = Session::start(
            "cd src; export PS1=capos-ready; exec bash --noprofile --norc -i",
            "20",
            Some(&path),
        );
        s.expect("capos-ready");
        s.master
            .write_all(b"echo changed > notes.txt; cat notes.txt; pwd\r")
            .unwrap();
        s.expect("/work/src");
        s.master.write_all(&[4]).unwrap();
        s.finish(0);
        assert_eq!(
            std::fs::read_to_string(path.join("notes.txt")).unwrap(),
            "hello\n"
        );
    }

    #[test]
    fn normal_exit_escape_timeout_and_sigterm_restore_the_host_terminal() {
        let Some(_) = executor() else { return };
        Session::new("exit 42", "10").finish(42);
        let mut s = Session::new("echo ready; sleep 90", "10");
        s.expect("ready");
        s.master.write_all(&[0x1d]).unwrap();
        s.finish(2);
        Session::new("sleep 90", "2").finish(2);
        let mut s = Session::new("echo ready; sleep 90", "10");
        s.expect("ready");
        // SAFETY: this is our live test child.
        assert_eq!(unsafe { libc::kill(s.child.id() as _, libc::SIGTERM) }, 0);
        s.finish(2);
    }
}

#[test]
fn claude_check_enforces_messages_only_with_captured_and_streamed_io() {
    let Some(_) = executor() else { return };
    let (tmp, project) = tree();
    use std::os::unix::fs::PermissionsExt;
    let config = tmp.path().join("config");
    std::fs::create_dir(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    let binary = tmp.path().join("linux-cli");
    std::fs::write(&binary, r##"#!/bin/sh
set -eu
test "$ANTHROPIC_API_KEY" = capos-placeholder
test "$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" = 1
test "$CLAUDE_CODE_ATTRIBUTION_HEADER" = 0
test "$1" = --bare
test "$3" = --print
test "$4" = 'a $(exit 5) "prompt"'
test ! -e /work/cli/outside.txt
test ! -e /work/cli/inside
test "$PWD" = /work/project
echo scratch > notes.txt
url=https://api.anthropic.com
body='{"model":"claude","max_tokens":20,"messages":[{"role":"user","content":"hello"}],"stream":true}'
post() {
    curl -sS -o /dev/null -w '%{http_code}' --max-time 5 -d "$body" "$1"
}
for route in /api/event_logging/batch /v1/messages/count_tokens /v1/messages/ /v1/messages?extra=true; do
    test "$(post "$url$route")" = 403
done
test "$(post http://api.anthropic.com/v1/messages)" = 403
test "$(curl -s -o /dev/null -w '%{http_connect}' --max-time 5 https://telemetry.invalid/ || :)" = 403
test "$(curl -s -o /dev/null -w '%{http_connect}' --max-time 5 https://api.anthropic.com:8443/ || :)" = 403
curl -fsS --max-time 5 "$url/v1/messages?beta=true" -H 'content-type: application/json' \
    -d "$body" | grep 'capos-inference-ok'
test "$(post "$url/v1/messages")" = 403
"##).unwrap();
    for streaming in [false, true] {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_capos"));
        cmd.env("ANTHROPIC_API_KEY", "host-only-test-key")
            .env_remove("CAPOS_CLAUDE_ROOTFS")
            .arg("--config-dir")
            .arg(&config)
            .args([
                "claude",
                "--timeout",
                "30",
                "--max-requests",
                "1",
                "--check",
                "--binary",
            ])
            .arg(&binary);
        if streaming {
            cmd.args(["--pipe", "--project"]);
        } else {
            cmd.arg("--review");
        }
        let output = cmd
            .arg(&project)
            .args(["--", r#"a $(exit 5) "prompt""#])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("capos-inference-ok"));
        assert!(!stderr.contains("host-only-test-key") && !stderr.contains("prompt"));
        // The CLI logs only the outcome, even for a request over the limit.
        let mut requests = stderr
            .lines()
            .filter(|line| line.starts_with("request from exec on Claude inference "))
            .rev();
        assert!(
            requests.next().is_some_and(|s| s.ends_with(": denied")),
            "{stderr}"
        );
        assert!(
            requests.next().is_some_and(|s| s.ends_with(": ok")),
            "{stderr}"
        );
        assert!(!stderr.contains("inference request limit reached"));
        assert_eq!(stderr.contains("saved change set"), !streaming);
        assert_eq!(
            std::fs::read_to_string(project.join("notes.txt")).unwrap(),
            "hello\n"
        );
    }
}

#[test]
fn claude_rejects_extra_grants_or_missing_credentials_before_boot() {
    for args in [
        &["--check", "--destination", "extra=GET@https://example.org"][..],
        &["--check", "--pipe", "--review", "."],
        &["--max-requests", "0"],
        &["--check", "--project", ".", "--review", "."],
        &["--", "hello"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .env_remove("ANTHROPIC_API_KEY")
            .arg("claude")
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        let expected = match args[0] {
            "--" => "ANTHROPIC_API_KEY",
            "--max-requests" => "invalid value",
            _ => "Usage:",
        };
        assert!(stderr.contains(expected), "{stderr}");
    }
}

#[test]
fn subscription_shares_only_a_disposable_login_and_never_falls_back_to_a_key() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let Some(_) = executor() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let login = tmp.path().join("login");
    fs::create_dir(&login).unwrap();
    let file = login.join(".credentials.json");
    let before = r#"{"claudeAiOauth":{"accessToken":"fixture-access","refreshToken":"private-refresh","scopes":["user:profile","user:inference"]}}"#;
    fs::write(&file, before).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(login.join("settings.json"), "private-settings").unwrap();
    let binary = tmp.path().join("cli");
    // Only inspect local files. No HTTP client or external service is involved.
    fs::write(
        &binary,
        r##"#!/bin/sh
set -eu
test -z "${ANTHROPIC_API_KEY:-}${ANTHROPIC_AUTH_TOKEN:-}"
test "$1" = --safe-mode
test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude"
test ! -e "$CLAUDE_CONFIG_DIR/settings.json"
test ! -e /work/cli/login
test ! -e /work/project
test "$CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" = 1
test "$CLAUDE_CODE_GATEWAY_HINT_HEADERS" = 1
if grep -Eq 'fixture-access|private-refresh|fixture-setup' /ctl/run.sh; then exit 30; fi
if test -f "$CLAUDE_CONFIG_DIR/.credentials.json"; then
    cd "$CLAUDE_CONFIG_DIR"
    test -z "${CLAUDE_CODE_OAUTH_TOKEN:-}"
    test "$(stat -c %a .credentials.json)" = 600
    grep -q fixture-access .credentials.json
    if grep -Eq 'private-refresh|user:profile' .credentials.json; then exit 31; fi
    echo changed > .credentials.json
    echo config
else
    test "$CLAUDE_CODE_OAUTH_TOKEN" = fixture-setup
    echo setup
fi
test -z "$(timeout 2 socat -u VSOCK-CONNECT:2:1029 STDOUT 2>/dev/null || :)"
"##,
    )
    .unwrap();
    let run = |setup_token: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_capos"));
        cmd.args(["claude", "--subscription", "--timeout", "15", "--binary"])
            .arg(&binary)
            .env_remove("CAPOS_CLAUDE_ROOTFS")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env("CLAUDE_CONFIG_DIR", &login)
            .env("ANTHROPIC_API_KEY", "fixture-key");
        if setup_token {
            cmd.env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-setup")
                .arg("--pipe");
        }
        cmd.args(["--", "hello"]).output().unwrap()
    };
    for setup in [false, true] {
        let output = run(setup);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            if setup { "setup\n" } else { "config\n" }
        );
        let log = String::from_utf8_lossy(&output.stderr);
        assert!(!log.contains("fixture-") && !log.contains("private-refresh"));
        assert_eq!(fs::read_to_string(&file).unwrap(), before);
    }
    fs::write(file, "{}").unwrap();
    let output = run(false);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid Claude login"));
}

#[test]
fn metered_execution_distinguishes_control_limit_timeout_and_success() {
    let Some(_) = executor() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("result");
    let config = tmp.path().join("config");
    let project = tmp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
        .create(&config)
        .unwrap();
    for (command, timeout, expected) in [
        ("head -c 950000 /dev/zero", "10", None),
        (
            "touch ws/unwanted; head -c 600000 /dev/zero; head -c 600000 /dev/zero >&2; sleep 20",
            "10",
            Some(ErrorCode::ControlLimit),
        ),
        ("touch ws/unwanted; sleep 20", "1", Some(ErrorCode::Timeout)),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .arg("--config-dir")
            .arg(&config)
            .args(["exec", "--resources", "--result"])
            .arg(&path)
            .args([
                "--require-quota",
                "guest-ram",
                "--cpus",
                "1",
                "--ram-mib",
                "512",
                "--control-mib",
                "1",
                "--timeout",
                timeout,
                "--defer",
                "--review",
                &format!("ws={}", project.display()),
                "--",
                "sh",
                "-ec",
                command,
            ])
            .output()
            .unwrap();
        let outcome = ExecOutcome::parse(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            outcome.error_code,
            expected,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.status.code(),
            Some(if expected.is_none() { 0 } else { 2 })
        );
        let r = outcome.resources.unwrap();
        assert_eq!((r.vcpus, r.guest_ram_mib, r.control_limit_mib), (1, 512, 1));
        assert!(r.helper_elapsed_ms.unwrap() <= outcome.duration_ms);
        assert_eq!(
            r.control_exceeded,
            expected == Some(ErrorCode::ControlLimit)
        );
        assert_eq!(
            r.control_sampled_peak_bytes.unwrap() > 1024 * 1024,
            r.control_exceeded
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains("exit unconfirmed"));
        assert_eq!(std::fs::read_dir(&config).unwrap().count(), 0);
        assert!(!project.join("unwanted").exists());
    }
}

#[test]
fn snapshot_branches_isolate_edits_and_revalidate_review_and_cleanup() {
    use std::fs;
    let Some(vm) = vm_config() else { return };
    let tmp = review::setup(&vm.helper, &vm.libkrun, &vm.rootfs);
    let project = tmp.path().join("project");
    let private = tmp.path().join("private");
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .current_dir(&project)
            .arg("--config-dir")
            .arg(&private)
            .args(args)
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let notes = project.join("src/notes");
    fs::write(project.join("src/delete"), "old").unwrap();
    fs::write(project.join("src/.env"), "secret").unwrap();
    let plan = ok(&["plan", "--full"]);
    let approve = || {
        ok(&[
            "approve",
            "--fingerprint",
            plan.split_whitespace().last().unwrap(),
        ])
    };
    approve();
    let id = ok(&["snapshot", "create", "--app", "edit"]);
    fs::write(&notes, "host edit\n").unwrap();
    let a = ok(&["snapshot", "fork", &id]);
    let b = ok(&["snapshot", "fork", &id]);
    for (branch, value) in [(&a, "one"), (&b, "two")] {
        let cmd = format!(
            "test ! -e .env; cat notes; rm delete; echo {value} > notes; echo {value} > added"
        );
        let cmd = format!("{cmd}; cp notes /work/artifacts/report");
        assert_eq!(
            ok(&[
                "snapshot",
                "run",
                branch,
                "--artifact",
                "report",
                "--",
                "-ec",
                &cmd
            ]),
            "host"
        );
    }
    let reports = ok(&["artifact", "list"]);
    assert_eq!(reports.lines().count(), 2);
    assert!(reports.contains(&a) && reports.contains(&b));
    assert!(
        !run(&[
            "snapshot",
            "run",
            &b,
            "--",
            "-c",
            "echo bad > notes; exit 1"
        ])
        .status
        .success()
    );
    assert_eq!(
        ok(&[
            "snapshot",
            "run",
            &a,
            "--",
            "-ec",
            "test ! -f delete; cat notes added"
        ]),
        "one\none"
    );
    ok(&["snapshot", "restore", &a]);
    assert_eq!(
        ok(&[
            "snapshot",
            "run",
            &a,
            "--",
            "-ec",
            "test ! -f added; cat notes delete"
        ]),
        "host\nold"
    );
    ok(&["snapshot", "drop", &a]);
    assert_eq!(
        ok(&[
            "snapshot",
            "run",
            &b,
            "--",
            "-ec",
            "test ! -f delete; cat notes added"
        ]),
        "two\ntwo"
    );
    assert_eq!(fs::read_to_string(&notes).unwrap(), "host edit\n");
    assert!(String::from_utf8_lossy(&run(&["snapshot", "review", &b]).stderr).contains("conflict"));
    fs::write(&notes, "host\n").unwrap();
    let set = ok(&["snapshot", "review", &b]);
    let diff = ok(&["diff", &set]);
    assert!(
        diff.contains("+two") && diff.contains("delete") && diff.contains("added"),
        "{diff}"
    );
    fs::write(&notes, "changed again").unwrap();
    assert!(String::from_utf8_lossy(&run(&["apply", &set]).stderr).contains("conflict"));
    ok(&["revoke"]);
    assert!(!run(&["snapshot", "fork", &id]).status.success());
    approve();
    assert!(!run(&["snapshot", "fork", &id]).status.success());
    assert!(
        !run(&["snapshot", "run", &b, "--", "-c", "true"])
            .status
            .success()
    );
    assert!(String::from_utf8_lossy(&run(&["diff", &set]).stderr).contains("approval changed"));
    ok(&["snapshot", "drop", &id]);
    assert!(private.join(format!("snapshot-{id}/base")).is_dir());
    let last = run(&["snapshot", "drop", &b]);
    assert!(
        last.status.success() && String::from_utf8_lossy(&last.stderr).contains("snapshot removed")
    );
    assert!(!private.join(format!("snapshot-{id}")).exists());
    assert_eq!(fs::read_to_string(notes).unwrap(), "changed again");
}

#[test]
fn artifact_download_is_independent_of_review_and_never_overwrites() {
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let Some(vm) = vm_config() else { return };
    let tmp = review::setup(&vm.helper, &vm.libkrun, &vm.rootfs);
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .current_dir(tmp.path())
            .arg("--config-dir")
            .arg(tmp.path().join("private"))
            .args(args)
            .output()
            .unwrap()
    };
    fs::create_dir(tmp.path().join("scratch")).unwrap();
    let out = run(&[
        "exec",
        "--artifact",
        "report/test",
        "--artifact",
        "binary",
        "--review",
        "src=project/src",
        "--defer",
        "--scratch",
        "obj=scratch",
        "--",
        "sh",
        "-ec",
        "echo new > src/notes; echo intermediate > obj/build; mkdir artifacts/report; printf report > artifacts/report/test; chmod +x artifacts/report/test; printf '\\000\\377' > artifacts/binary",
    ]);
    assert!(out.status.success(), "{out:?}");
    let log = String::from_utf8(out.stderr).unwrap();
    let set = log
        .lines()
        .find_map(|s| s.strip_prefix("capos: saved change set "))
        .unwrap();
    let listing = run(&["artifact", "list"]);
    let batch: serde_json::Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(batch["manifest"]["source"], "exec:/work/artifacts");
    let files = batch["manifest"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let report = files.iter().find(|f| f["path"] == "report/test").unwrap();
    assert_eq!(report["bytes"], 6);
    assert_eq!(report["sha256"], format!("{:x}", Sha256::digest(b"report")));
    let id = batch["id"].as_str().unwrap();
    let get = |name: &str, dest: &str| run(&["artifact", "get", id, name, dest]);
    assert!(get("report/test", "download").status.success());
    assert!(run(&["discard", set]).status.success());
    assert!(!get("binary", "download").status.success());
    symlink("download", tmp.path().join("link")).unwrap();
    assert!(!get("binary", "link").status.success());
    assert!(!get("../binary", "out").status.success());
    assert!(!get("binary", "private/output").status.success());
    let dest = tmp.path().join("download");
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(dest).unwrap(), b"report");
    assert_eq!(
        fs::read(tmp.path().join("project/src/notes")).unwrap(),
        b"host\n"
    );
    assert!(!tmp.path().join("scratch/build").exists());
    assert!(run(&["artifact", "discard", id]).status.success());
    assert!(run(&["artifact", "list"]).stdout.is_empty());
}

#[test]
fn artifact_errors_reject_the_whole_batch_and_pending_edits() {
    let Some(vm) = vm_config() else { return };
    let tmp = review::setup(&vm.helper, &vm.libkrun, &vm.rootfs);
    for script in [
        "ln -s ok bad",
        "ln ok bad",
        "mkfifo bad",
        "true",
        "touch bad extra",
        "truncate -s 67108864 bad",
        "touch bad; exit 7",
    ] {
        let result = tmp.path().join("result");
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_capos"))
            .current_dir(tmp.path())
            .arg("--config-dir")
            .arg(tmp.path().join("private"))
            .args([
                "exec",
                "--result",
                "result",
                "--artifact",
                "ok",
                "--artifact",
                "bad",
                "--review",
                "src=project/src",
                "--defer",
                "--",
                "sh",
                "-ec",
                &format!("echo edit > src/notes; cd artifacts; echo ok > ok; {script}"),
            ])
            .output()
            .unwrap();
        let outcome = ExecOutcome::parse(&std::fs::read(result).unwrap()).unwrap();
        if script.ends_with("exit 7") {
            assert_eq!(out.status.code(), Some(7));
        } else {
            assert_eq!(out.status.code(), Some(3), "{script}: {out:?}");
            assert_eq!(outcome.error_code, Some(ErrorCode::ExportIncomplete));
        }
        assert_eq!(
            std::fs::read_dir(tmp.path().join("private"))
                .unwrap()
                .count(),
            1,
            "only catalog.toml should remain: {script}"
        );
    }
}
