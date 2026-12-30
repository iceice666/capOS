//! Stateless, streaming Responses requests. A prompt can contain any data
//! the client reads, including files and the output of local tools.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde_json::{Value, json};

use super::{Body, Destination, Error, HttpDestination, Outcome, Response, Scope};
use crate::handlers::credential::{Credential, Credentialed, Secret};

const ORIGIN: &str = "https://api.openai.com";
const RESPONSES: &str = "/v1/responses";
const CHATGPT_ORIGIN: &str = "https://chatgpt.com";
const CHATGPT_RESPONSES: &str = "/backend-api/codex/responses";
const MAX_REQUEST: u64 = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct CodexInference {
    endpoint: Endpoint,
    upstream: Upstream,
    remaining: Option<Arc<AtomicU32>>,
}

#[derive(Clone, Copy)]
enum Endpoint {
    Api,
    ChatGpt,
}

impl Endpoint {
    fn origin(self) -> &'static str {
        match self {
            Self::Api => ORIGIN,
            Self::ChatGpt => CHATGPT_ORIGIN,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::Api => RESPONSES,
            Self::ChatGpt => CHATGPT_RESPONSES,
        }
    }

    fn destination(self) -> Result<Arc<dyn Destination>, String> {
        let scope = Scope::new(&format!("{}{}", self.origin(), self.path()), &["POST"])?;
        Ok(Arc::new(HttpDestination::new(scope)))
    }
}

#[derive(Clone)]
enum Upstream {
    OpenAI(Arc<dyn Destination>),
    Check(Arc<AtomicBool>),
}

impl CodexInference {
    pub fn new(key: Secret) -> Result<Self, String> {
        let api = Endpoint::Api.destination()?;
        let destination = Credentialed::wrap(api, Credential::bearer(key)?)?;
        Ok(Self {
            endpoint: Endpoint::Api,
            upstream: Upstream::OpenAI(destination),
            remaining: None,
        })
    }

    /// Use the host's Codex login for one exact ChatGPT operation. Wrap both
    /// headers so the response guard checks for the account ID and the token.
    pub fn subscription(access_token: Secret, account_id: Secret) -> Result<Self, String> {
        Self::with_subscription(Endpoint::ChatGpt.destination()?, access_token, account_id)
    }

    fn with_subscription(
        api: Arc<dyn Destination>,
        access_token: Secret,
        account_id: Secret,
    ) -> Result<Self, String> {
        let api = Credentialed::wrap(api, Credential::bearer(access_token)?)?;
        let api = Credentialed::wrap(api, Credential::header("chatgpt-account-id", account_id)?)?;
        Ok(Self {
            endpoint: Endpoint::ChatGpt,
            upstream: Upstream::OpenAI(api),
            remaining: None,
        })
    }

    pub fn check() -> Self {
        Self {
            endpoint: Endpoint::Api,
            upstream: Upstream::Check(Arc::new(AtomicBool::new(false))),
            remaining: None,
        }
    }

    pub fn check_subscription() -> Self {
        Self {
            endpoint: Endpoint::ChatGpt,
            ..Self::check()
        }
    }

    pub fn base_url(&self) -> String {
        let path = self.endpoint.path().strip_suffix("/responses").unwrap();
        format!("{}{path}", self.endpoint.origin())
    }

    pub fn with_request_limit(mut self, limit: u32) -> Self {
        self.remaining = Some(Arc::new(AtomicU32::new(limit)));
        self
    }

    pub fn checked(&self) -> bool {
        matches!(&self.upstream, Upstream::Check(sent) if sent.load(Ordering::SeqCst))
    }
}

impl Destination for CodexInference {
    fn describe(&self) -> String {
        let mode = match (&self.upstream, self.endpoint) {
            (Upstream::Check(_), _) => "offline check",
            (Upstream::OpenAI(_), Endpoint::Api) => "host API key",
            (Upstream::OpenAI(_), Endpoint::ChatGpt) => "ChatGPT subscription",
        };
        format!(
            "Codex inference POST {}{} (exact, {mode})",
            self.endpoint.origin(),
            self.endpoint.path()
        )
    }

