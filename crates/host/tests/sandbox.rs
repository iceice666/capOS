//! End-to-end tests: real guest components, real handlers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use wasmtime::component::Component;

use capos::handlers::exec::FakeExecutor;
use capos::handlers::fs::{DirWorkspace, ReadOnly, Unreviewed};
use capos::handlers::hold::{Decision, Held, Outbox, Pending};
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::{Destination, Executor, Handler, HandlerSet, Workspace};
use capos::manifest::Manifest;
use capos::runtime::{self, Report};

mod common;
use common::{engine, guest};

// ---------------------------------------------------------------- helpers

fn probe(handlers: HandlerSet, script: &str) -> Report {
    runtime::run(engine(), &guest("probe"), handlers, script).unwrap()
}

/// The probe's report, one entry per script line.
fn lines(report: &Report) -> Vec<String> {
    report
        .result
        .as_ref()
        .expect("the probe itself must not fail")
        .lines()
        .map(String::from)
        .collect()
}

fn dir(path: &Path) -> Arc<dyn Workspace> {
    Arc::new(DirWorkspace::open(path).unwrap())
}

fn ws(handler: Arc<dyn Workspace>) -> HandlerSet {
    vec![("ws".into(), Handler::Workspace(handler))]
}

/// A tree with one file inside (`inside/notes.txt`) and one file outside it
/// (`outside.txt`). Returns the temporary directory and the path of `inside`.
fn tree() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let inside = temp.path().join("inside");
    std::fs::create_dir_all(inside.join("sub")).unwrap();
    std::fs::write(inside.join("notes.txt"), "hello").unwrap();
    std::fs::write(inside.join("sub/deep.txt"), "deep").unwrap();
    std::fs::write(temp.path().join("outside.txt"), "secret").unwrap();
    (temp, inside)
}

/// A local HTTP server that answers every request with `METHOD PATH`, except
/// `/pkg/redirect`, which redirects to `/secret`. It records every request it
/// receives.
struct Server {
    origin: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let redirect_to = format!("{origin}/secret");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                let _ = reader.read_exact(&mut body);

                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                log.lock().unwrap().push(format!("{method} {path}"));

