//! Drive a complete offline Code Mode turn through the installed native CLI.
use super::*;
use capos::handlers::{Body, Destination, Response};
use clap::Parser;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn profiles_accept_only_a_project_offline_check_and_one_literal_prompt() {
    let parse = |args: &[&str]| {
        crate::Cli::try_parse_from(["capos", "codex"].into_iter().chain(args.iter().copied()))
    };
    assert!(parse(&["--check"]).is_err());
    assert!(parse(&["--native", "--check"]).is_ok());
    assert!(parse(&["--native", "--activation", "token", "--check"]).is_err());
    assert!(parse(&["--profile", "review", "--activation", "token", "--"]).is_ok());
    for flag in [
        "--native",
        "--binary=/tmp/codex",
        "--review",
        "-t",
        "--pipe",
        "--subscription",
        "--inherit-config",
        "--model=test",
        "--timeout=10",
        "--max-requests=2",
    ] {
        assert!(
            parse(&["--profile", "review", "--project", ".", flag]).is_err(),
            "accepted profile override {flag}"
        );
    }
    assert!(parse(&["--profile", "review", "--", "one", "two"]).is_err());
    let cli = parse(&["--profile", "review", "--check", "--", "--subscription"]).unwrap();
    let crate::Command::Codex(options) = cli.command else {
        unreachable!()
    };
    assert_eq!(options.prompt.as_deref(), Some("--subscription"));
    assert!(!options.subscription);
}

struct ShellCheck {
    route: CodexInference,
    succeeded: AtomicBool,
}

impl Destination for ShellCheck {
    fn describe(&self) -> String {
        self.route.describe()
    }

    fn origin(&self) -> String {
        self.route.origin()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        self.route.permits(method, path)
    }

    fn restrict(&self, _: &[String], _: &str) -> Outcome<Arc<dyn Destination>> {
        Err(Error::Denied("test destination".into()))
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body<'_>,
    ) -> Outcome<Response> {
        let bytes = body.into_bytes(32 * 1024 * 1024).unwrap();
        // Keep the normal request validation, including on the tool output.
        let mut reply = self
            .route
            .request(method, path, headers, Body::from_slice(&bytes))?;
        let request: Value = serde_json::from_slice(&bytes).unwrap();
        let input = request["input"].as_array().unwrap();
        if let Some(output) = input
            .iter()
            .find(|x| x["type"] == "custom_tool_call_output" && x["call_id"] == "call_shell")
        {
            self.succeeded.store(
                output["output"].to_string().contains("capos-shell-ok"),
                Ordering::SeqCst,
            );
            return Ok(reply);
        }

        let item = json!({
            "type": "custom_tool_call", "id":"ct_shell", "call_id":"call_shell",
            "namespace":"functions", "name":"exec", "status":"completed",
            "input": r#"text(await tools.exec_command({cmd:"/bin/cat check.txt"}))"#
        });
        let events = [
            json!({"type":"response.created","response":{"id":"resp_shell","status":"in_progress","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp_shell","status":"completed","output":[item]}}),
        ];
        let stream: String = events
            .into_iter()
            .enumerate()
            .map(|(i, mut event)| {
                event["sequence_number"] = json!(i);
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        reply.body = Body::from_bytes(stream.into_bytes());
        Ok(reply)
    }
}

#[test]
#[ignore = "requires an installed native Codex CLI with Code Mode"]
fn installed_codex_executes_a_shell_command_offline() {
    let check = Arc::new(ShellCheck {
        route: CodexInference::check_subscription().with_request_limit(2),
        succeeded: AtomicBool::new(false),
    });
    let session = Codex {
        root: native::staging_root().unwrap(),
        binary: binary(None).unwrap(),
        settings: settings::render(&check.route.base_url(), false, None).unwrap(),
        streams: Streams {
            pipe: false,
            tty: false,
        },
        timeout: Duration::from_secs(20),
        interrupts: Interrupts::install().unwrap(),
    };
    let work = session.root.path().join("scratch/work");
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("check.txt"), "capos-shell-ok").unwrap();
    let args = [
        "--no-daemon",
        "exec",
        "--ephemeral",
        "--skip-git-repo-check",
        "--model=gpt-6.3-astra",
        "Read check.txt",
    ]
    .map(String::from);
    let grants = vec![("inference".into(), Handler::Destination(check.clone()))];
    assert_eq!(session.launch(&args, grants).unwrap(), 0);
    assert!(
        check.succeeded.load(Ordering::SeqCst),
        "Codex did not return the contents of check.txt"
    );
}