    fn origin(&self) -> String {
        self.endpoint.origin().into()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        if method == "POST" && path == self.endpoint.path() {
            Ok(())
        } else {
            Err(Error::Denied(format!(
                "only POST {} is permitted",
                self.endpoint.path()
            )))
        }
    }

    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>> {
        if matches!(methods, [method] if method == "POST") && path_prefix == self.endpoint.path() {
            Ok(Arc::new(self.clone()))
        } else {
            Err(Error::Denied(format!(
                "Codex grants only POST {}",
                self.endpoint.path()
            )))
        }
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body<'_>,
    ) -> Outcome<Response> {
        self.permits(method, path)?;
        if headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        {
            return Err(Error::Denied("Responses requires uncompressed JSON".into()));
        }
        let mut request = inference_body(body)?;
        // ChatGPT requires instructions even when Codex has none.
        if matches!(self.endpoint, Endpoint::ChatGpt) && request["instructions"].is_null() {
            request["instructions"] = Value::String(String::new());
        }
        // A retry can transmit the prompt again. Count dispatches across
        // all connections, including attempts that later fail upstream.
        if let Some(remaining) = &self.remaining {
            remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .map_err(|_| Error::Denied("inference request limit reached".into()))?;
        }
        match &self.upstream {
            Upstream::Check(sent) => {
                sent.store(true, Ordering::SeqCst);
                Ok(check_response())
            }
            Upstream::OpenAI(api) => {
                // Send exactly the inspected JSON, even with duplicate input
                // keys. Drop all CLI headers including identity and auth.
                let data = serde_json::to_vec(&request)
                    .map_err(|_| Error::Failed("cannot encode Responses request".into()))?;
                let mut headers = vec![
                    ("content-type".into(), "application/json".into()),
                    ("accept".into(), "text/event-stream".into()),
                ];
                if matches!(self.endpoint, Endpoint::ChatGpt) {
                    headers.push(("originator".into(), "codex_cli_rs".into()));
                }
                let mut response = api.request(method, path, &headers, Body::from_slice(&data))?;
                if matches!(self.endpoint, Endpoint::Api) {
                    return Ok(response);
                }
                if response.status == 401 {
                    let message = json!({"error":{"message":"ChatGPT login rejected or expired. Run codex login on the host and restart capOS."}});
                    return Ok(Response {
                        status: 401,
                        headers: vec![("content-type".into(), "application/json".into())],
                        body: Body::from_bytes(message.to_string().into_bytes()),
                    });
                }
                // The isolated client needs the event stream, not ChatGPT's
                // cookies, account metadata or routing state.
                response.headers.retain(|(name, _)| {
                    name.eq_ignore_ascii_case("content-type")
                        || name.eq_ignore_ascii_case("retry-after")
                });
                Ok(response)
            }
        }
    }
}

fn inference_body(body: Body<'_>) -> Outcome<Value> {
    let too_large = || Error::Denied("Responses request exceeds 32 MiB or is incomplete".into());
    if body.length().is_some_and(|n| n > MAX_REQUEST) {
        return Err(too_large());
    }
    let bytes = body.into_bytes(MAX_REQUEST).map_err(|_| too_large())?;
    let mut request: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Denied("Responses requires JSON".into()))?;
    let fields = request
        .as_object_mut()
        .ok_or_else(|| Error::Denied("Responses requires a JSON object".into()))?;
    for key in [
        "client_metadata",
        "prompt_cache_key",
        "metadata",
        "user",
        "safety_identifier",
    ] {
        fields.remove(key);
    }
    fields.insert("store".into(), Value::Bool(false));
    // In particular, never resolve a saved conversation, previous response
    // or hosted prompt using the host's authority.
    for (key, value) in fields {
        let allowed = match key.as_str() {
            "model"
            | "input"
            | "store"
            | "stream"
            | "instructions"
            | "reasoning"
            | "text"
            | "parallel_tool_calls"
            | "max_output_tokens"
            | "service_tier" => true,
            "tool_choice" => matches!(value.as_str(), Some("auto" | "none" | "required")),
            "tools" => local_tools(value),
            "include" => value
                .as_array()
                .is_some_and(|items| items.iter().all(|i| i == "reasoning.encrypted_content")),
            "stream_options" => value
                .as_object()
                .is_some_and(|options| options.keys().all(|key| key == "include_obfuscation")),
            _ => false,
        };
        if !allowed {
            return Err(Error::Denied(
                "unsupported Responses option or hosted tool".into(),
            ));
        }
    }
    let invalid =
        || Error::Denied("expected streaming Responses with a model and inline input".into());
    if request["stream"] != true || request["model"].as_str().is_none_or(str::is_empty) {
        return Err(invalid());
    }
    let input = request["input"]
        .as_array_mut()
        .filter(|items| !items.is_empty())
        .ok_or_else(invalid)?;
    for item in input {
        // Codex assigns local IDs even to new inline messages and tool
        // outputs. Keep call_id for matching tool results within this turn.
        item.as_object_mut().ok_or_else(invalid)?.remove("id");
        if !local_input(item) {
            return Err(invalid());
        }
    }
    Ok(request)
}