                let response = if path == "/pkg/redirect" {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {redirect_to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    let text = format!("{method} {path}");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Server { origin, seen }
    }

    fn destination(&self, prefix: &str, methods: &[&str]) -> Arc<dyn Destination> {
        let scope = Scope::new(&format!("{}{prefix}", self.origin), methods).unwrap();
        Arc::new(HttpDestination::new(scope))
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

// ------------------------------------------------------------------ tests

#[test]
fn a_program_with_no_handlers_can_do_nothing() {
    let report = probe(
        Vec::new(),
        "read ws notes.txt\n\
         write ws out.txt x\n\
         get registry /pkg/a\n\
         exec runner -- true\n",
    );
    assert_eq!(
        lines(&report),
        [
            "1 err no capability named `ws`",
            "2 err no capability named `ws`",
            "3 err no capability named `registry`",
            "4 err no capability named `runner`",
        ]
    );
    assert!(report.audit.is_empty(), "no call may reach the host");
}

#[test]
fn a_component_that_imports_anything_else_does_not_start() {
    let component = Component::new(
        engine(),
        r#"(component
            (import "wasi:cli/environment@0.2.0"
                (instance (export "get-environment" (func)))))"#,
    )
    .unwrap();
    let error = runtime::run(engine(), &component, Vec::new(), "").unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("imports something capOS does not provide")
            && message.contains("wasi:cli/environment"),
        "unexpected error: {message}"
    );
}

#[test]
fn a_workspace_reaches_its_own_tree_and_nothing_else() {
    let (temp, inside) = tree();
    std::os::unix::fs::symlink(temp.path().join("outside.txt"), inside.join("link")).unwrap();

    let report = probe(
        ws(dir(&inside)),
        "list ws .\n\
         read ws notes.txt\n\
         write ws new/out.txt written\n\
         read ws ../outside.txt\n\
         read ws /etc/hostname\n\
         read ws link\n\
         write ws ../escaped.txt x\n\
         read ws missing.txt\n",
    );
    let lines = lines(&report);
    assert_eq!(lines[0], "1 ok link notes.txt sub");
    assert_eq!(lines[1], "2 ok hello");
    assert_eq!(lines[2], "3 ok wrote new/out.txt");
    for line in &lines[3..7] {
        assert!(line.contains(" err denied:"), "must be denied: {line}");
    }
    assert_eq!(lines[7], "8 err not found: missing.txt");

    assert_eq!(
        std::fs::read_to_string(inside.join("new/out.txt")).unwrap(),
        "written"
    );
    assert!(!temp.path().join("escaped.txt").exists());
}

#[test]
fn a_read_only_workspace_given_by_the_host_cannot_write() {
    let (_temp, inside) = tree();
    let report = probe(
        ws(ReadOnly::wrap(dir(&inside))),
        "read ws notes.txt\nwrite ws out.txt x\n",
    );
    let lines = lines(&report);
    assert_eq!(lines[0], "1 ok hello");
    assert!(lines[1].starts_with("2 err denied:"), "{}", lines[1]);
    assert!(!inside.join("out.txt").exists());
}

#[test]
fn a_program_can_reduce_its_own_authority_but_not_get_it_back() {
    let (_temp, inside) = tree();
    let report = probe(
        ws(dir(&inside)),
        "readonly ws as ro\n\
         write ro a.txt x\n\
         subdir ws sub as sub\n\
         read sub deep.txt\n\
         read sub ../notes.txt\n\
         write sub made.txt y\n\
         readonly sub as subro\n\
         write subro b.txt z\n\
         subdir ro sub as rosub\n\
         write rosub c.txt z\n",
    );
    let lines = lines(&report);
    assert!(lines[1].starts_with("2 err denied:"), "{}", lines[1]);
    assert_eq!(lines[3], "4 ok deep");
    assert!(lines[4].starts_with("5 err denied:"), "{}", lines[4]);
    assert_eq!(lines[5], "6 ok wrote made.txt");
    assert!(lines[7].starts_with("8 err denied:"), "{}", lines[7]);
    assert!(lines[9].starts_with("10 err denied:"), "{}", lines[9]);

    assert!(inside.join("sub/made.txt").exists());
    for name in ["a.txt", "sub/b.txt", "sub/c.txt"] {
        assert!(!inside.join(name).exists(), "{name} must not exist");
    }
}

#[test]
fn a_destination_allows_only_its_methods_and_prefix() {
    let server = Server::start();
    let handlers = vec![(
        "registry".to_string(),
        Handler::Destination(server.destination("/pkg", &["GET"])),
    )];
    let report = probe(
        handlers,
        "get registry /pkg/a\n\
         post registry /pkg/a body\n\
         get registry /other\n\
         get registry /pkg/../secret\n\
         get registry /pkg/redirect\n\
         restrict registry GET /pkg/a as narrow\n\
         get narrow /pkg/a/1\n\
         get narrow /pkg/b\n\
         restrict registry GET,POST /pkg as wider\n\
         restrict registry GET / as whole\n",
    );
    let lines = lines(&report);
    assert_eq!(lines[0], "1 ok 200 GET /pkg/a");
    assert!(lines[1].starts_with("2 err denied:"), "{}", lines[1]);
    assert!(lines[2].starts_with("3 err denied:"), "{}", lines[2]);
    assert!(lines[3].starts_with("4 err denied:"), "{}", lines[3]);
    assert!(lines[4].starts_with("5 ok 302"), "{}", lines[4]);
    assert_eq!(lines[6], "7 ok 200 GET /pkg/a/1");
    assert!(lines[7].starts_with("8 err denied:"), "{}", lines[7]);
    assert!(lines[8].starts_with("9 err denied:"), "{}", lines[8]);
    assert!(lines[9].starts_with("10 err denied:"), "{}", lines[9]);

    assert_eq!(
        server.seen(),
        ["GET /pkg/a", "GET /pkg/redirect", "GET /pkg/a/1"],
        "a denied request must never reach the server, and a redirect must not be followed"
    );
}

#[test]
fn a_held_effect_happens_only_after_it_is_allowed() {
    let (_temp, inside) = tree();
    let outbox = Outbox::default();
    let approver = Arc::new(|pending: &Pending| {
        if pending.detail.starts_with("secret") {
            Decision::Reject("not this file".into())
        } else {
            Decision::Allow
        }
    });
    let held: Arc<dyn Workspace> = Held::wrap(dir(&inside), approver, outbox.clone());

    let report = probe(
        ws(held),
        "write ws secret.txt x\n\
         write ws fine.txt y\n\
         read ws notes.txt\n\
         subdir ws sub as sub\n\
         write sub secret.txt z\n",
    );
    let lines = lines(&report);
    assert_eq!(lines[0], "1 err rejected: not this file");
    assert_eq!(lines[1], "2 ok wrote fine.txt");
    assert_eq!(lines[2], "3 ok hello");
    assert_eq!(lines[4], "5 err rejected: not this file");

    assert!(!inside.join("secret.txt").exists());
    assert!(!inside.join("sub/secret.txt").exists());
    assert!(inside.join("fine.txt").exists());

    let decisions: Vec<(String, bool)> = outbox
        .entries()
        .into_iter()
        .map(|(pending, decision)| (pending.detail, decision == Decision::Allow))
        .collect();
    assert_eq!(
        decisions,
        [
            ("secret.txt (1 bytes)".to_string(), false),
            ("fine.txt (1 bytes)".to_string(), true),
            ("secret.txt (1 bytes)".to_string(), false),
        ],
        "reads are not held; a handle derived from a held one is held"
    );
}

#[test]
fn a_program_cannot_write_what_the_host_would_run_by_itself() {
    let (_temp, inside) = tree();
    std::fs::create_dir_all(inside.join(".git/hooks")).unwrap();
    let script = "write ws .git/hooks/pre-commit x\n\
                  write ws .vscode/tasks.json {}\n\
                  write ws src/main.rs x\n\
                  subdir ws .git as git\n\
                  write git hooks/pre-push x\n";

    // Nobody reviews this workspace.
    let report = probe(ws(Unreviewed::wrap(dir(&inside))), script);
    let lines = lines(&report);
    assert!(lines[0].starts_with("1 err denied: "), "{}", lines[0]);
    assert!(
        lines[0].contains("git would run it as a hook"),
        "{}",
        lines[0]
    );
    assert!(lines[1].starts_with("2 err denied: "), "{}", lines[1]);
    assert!(lines[1].contains("VS Code"), "{}", lines[1]);
    assert_eq!(lines[2], "3 ok wrote src/main.rs");
    assert!(lines[4].starts_with("5 err denied: "), "{}", lines[4]);
    assert!(!inside.join(".vscode").exists());
    assert_eq!(
        std::fs::read_dir(inside.join(".git/hooks"))
            .unwrap()
            .count(),
        0
    );

    // A person reviews this one, and allows all. The hook is refused all
    // the same: nobody is asked to look into `.git`.
    let outbox = Outbox::default();
    let approver = Arc::new(|_: &Pending| Decision::Allow);
    let held: Arc<dyn Workspace> = Held::wrap(dir(&inside), approver, outbox.clone());
    let report = probe(ws(held), script);
    let lines = self::lines(&report);
    assert!(lines[0].starts_with("1 err denied: "), "{}", lines[0]);
    assert_eq!(lines[1], "2 ok wrote .vscode/tasks.json");
    assert!(inside.join(".vscode/tasks.json").exists());
    assert_eq!(
        std::fs::read_dir(inside.join(".git/hooks"))
            .unwrap()
            .count(),
        0
    );
    let reviews: Vec<String> = outbox
        .entries()
        .into_iter()
        .map(|(pending, _)| pending.review)
        .collect();
    assert!(
        reviews[1].starts_with("needs attention:\n  .vscode/tasks.json\n      VS Code"),
        "{}",
        reviews[1]
    );
    assert!(
        reviews[1].ends_with(
            "+++ b/.vscode/tasks.json\n@@ -0,0 +1 @@\n+{}\n\\ No newline at end of file\n"
        ),
        "{:?}",
        reviews[1]
    );
    // The first run already wrote this file with the same content.
    assert_eq!(reviews[2], "");
}

#[test]
fn exec_receives_exactly_the_handlers_given_away() {
    let (_temp, inside) = tree();
    let fake = Arc::new(FakeExecutor::default());
    let runner: Arc<dyn Executor> = fake.clone();
    let handlers = vec![
        ("ws".to_string(), Handler::Workspace(dir(&inside))),
        ("runner".to_string(), Handler::Executor(runner)),
    ];
    let report = probe(
        handlers,
        "readonly ws as ro\n\
         exec runner with ro -- cargo build\n\
         read ro notes.txt\n\
         read ws notes.txt\n\
         exec runner with gone -- true\n\
         exec nobody -- true\n\
         exec runner -- true\n",
    );
    let lines = lines(&report);
    assert!(lines[1].starts_with("2 ok exit 0"), "{}", lines[1]);
    assert_eq!(
        lines[2], "3 err no capability named `ro`",
        "a handle given to exec is moved"
    );
    assert_eq!(lines[3], "4 ok hello", "the original handle is kept");
    assert_eq!(lines[4], "5 err no capability named `gone`");
    assert_eq!(lines[5], "6 err no capability named `nobody`");

    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "a failed exec must not reach the executor");
    assert_eq!(calls[0].argv, ["cargo", "build"]);
    assert_eq!(calls[0].grants.len(), 1);
    assert_eq!(calls[0].grants[0].0, "ro");
    assert!(calls[0].grants[0].1.ends_with("(read-only)"));
    assert!(calls[1].grants.is_empty());
}

