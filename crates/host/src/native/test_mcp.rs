//! Stdio MCP bridge running inside the agent sandbox. The host broker checks
//! every argument and gets approval independently of this client.
use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

const REQUEST_LIMIT: usize = 4096;
const RESPONSE_LIMIT: usize = 1024 * 1024;
const STDIO_LIMIT: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(400);

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize)]
struct Reply {
    output: String,
    error: bool,
}

fn run(socket: &Path, args: &[String]) -> Result<Reply> {
    let mut request = serde_json::to_vec(args)?;
    request.push(b'\n');
    ensure!(request.len() <= REQUEST_LIMIT, "test request exceeds 4 KiB");
    let mut stream = UnixStream::connect(socket)?;
    let deadline = Instant::now() + TIMEOUT;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream.write_all(&request)?;
    let mut response = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        stream.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))?;
        let n = stream.read(&mut chunk)?;
        ensure!(n > 0, "incomplete test response");
        ensure!(
            response.len() + n <= RESPONSE_LIMIT,
            "test response exceeds 1 MiB"
        );
        response.extend_from_slice(&chunk[..n]);
        if chunk[..n].contains(&b'\n') {
            ensure!(response.ends_with(b"\n"), "invalid test response");
            return Ok(serde_json::from_slice(&response)?);
        }
    }
}

fn tool() -> Value {
    json!({
        "name": "cargo_test",
        "description": "Request human approval for one offline cargo test with local sockets in a temporary project copy. Pass arguments after cargo test as separate strings. Supports -p/--package NAME, --lib, --test NAME, --bin NAME, an optional test name, and -- followed by --nocapture, --exact or --test-threads=1. No shell.",
        "inputSchema": {
            "type": "object",
            "properties": {"args": {"type": "array", "items": {"type": "string"}}},
            "additionalProperties": false
        }
    })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn respond(socket: &Path, line: &[u8]) -> Option<Value> {
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return Some(error(&Value::Null, -32700, "Parse error"));
    };
    if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
        return Some(error(&Value::Null, -32600, "Invalid request"));
    }
    // Notifications (including notifications/initialized) have no reply
    // and cannot initiate a test run.
    let id = request.get("id")?;
    if !id.is_string() && !id.is_i64() && !id.is_u64() {
        return Some(error(&Value::Null, -32600, "Invalid id"));
    }
    let params = &request["params"];
    let result = match request["method"].as_str()? {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| matches!(*v, "2024-11-05" | "2025-03-26" | "2025-06-18"))
                .unwrap_or("2025-11-25");
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "capos", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": [tool()]}),
        "tools/call" => {
            if params["name"] != "cargo_test" {
                return Some(error(id, -32602, "Unknown tool"));
            }
            let args = match params.get("arguments") {
                None => Arguments::default(),
                Some(value) if value.is_object() => {
                    let Ok(args) = Arguments::deserialize(value) else {
                        return Some(error(id, -32602, "Expected {args?: string[]}"));
                    };
                    args
                }
                _ => return Some(error(id, -32602, "Expected {args?: string[]}")),
            };
            let reply = run(socket, &args.args).unwrap_or_else(|err| Reply {
                output: format!("capOS test request failed: {err}"),
                error: true,
            });
            json!({"isError": reply.error, "content": [{"type": "text", "text": reply.output}]})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

pub(crate) fn serve(socket: &Path) -> Result<()> {
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input
            .by_ref()
            .take(STDIO_LIMIT)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let response = if !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
            error(&Value::Null, -32700, "Oversized or incomplete message")
        } else if let Some(response) = respond(socket, &line) {
            response
        } else {
            continue;
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;

    #[test]
    fn discovery_and_invalid_calls_never_contact_the_broker() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let call = |method: &str, params: Value| {
            let request = json!({"jsonrpc": "2.0", "id": "a", "method": method, "params": params});
            let response = respond(&socket, request.to_string().as_bytes()).unwrap();
            assert_eq!(response["id"], "a");
            response
        };
        let init = call("initialize", json!({"protocolVersion":"2025-06-18"}));
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(call("ping", json!({}))["result"], json!({}));
        let tools = call("tools/list", json!({}));
        assert_eq!(tools["result"]["tools"], json!([tool()]));
        for arguments in [json!([]), json!({"args": [false]}), json!({"cmd":"sh"})] {
            let reply = call(
                "tools/call",
                json!({"name":"cargo_test","arguments":arguments}),
            );
            assert_eq!(reply["error"]["code"], -32602);
        }
        let large = json!({"name":"cargo_test","arguments":{"args":["a".repeat(REQUEST_LIMIT)]}});
        assert_eq!(call("tools/call", large)["result"]["isError"], true);
        assert!(
            respond(
                &socket,
                br#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"cargo_test"}}"#
            )
            .is_none()
        );
        assert_eq!(respond(&socket, b"{").unwrap()["error"]["code"], -32700);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn tool_forwards_argv_and_reports_host_refusal() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let host = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            assert_eq!(line, "[\"--test\",\"local sockets\"]\n");
            writeln!(stream, r#"{{"output":"denied\nby user","error":true}}"#).unwrap();
        });
        let response = respond(&socket, br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"cargo_test","arguments":{"args":["--test","local sockets"]}}}"#).unwrap();
        assert_eq!(response["id"], 3);
        assert_eq!(response["result"]["content"][0]["text"], "denied\nby user");
        assert_eq!(response["result"]["isError"], true);
        host.join().unwrap();
    }
}