fn local_tools(tools: &Value) -> bool {
    tools
        .as_array()
        .is_some_and(|items| items.iter().all(local_tool))
}

fn local_tool(tool: &Value) -> bool {
    if tool["type"] == "tool_search" {
        return tool["execution"] == "client";
    }
    tool["name"].is_string()
        && match tool["type"].as_str() {
            Some("function" | "custom") => true,
            Some("namespace") => tool["tools"].as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    matches!(item["type"].as_str(), Some("function" | "custom"))
                        && item["name"].is_string()
                })
            }),
            _ => false,
        }
}

fn local_input(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("message") => item["role"].is_string() && inline_content(&item["content"]),
        Some("function_call" | "custom_tool_call") => {
            item["call_id"].is_string() && item["name"].is_string()
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            item["call_id"].is_string() && inline_content(&item["output"])
        }
        Some("tool_search_call") => item["execution"] == "client" && item["call_id"].is_string(),
        Some("tool_search_output") => {
            item["execution"] == "client"
                && item["call_id"].is_string()
                && local_tools(&item["tools"])
        }
        Some("additional_tools") => local_tools(&item["tools"]),
        Some("reasoning") => item["encrypted_content"].is_string(),
        _ => false,
    }
}

fn inline_content(value: &Value) -> bool {
    value.is_string()
        || value.as_array().is_some_and(|parts| {
            parts.iter().all(|part| match part["type"].as_str() {
                Some("input_text" | "output_text") => part["text"].is_string(),
                Some("input_image") => {
                    part.get("file_id").is_none()
                        && part["image_url"].as_str().is_some_and(|url| {
                            url.starts_with("data:image/") && url.contains(";base64,")
                        })
                }
                _ => false,
            })
        })
}