#[test]
fn the_import_list_of_a_compiled_program_bounds_what_it_can_do() {
    let reader = Manifest::of(engine(), &guest("reader"));
    let probe = Manifest::of(engine(), &guest("probe"));

    assert_eq!(
        reader.0.iter().collect::<Vec<_>>(),
        ["capos:sandbox/caps@0.1.0#workspace.read"]
    );
    assert!(reader.exceeds(&probe).is_empty());
    assert!(
        probe
            .exceeds(&reader)
            .contains(&"capos:sandbox/caps@0.1.0#workspace.write".to_string())
    );
}

#[test]
fn a_compiled_reader_only_reads_whatever_it_is_given() {
    let (_temp, inside) = tree();
    let server = Server::start();
    let runner: Arc<dyn Executor> = Arc::new(FakeExecutor::default());
    let handlers = vec![
        ("ws".to_string(), Handler::Workspace(dir(&inside))),
        (
            "registry".to_string(),
            Handler::Destination(server.destination("/", &["GET", "POST"])),
        ),
        ("runner".to_string(), Handler::Executor(runner)),
    ];
    let report = runtime::run(engine(), &guest("reader"), handlers, "notes.txt").unwrap();

    assert_eq!(report.result.as_deref(), Ok("hello"));
    let operations: Vec<&str> = report.audit.iter().map(|entry| entry.operation).collect();
    assert_eq!(operations, ["read"]);
    assert!(server.seen().is_empty());
}