fn check_response() -> Response {
    let reply = "capos-inference-ok";
    let item = json!({
        "type":"message", "id":"msg_capos_check", "role":"assistant", "status":"completed",
        "content":[{"type":"output_text","text":reply,"annotations":[]}]
    });
    let events = [
        json!({"type":"response.created","response":{"id":"resp_capos_check","status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{
            "type":"message","id":item["id"],"role":"assistant","status":"in_progress","content":[]
        }}),
        json!({"type":"response.output_text.delta","item_id":item["id"],"output_index":0,"content_index":0,"delta":reply}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"resp_capos_check","status":"completed","output":[item]}}),
    ];
    let stream: String = events
        .into_iter()
        .enumerate()
        .map(|(index, mut event)| {
            event["sequence_number"] = json!(index);
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    Response {
        status: 200,
        headers: vec![("content-type".into(), "text/event-stream".into())],
        body: Body::from_bytes(stream.into_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;

    fn prompt() -> Value {
        json!({
            "model":"gpt-5", "stream":true, "store":false,
            "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}],
            "tools":[
                {"type":"namespace","name":"shell","tools":[{"type":"function","name":"exec","parameters":{}}]},
                {"type":"custom","name":"apply_patch"}
            ],
            "tool_choice":"auto", "include":["reasoning.encrypted_content"]
        })
    }

    fn post(route: &dyn Destination, request: &Value) -> Outcome<Response> {
        let data = serde_json::to_vec(request).unwrap();
        route.request("POST", RESPONSES, &[], Body::from_slice(&data))
    }

    #[test]
    fn subscription_check_has_an_exclusive_route_and_shared_budget() {
        let route = CodexInference::check_subscription().with_request_limit(1);
        assert_eq!(route.origin(), CHATGPT_ORIGIN);
        assert_eq!(route.base_url(), "https://chatgpt.com/backend-api/codex");
        assert_eq!(
            CodexInference::check().base_url(),
            "https://api.openai.com/v1"
        );
        assert!(
            CodexInference::check()
                .permits("POST", CHATGPT_RESPONSES)
                .is_err()
        );
        for path in [
            RESPONSES,
            "/backend-api/codex",
            "/backend-api/codex/responses?x=1",
            "/backend-api/codex/responses/compact",
            "/backend-api/codex/wham/usage",
            "/backend-api/codex/responses/../files",
        ] {
            assert!(route.permits("POST", path).is_err());
            assert!(route.restrict(&["POST".into()], path).is_err());
        }
        assert!(route.permits("GET", CHATGPT_RESPONSES).is_err());
        let narrowed = route.restrict(&["POST".into()], CHATGPT_RESPONSES).unwrap();
        let data = serde_json::to_vec(&prompt()).unwrap();
        let ask = |grant: &dyn Destination| {
            grant.request("POST", CHATGPT_RESPONSES, &[], Body::from_slice(&data))
        };
        assert!(
            narrowed
                .request("POST", CHATGPT_RESPONSES, &[], Body::from_slice(b"{}"))
                .is_err()
        );
        assert!(!route.checked());
        let response = ask(narrowed.as_ref()).unwrap();
        let stream = String::from_utf8(response.body.into_bytes(4096).unwrap()).unwrap();
        assert!(stream.contains("capos-inference-ok"));
        assert!(route.checked());
        assert!(matches!(ask(&route), Err(Error::Denied(_))));
    }

    #[test]
    fn offline_sse_and_narrower_routes_share_one_budget() {
        let route = CodexInference::check().with_request_limit(1);
        assert_eq!(route.origin(), ORIGIN);
        let narrowed = route.restrict(&["POST".into()], RESPONSES).unwrap();
        assert!(route.restrict(&["POST".into()], "/v1").is_err());
        assert!(
            route
                .restrict(&["POST".into(), "GET".into()], RESPONSES)
                .is_err()
        );
        for (method, path) in [
            ("GET", RESPONSES),
            ("POST", "/v1/responses/compact"),
            ("POST", "/v1/responses?foo=private"),
            ("POST", "/v1/%72esponses"),
            ("POST", "/v1/files"),
            ("POST", "/v1/responses/../files"),
        ] {
            assert!(narrowed.request(method, path, &[], Body::empty()).is_err());
        }
        assert!(post(&route, &json!({})).is_err());
        assert!(!route.checked());
        let mut request = prompt();
        request["input"].as_array_mut().unwrap().extend([
            json!({"type":"additional_tools","role":"developer","tools":[{"type":"tool_search","execution":"client"}]}),
            json!({"type":"tool_search_call","execution":"client","call_id":"lookup"}),
            json!({"type":"tool_search_output","execution":"client","call_id":"lookup","tools":[{"type":"function","name":"exec"}]}),
            json!({"type":"reasoning","encrypted_content":"opaque"}),
            json!({"type":"function_call","name":"exec","call_id":"cmd","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"cmd","output":"done"}),
        ]);
        let response = post(narrowed.as_ref(), &request).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.headers[0].1, "text/event-stream");
        let stream = String::from_utf8(response.body.into_bytes(4096).unwrap()).unwrap();
        assert!(stream.contains("capos-inference-ok"));
        assert!(stream.contains("event: response.completed\n"));
        assert!(route.checked());
        assert!(matches!(post(&route, &request), Err(Error::Denied(_))));
    }

    #[test]
    fn denies_hosted_tools_remote_media_and_saved_state() {
        let route = CodexInference::check();
        for (key, value) in [
            ("tools", json!([{"type":"web_search"}])),
            ("tools", json!([{"type":"tool_search"}])),
            (
                "tools",
                json!([{"type":"tool_search","execution":"server"}]),
            ),
            (
                "input",
                json!([{"type":"additional_tools","tools":[{"type":"web_search"}]}]),
            ),
            (
                "input",
                json!([{"type":"tool_search_output","execution":"client","call_id":"lookup","tools":[{"type":"mcp"}]}]),
            ),
            (
                "tools",
                json!([{"type":"mcp","server_url":"https://example.invalid"}]),
            ),
            (
                "tools",
                json!([{"type":"namespace","name":"nested","tools":[{"type":"file_search","name":"remote"}]}]),
            ),
            ("tool_choice", json!({"type":"code_interpreter"})),
            ("previous_response_id", json!("resp_external")),
            ("prompt", json!({"id":"pmpt_external"})),
            ("conversation", json!("conv_external")),
            ("background", json!(true)),
            ("stream", json!(false)),
            ("unknown", json!(null)),
            (
                "input",
                json!([{"type":"item_reference","id":"item_external"}]),
            ),
            (
                "input",
                json!([{"type":"message","role":"user","content":[{"type":"input_file","file_id":"file_external"}]}]),
            ),
            (
                "input",
                json!([{"type":"function_call_output","call_id":"call","output":[{"type":"input_image","image_url":"https://example.invalid"}]}]),
            ),
        ] {
            let mut request = prompt();
            request[key] = value;
            assert!(post(&route, &request).is_err(), "{key}");
        }
        assert!(!route.checked());
    }

    #[test]
    fn refuses_uninspectable_json() {
        let route = CodexInference::check();
        for body in [
            Body::from_slice(b"{"),
            Body::from_reader(std::io::empty(), Some(MAX_REQUEST + 1)),
        ] {
            assert!(route.request("POST", RESPONSES, &[], body).is_err());
        }
        let headers = [("Content-Encoding".into(), "gzip".into())];
        let data = serde_json::to_vec(&prompt()).unwrap();
        assert!(
            route
                .request("POST", RESPONSES, &headers, Body::from_slice(&data))
                .is_err()
        );
        assert!(!route.checked());
    }

    fn local_api(
        path: &str,
        reply: &'static [u8],
    ) -> (
        Arc<HttpDestination>,
        std::thread::JoinHandle<(String, Value)>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}{path}", listener.local_addr().unwrap());
        let api = Arc::new(HttpDestination::new(
            Scope::new(&address, &["POST"]).unwrap(),
        ));
        let server = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            drop(listener);
            let mut reader = BufReader::new(socket);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0);
            }
            let head = head.to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            reader.get_mut().write_all(reply).unwrap();
            (head, serde_json::from_slice::<Value>(&bytes).unwrap())
        });
        (api, server)
    }

    #[test]
    fn subscription_uses_only_host_identity_and_reports_rejected_login() {
        let (api, server) = local_api(CHATGPT_RESPONSES, b"HTTP/1.1 401 Unauthorized\r\nSet-Cookie: upstream-cookie\r\nContent-Length: 0\r\n\r\n");
        let route = CodexInference::with_subscription(
            api,
            Secret::new("dummy-host-token").unwrap(),
            Secret::new("dummy-host-account").unwrap(),
        )
        .unwrap();
        let headers = [
            ("Authorization".into(), "Bearer guest-secret".into()),
            ("ChatGPT-Account-Id".into(), "guest-secret".into()),
            ("Originator".into(), "guest-secret".into()),
            ("Cookie".into(), "guest-secret".into()),
            ("session_id".into(), "guest-secret".into()),
        ];
        let data = serde_json::to_vec(&prompt()).unwrap();
        let response = route
            .request("POST", CHATGPT_RESPONSES, &headers, Body::from_slice(&data))
            .unwrap();
        assert_eq!(response.status, 401);
        assert_eq!(response.headers.len(), 1);
        let body = String::from_utf8(response.body.into_bytes(4096).unwrap()).unwrap();
        assert!(body.contains("codex login"));
        let (head, sent) = server.join().unwrap();
        assert!(head.starts_with("post /backend-api/codex/responses http/1.1\r\n"));
        assert!(head.contains("authorization: bearer dummy-host-token\r\n"));
        assert!(head.contains("chatgpt-account-id: dummy-host-account\r\n"));
        assert!(head.contains("originator: codex_cli_rs\r\n"));
        assert!(!head.contains("guest-secret"));
        assert_eq!(sent["instructions"], "");
        assert_eq!(sent["store"], false);
        assert!(!route.describe().contains("dummy-host-"));
    }

    #[test]
    fn subscription_delivers_the_stream_without_session_headers() {
        let (api, server) = local_api(
            CHATGPT_RESPONSES,
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nSet-Cookie: session=private\r\nX-Codex-Turn-State: private\r\nContent-Length: 10\r\n\r\ndata: ok\n\n",
        );
        let route = CodexInference::with_subscription(
            api,
            Secret::new("dummy-host-token").unwrap(),
            Secret::new("dummy-host-account").unwrap(),
        )
        .unwrap();
        let data = serde_json::to_vec(&prompt()).unwrap();
        let response = route
            .request("POST", CHATGPT_RESPONSES, &[], Body::from_slice(&data))
            .unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(
            response.headers,
            [("content-type".into(), "text/event-stream".into())]
        );
        assert_eq!(response.body.into_bytes(4096).unwrap(), b"data: ok\n\n");
        server.join().unwrap();
    }

    #[test]
    fn subscription_withholds_reflected_token_and_account_id() {
        for reply in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\n\r\ndummy-host-token".as_slice(),
            b"HTTP/1.1 200 OK\r\nX-Account: dummy-host-account\r\nContent-Length: 0\r\n\r\n",
        ] {
            let (api, server) = local_api(CHATGPT_RESPONSES, reply);
            let route = CodexInference::with_subscription(
                api,
                Secret::new("dummy-host-token").unwrap(),
                Secret::new("dummy-host-account").unwrap(),
            )
            .unwrap();
            let data = serde_json::to_vec(&prompt()).unwrap();
            let Err(error) = route.request("POST", CHATGPT_RESPONSES, &[], Body::from_slice(&data))
            else {
                panic!("reflected login reached client")
            };
            assert!(!error.to_string().contains("dummy-host-"));
            server.join().unwrap();
        }
    }

    #[test]
    fn upstream_gets_only_host_auth_and_stateless_prompt() {
        let (api, server) = local_api(
            RESPONSES,
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /v1/files\r\nContent-Length: 0\r\n\r\n",
        );
        let auth = Credential::bearer(Secret::new("dummy-host-key").unwrap()).unwrap();
        let route = CodexInference {
            endpoint: Endpoint::Api,
            upstream: Upstream::OpenAI(Credentialed::wrap(api, auth).unwrap()),
            remaining: None,
        };
        let headers = [
            ("Authorization".into(), "Bearer guest-secret".into()),
            ("Cookie".into(), "guest-secret".into()),
            ("X-Client-Request-Id".into(), "guest-secret".into()),
            ("Host".into(), "elsewhere.invalid".into()),
        ];
        let mut value = prompt();
        value["input"][0]["id"] = json!("msg_local-id");
        value["store"] = json!(true);
        value["prompt_cache_key"] = json!("guest-secret");
        value["client_metadata"] = json!({"thread_id":"guest-secret"});
        let data = serde_json::to_vec(&value).unwrap();
        let response = route
            .request("POST", RESPONSES, &headers, Body::from_slice(&data))
            .unwrap();
        assert_eq!(response.status, 307);
        let (head, sent) = server.join().unwrap();
        assert!(head.starts_with("post /v1/responses http/1.1\r\n"));
        assert!(head.contains("authorization: bearer dummy-host-key\r\n"));
        assert!(!head.contains("guest-secret") && !head.contains("elsewhere.invalid"));
        assert_eq!(sent, prompt());
        assert!(!route.describe().contains("dummy-host-key"));
    }
}