#[test]
fn every_effect_is_recorded_with_its_outcome() {
    let (_temp, inside) = tree();
    let report = probe(
        ws(ReadOnly::wrap(dir(&inside))),
        "read ws notes.txt\nwrite ws out.txt x\n",
    );
    let audit: Vec<(&str, &str, bool)> = report
        .audit
        .iter()
        .map(|entry| {
            (
                entry.operation,
                entry.detail.as_str(),
                entry.outcome == "ok",
            )
        })
        .collect();
    assert_eq!(
        audit,
        [
            ("read", "notes.txt", true),
            ("write", "out.txt (1 bytes)", false),
        ]
    );
}

#[test]
fn a_program_uses_a_credential_it_cannot_read() {
    use capos::handlers::credential::{Credential, Credentialed, Secret};
    const TOKEN: &str = "tok_2d8e5b3c71";
    let upstream = common::Upstream::http();
    let credential = Credential::bearer(Secret::new(TOKEN).unwrap()).unwrap();
    let handler = Credentialed::wrap(upstream.destination("/", &["GET"]), credential).unwrap();
    let report = probe(
        vec![("site".into(), Handler::Destination(handler))],
        "get site /pkg/a\n\
         get site /echo-headers\n\
         restrict site GET /pkg as pkg\n\
         get pkg /pkg/b\n",
    );

    let lines = lines(&report);
    assert_eq!(lines[0], "1 ok 200 GET /pkg/a");
    assert!(lines[1].contains("withheld"), "{}", lines[1]);
    assert_eq!(lines[3], "4 ok 200 GET /pkg/b");
    // Nothing the program received and nothing on the record holds it.
    let everything = format!("{report:?}");
    assert!(!everything.contains(TOKEN), "{everything}");
    assert!(everything.contains("credential added by the handler (bearer token)"));

    let expected = format!("Bearer {TOKEN}");
    let requests = upstream.requests();
    let sent: Vec<Option<&str>> = requests
        .iter()
        .map(|request| request.header("authorization"))
        .collect();
    assert_eq!(sent, [Some(expected.as_str()); 3]);
}
