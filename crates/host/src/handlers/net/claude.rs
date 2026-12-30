//! A single Messages API operation for Claude Code. Guest input controls the
//! prompt, including tool results, so anything readable by the client can
//! still be sent as part of inference.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde_json::{Value, json};

use super::{Body, Destination, Error, HttpDestination, Outcome, Response, Scope};
use crate::handlers::Headers;
use crate::handlers::credential::{Credential, Credentialed, Secret};

const ORIGIN: &str = "https://api.anthropic.com";
const MESSAGES: &str = "/v1/messages";
const MAX_REQUEST: u64 = 32 * 1024 * 1024;

/// The origin and operation are fixed for both host keys and Claude Code's
/// own sign-in. A guest bearer grant lasts for a single Messages exchange.
#[derive(Clone)]
pub struct ClaudeInference {
    upstream: Upstream,
    subscription: bool,
    native_tui: bool,
    remaining: Option<Arc<AtomicU32>>,
}

#[derive(Clone)]
enum Upstream {
    Anthropic(Arc<dyn Destination>),
    Check(Arc<AtomicBool>),
}

impl ClaudeInference {
    fn messages_api() -> Result<Arc<dyn Destination>, String> {
        let scope = Scope::new(&format!("{ORIGIN}{MESSAGES}"), &["POST"])?;
        Ok(Arc::new(HttpDestination::new(scope)))
    }

    pub fn new(api_key: Secret) -> Result<Self, String> {
        let credential = Credential::header("x-api-key", api_key)?;
        let destination = Credentialed::wrap(Self::messages_api()?, credential)?;
        Ok(Self {
            subscription: false,
            native_tui: false,
            remaining: None,
            upstream: Upstream::Anthropic(destination),
        })
    }

    /// Forward only Claude Code's own login for the current request. There
    /// is no host credential source, refresh operation or API key fallback.
    pub fn subscription() -> Result<Self, String> {
        Ok(Self {
            subscription: true,
            native_tui: false,
            remaining: None,
            upstream: Upstream::Anthropic(Self::messages_api()?),
        })
    }

    /// Exercise the same guest-facing protocol with a local, fixed answer.
    pub fn check() -> Self {
        Self {
            subscription: false,
            native_tui: false,
            remaining: None,
            upstream: Upstream::Check(Arc::new(AtomicBool::new(false))),
        }
    }

    /// Validate a synthetic guest sign-in without an upstream connection.
    pub fn check_subscription() -> Self {
        Self {
            subscription: true,
            ..Self::check()
        }
    }

    /// Accept the interactive subscription client's tool safety context
    /// only after checking its format and redacting local account details.
    pub fn with_native_tui(mut self) -> Self {
        self.native_tui = self.subscription;
        self
    }

    /// All connections and narrower grants share this run's budget.
    pub fn with_request_limit(mut self, limit: u32) -> Self {
        self.remaining = Some(Arc::new(AtomicU32::new(limit)));
        self
    }

    pub fn checked(&self) -> bool {
        matches!(&self.upstream, Upstream::Check(sent) if sent.load(Ordering::SeqCst))
    }
}

impl Destination for ClaudeInference {
    fn describe(&self) -> String {
        let endpoint = match (&self.upstream, self.subscription) {
            (Upstream::Anthropic(_), false) => "host API key",
            (Upstream::Anthropic(_), true) => "Claude Code sign-in",
            (Upstream::Check(_), false) => "offline check",
            (Upstream::Check(_), true) => "offline sign-in check",
        };
        format!("Claude inference POST {ORIGIN}{MESSAGES} (exact, optional ?beta=true, {endpoint})")
    }

    fn origin(&self) -> String {
        ORIGIN.into()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        // Use fixed text for audit records. Other targets can contain guest
        // secrets or identifiers in either the path or the query string.
        let why = match (method, path) {
            ("POST", MESSAGES | "/v1/messages?beta=true") => return Ok(()),
            ("GET", "/api/claude_code/settings") => "Claude Code settings lookup is blocked",
            ("GET", "/api/claude_code/policy_limits") => {
                "Claude Code policy limits lookup is blocked"
            }
            _ => "only the Claude Messages POST is permitted",
        };
        Err(Error::Denied(why.into()))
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
            return Err(Error::Denied("Messages requires uncompressed JSON".into()));
        }
        let (headers, bearer) = if self.subscription {
            let (headers, bearer) = subscription_headers(headers)?;
            (headers, Some(bearer))
        } else {
            (inference_headers(headers), None)
        };
        let request = inference_body(body, self.native_tui)?;
        // Charge before dispatch. Even a failed upstream operation may
        // already have transmitted the prompt. Never refund a retry.
        if let Some(remaining) = &self.remaining {
            remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .map_err(|_| Error::Denied("inference request limit reached".into()))?;
        }
        match &self.upstream {
            Upstream::Check(sent) => {
                sent.store(true, Ordering::SeqCst);
                Ok(check_response(request["stream"] == true))
            }
            Upstream::Anthropic(destination) => {
                // Re-encode the inspected value so duplicate JSON fields
                // cannot produce a different request at the upstream parser.
                let data = serde_json::to_vec(&request)
                    .map_err(|_| Error::Failed("cannot encode Messages request".into()))?;
                // Keep the same reflected-secret protection for a guest
                // bearer as for a host key, without caching it for retries.
                let guarded;
                let target = if let Some(credential) = bearer {
                    guarded = Credentialed::wrap(destination.clone(), credential)
                        .map_err(|_| Error::Denied("Claude Code sign-in requires TLS".into()))?;
                    &guarded
                } else {
                    destination
                };
                target.request(method, path, &headers, Body::from_slice(&data))
            }
        }
    }

    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>> {
        if matches!(methods, [method] if method == "POST") && path_prefix == MESSAGES {
            Ok(Arc::new(self.clone()))
        } else {
            Err(Error::Denied(
                "Claude inference grants only POST /v1/messages".into(),
            ))
        }
    }
}

// Host key mode rebuilds the header set. Session identifiers, cookies,
// authorization, method overrides and forwarding headers stay in the VM.
fn inference_headers(headers: &[(String, String)]) -> Headers {
    let mut sent = vec![
        ("content-type".into(), "application/json".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
    ];
    let mut beta = Vec::new();
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("anthropic-beta") {
            for feature in value.split(',').map(str::trim) {
                if matches!(
                    feature,
                    "claude-code-20250219"
                        | "interleaved-thinking-2025-05-14"
                        | "fine-grained-tool-streaming-2025-05-14"
                        | "context-1m-2025-08-07"
                        | "context-management-2025-06-27"
                        | "extended-cache-ttl-2025-04-11"
                        | "structured-outputs-2025-11-13"
                        | "effort-2025-11-24"
                        | "advanced-tool-use-2025-11-20"
                        | "fast-mode-2026-02-01"
                        | "redact-thinking-2026-02-12"
                ) && !beta.contains(&feature)
                {
                    beta.push(feature);
                }
            }
        }
    }
    if !beta.is_empty() {
        sent.push(("anthropic-beta".into(), beta.join(",")));
    }
    sent
}

/// A native sign-in needs the version and capability list in full, including
/// the CLI's OAuth capability. No identity or tracing headers are required.
/// https://code.claude.com/docs/en/llm-gateway-protocol#request-headers
fn subscription_headers(headers: &[(String, String)]) -> Outcome<(Headers, Credential)> {
    let denied = || Error::Denied("expected a single Claude Code subscription login".into());
    let single = |name: &str| {
        let mut values = headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str());
        let first = values.next();
        if values.next().is_some() {
            Err(denied())
        } else {
            Ok(first)
        }
    };
    // This optional classifier is a hint from the client. Even if it is
    // absent or inaccurate, route and body restrictions still apply.
    match single("x-claude-code-request-class")? {
        None | Some("main" | "subagent" | "workflow" | "compaction") => {}
        _ => {
            return Err(Error::Denied(
                "Claude Code auxiliary or unknown request class".into(),
            ));
        }
    }
    if single("x-api-key")?.is_some() {
        return Err(denied());
    }
    let authorization = single("authorization")?.ok_or_else(denied)?;
    let token = authorization.strip_prefix("Bearer ").ok_or_else(denied)?;
    // RFC 6750 section 2.1. Keep credential parse failures free of input.
    let unpadded = token.trim_end_matches('=');
    if unpadded.is_empty()
        || !unpadded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
    {
        return Err(denied());
    }
    let version = single("anthropic-version")?.ok_or_else(denied)?;
    let beta = single("anthropic-beta")?.ok_or_else(denied)?;
    let mut features = beta.split(',').map(str::trim);
    if version.len() != 10
        || !version.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 4 | 7) {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
        || !features.clone().all(|feature| {
            !feature.is_empty()
                && feature
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || !features.any(|feature| feature.starts_with("oauth-"))
    {
        return Err(denied());
    }
    let credential = Secret::new(token)
        .and_then(Credential::bearer)
        .map_err(|_| denied())?;
    Ok((
        vec![
            ("content-type".into(), "application/json".into()),
            ("anthropic-version".into(), version.into()),
            ("anthropic-beta".into(), beta.into()),
        ],
        credential,
    ))
}

// The interactive client sends tool-safety information inline. Preserve
// classifier decisions, rules and provenance. Never forward the OS account,
// home directory or a populated Git inventory through this field.
fn redact_tool_context(safeguards: &mut Value) -> Outcome<()> {
    let denied = || Error::Denied("unsupported Messages safeguards".into());
    let [guard] = safeguards.as_array_mut().ok_or_else(denied)?.as_mut_slice() else {
        return Err(denied());
    };
    if guard["type"] != "dangerous_tool_use" || guard.as_object().is_none_or(|g| g.len() != 2) {
        return Err(denied());
    }
    let ctx = guard
        .get_mut("classifier_context")
        .and_then(Value::as_object_mut)
        .ok_or_else(denied)?;
    if !ctx.get("v").is_some_and(Value::is_u64) {
        return Err(denied());
    }
    for (name, value) in ctx.iter_mut() {
        let valid = match name.as_str() {
            "user_identity" | "home_dir" if value.is_string() => {
                *value = json!(if name == "home_dir" {
                    "/home/redacted"
                } else {
                    "redacted"
                });
                true
            }
            "git_state" if value.is_object() => {
                // The native sandbox has no Git grant. Reject any actual
                // repository data and replace free-form error diagnostics.
                let visibility =
                    json!({"origin":null,"push_remote":null,"remotes":[],"visibility_cache":[]});
                if !value["error"].is_string()
                    || !value["cwd"].is_string()
                    || value["visibility"] != visibility
                    || !["branch", "default_branch", "root", "status"]
                        .iter()
                        .all(|k| value[*k].is_null())
                {
                    return Err(denied());
                }
                *value = json!({"branch":null,"default_branch":null,"root":null,"status":null,
                    "cwd":value["cwd"],"visibility":visibility,"error":"Git unavailable"});
                true
            }
            "artifact_consent_holdback"
            | "case_insensitive_paths"
            | "classify_all_shell"
            | "is_remote_mode"
            | "restricted" => value.is_boolean(),
            "auto_mode"
            | "classifier_facts"
            | "rule_roots"
            | "rules"
            | "text_provenance"
            | "trusted_directories" => value.is_object(),
            "permission_mode" | "platform" | "live_cwd" => value.is_string(),
            "system_reminders" => value.as_array().is_some_and(|items| {
                items.iter().all(|item| {
                    item.as_object().is_some_and(|o| o.len() == 2)
                        && item["id"].is_string()
                        && item["provenance"].is_string()
                })
            }),
            "refused_calls" => value.is_array(),
            "v" => true,
            _ => false,
        };
        if !valid {
            return Err(denied());
        }
    }
    Ok(())
}

fn inference_body(body: Body<'_>, native_tui: bool) -> Outcome<Value> {
    let too_large = || Error::Denied("Messages request exceeds 32 MiB or is incomplete".into());
    if body.length().is_some_and(|n| n > MAX_REQUEST) {
        return Err(too_large());
    }
    let bytes = body.into_bytes(MAX_REQUEST).map_err(|_| too_large())?;
    let mut request: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Denied("Messages requires a JSON object".into()))?;
    let fields = request
        .as_object_mut()
        .ok_or_else(|| Error::Denied("Messages requires a JSON object".into()))?;
    // These fields include user identifiers and cache diagnostics.
    fields.remove("metadata");
    fields.remove("diagnostics");
    // New server features require an explicit decision. For example, an MCP
    // server or a container could send data elsewhere on the caller's behalf.
    for (field, value) in fields.iter_mut() {
        if native_tui && field == "safeguards" {
            redact_tool_context(value)?;
            continue;
        }
        if !matches!(
            field.as_str(),
            "model"
                | "messages"
                | "max_tokens"
                | "system"
                | "stream"
                | "tools"
                | "tool_choice"
                | "thinking"
                | "output_config"
                | "output_format"
                | "cache_control"
                | "context_management"
                | "temperature"
                | "top_k"
                | "top_p"
                | "stop_sequences"
                | "service_tier"
                | "speed"
                | "inference_geo"
        ) {
            return Err(Error::Denied("unsupported Messages field".into()));
        }
    }
    if !request["model"].as_str().is_some_and(|s| !s.is_empty())
        || !request["messages"].as_array().is_some_and(|messages| {
            !messages.is_empty() && messages.iter().all(|m| local_content(&m["content"]))
        })
        || (request.get("system").is_some() && !local_content(&request["system"]))
    {
        return Err(Error::Denied(
            "expected a model and inline Messages content".into(),
        ));
    }
    if let Some(tools) = request.get("tools")
        && !tools
            .as_array()
            .is_some_and(|tools| tools.iter().all(local_tool))
    {
        return Err(Error::Denied(
            "only client-defined tools are permitted".into(),
        ));
    }
    Ok(request)
}

fn local_tool(tool: &Value) -> bool {
    tool.get("type").is_none_or(|kind| kind == "custom")
        && tool["name"].is_string()
        && tool["input_schema"].is_object()
        && tool.get("allowed_callers").is_none()
}

fn local_content(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().all(|block| match block["type"].as_str() {
                Some("text" | "thinking" | "redacted_thinking" | "tool_use" | "tool_reference") => {
                    true
                }
                Some("tool_result") => block.get("content").is_none_or(local_content),
                Some("image" | "document") => {
                    let source = &block["source"];
                    matches!(source["type"].as_str(), Some("base64" | "text"))
                        && source["data"].is_string()
                        && source.get("url").is_none()
                }
                _ => false,
            })
        })
}

fn check_response(stream: bool) -> Response {
    let mut message = json!({
        "type": "message", "id": "msg_capos_check", "role": "assistant",
        "model": "claude-sonnet-4-6", "content": [],
        "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 1, "output_tokens": 0}
    });
    let reply = "capos-inference-ok";
    let (content_type, body) = if stream {
        let events = [
            json!({"type":"message_start","message":message}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":reply}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ];
        let sse: String = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        ("text/event-stream", sse)
    } else {
        message["content"] = json!([{"type":"text","text":reply}]);
        message["stop_reason"] = json!("end_turn");
        message["usage"]["output_tokens"] = json!(1);
        ("application/json", message.to_string())
    };
    Response {
        status: 200,
        headers: vec![("content-type".into(), content_type.into())],
        body: Body::from_bytes(body.into_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use super::*;

    const KEY: &str = "fake-host-key-12345";
    const SIGN_IN: &str = "dummy-guest-token-12345";

    fn signed_in() -> Headers {
        vec![
            ("Authorization".into(), format!("Bearer {SIGN_IN}")),
            ("Anthropic-Version".into(), "2023-06-01".into()),
            (
                "Anthropic-Beta".into(),
                "oauth-2025-04-20, future-feature-2027-01-01".into(),
            ),
        ]
    }

    fn prompt() -> Value {
        json!({
            "model":"claude-sonnet-4-6", "max_tokens":16,
            "messages":[{"role":"user","content":"hello"}],
        })
    }

    fn post(route: &ClaudeInference, value: &Value) -> Outcome<Response> {
        let bytes = serde_json::to_vec(value).unwrap();
        route.request("POST", MESSAGES, &[], Body::from_slice(&bytes))
    }

    #[test]
    fn route_and_restricted_grant_accept_exactly_one_operation() {
        let route = ClaudeInference::check();
        let narrowed = route.restrict(&["POST".into()], MESSAGES).unwrap();
        assert_eq!(narrowed.origin(), ORIGIN);
        assert!(route.restrict(&["GET".into()], MESSAGES).is_err());
        assert!(route.restrict(&["POST".into()], "/v1").is_err());
        for path in [MESSAGES, "/v1/messages?beta=true"] {
            assert!(narrowed.permits("POST", path).is_ok());
        }
        for (method, path) in [
            ("POST", "/api/event_logging/batch"),
            ("POST", "/v1/messages/count_tokens"),
            ("POST", "/v1/messages/batches"),
            ("POST", "/v1/messages/"),
            ("POST", "/v1/messages?beta=true&data=id"),
            ("POST", "/v1/messages?beta=true#other"),
            ("POST", "/v1/%6dessages"),
            ("POST", "/v1/messages/../files"),
            ("POST", "https://api.anthropic.com/v1/messages"),
            ("POST", "//elsewhere/v1/messages"),
            ("GET", MESSAGES),
            ("TRACE", MESSAGES),
            ("CONNECT", MESSAGES),
            ("post", MESSAGES),
        ] {
            assert!(narrowed.permits(method, path).is_err());
            assert!(narrowed.request(method, path, &[], Body::empty()).is_err());
        }
        assert!(!route.checked());
    }

    #[test]
    fn offline_check_requires_a_permitted_request_and_supports_sse() {
        let route = ClaudeInference::check();
        assert!(route.request("POST", MESSAGES, &[], Body::empty()).is_err());
        assert!(!route.checked());
        let mut request = prompt();
        request["stream"] = json!(true);
        let response = post(&route, &request).unwrap();
        assert!(route.checked());
        assert_eq!(response.headers[0].1, "text/event-stream");
        let bytes = response.body.into_bytes(4096).unwrap();
        let sse = String::from_utf8(bytes).unwrap();
        assert!(sse.starts_with("event: message_start\n"));
        assert!(sse.contains("capos-inference-ok"));
        assert!(sse.contains("event: message_stop\n"));
        let response = post(&route, &prompt()).unwrap();
        let parsed: Value =
            serde_json::from_slice(&response.body.into_bytes(4096).unwrap()).unwrap();
        assert_eq!(parsed["content"][0]["text"], "capos-inference-ok");
    }

    #[test]
    fn only_valid_requests_consume_the_shared_budget() {
        let route = ClaudeInference::check().with_request_limit(1);
        let restricted = route.restrict(&["POST".into()], MESSAGES).unwrap();
        assert!(post(&route, &json!({})).is_err());
        let data = serde_json::to_vec(&prompt()).unwrap();
        restricted
            .request("POST", MESSAGES, &[], Body::from_slice(&data))
            .unwrap();
        assert!(matches!(post(&route, &prompt()), Err(Error::Denied(reason))
            if reason == "inference request limit reached"));
    }

    #[test]
    fn subscription_refuses_mixed_or_missing_auth_without_spending_a_request() {
        let route = ClaudeInference::check_subscription().with_request_limit(1);
        let bytes = serde_json::to_vec(&prompt()).unwrap();
        let send =
            |headers: &Headers| route.request("POST", MESSAGES, headers, Body::from_slice(&bytes));
        for index in 0..3 {
            let mut missing = signed_in();
            missing.remove(index);
            assert!(send(&missing).is_err());
            let mut duplicate = signed_in();
            duplicate.push((
                duplicate[index].0.to_ascii_uppercase(),
                "guest-secret".into(),
            ));
            assert!(send(&duplicate).is_err());
        }
        for value in [
            "Basic guest-secret",
            "Bearer ",
            "Bearer a=b",
            "Bearer guest-secret,other",
            "Bearer guest-secret\r\nX-Other: test",
            "Bearer guest-secret second",
        ] {
            let mut headers = signed_in();
            headers[0].1 = value.into();
            assert!(
                !send(&headers)
                    .unwrap_err()
                    .to_string()
                    .contains("guest-secret")
            );
        }
        let mut api_key = signed_in();
        api_key.push(("X-API-Key".into(), "guest-secret".into()));
        assert!(send(&api_key).is_err());
        let mut no_oauth = signed_in();
        no_oauth[2].1 = "claude-code-20250219".into();
        assert!(send(&no_oauth).is_err());
        assert!(!route.checked());
        assert_eq!(send(&signed_in()).unwrap().status, 200);
        assert!(route.checked());
        assert!(send(&signed_in()).is_err());
    }

    #[test]
    fn subscription_filters_background_hints_before_charging_a_shared_grant() {
        let route = ClaudeInference::check_subscription().with_request_limit(1);
        let data = serde_json::to_vec(&prompt()).unwrap();
        let grant = route.restrict(&["POST".into()], MESSAGES).unwrap();
        let send = |classes: &[&str]| {
            let mut headers = signed_in();
            for class in classes {
                headers.push(("X-Claude-Code-Request-Class".into(), (*class).into()));
            }
            grant.request("POST", MESSAGES, &headers, Body::from_slice(&data))
        };
        for classes in [
            &["auxiliary"][..],
            &["main, auxiliary"],
            &[""],
            &["guest-secret"],
            &["main", "main"],
            &["main", "auxiliary"],
        ] {
            let refusal = send(classes).unwrap_err().to_string();
            assert!(!refusal.contains("guest-secret"));
        }
        assert!(!route.checked());
        assert_eq!(send(&["main"]).unwrap().status, 200);
        assert!(route.checked());
        assert!(send(&["subagent"]).is_err());
    }

    #[test]
    fn background_denials_never_echo_untrusted_targets() {
        let route = ClaudeInference::check();
        for (path, reason) in [
            ("/api/claude_code/settings", "settings lookup"),
            ("/api/claude_code/policy_limits", "policy limits lookup"),
            (
                "/api/claude_code/settings?guest-secret",
                "only the Claude Messages POST",
            ),
        ] {
            let refusal = route.permits("GET", path).unwrap_err().to_string();
            assert!(refusal.contains(reason));
            assert!(!refusal.contains("guest-secret"));
        }
    }

    #[test]
    fn server_features_and_nested_url_sources_never_reach_inference() {
        let route = ClaudeInference::check();
        for (name, value) in [
            ("mcp_servers", json!([{"url":"https://example.invalid"}])),
            ("container", json!({"skills":[]})),
            ("future_field", json!(true)),
            ("model", json!("")),
            ("messages", json!([])),
            ("tools", json!({"type":"web_search"})),
        ] {
            let mut request = prompt();
            request[name] = value;
            assert!(post(&route, &request).is_err(), "{name}");
        }
        for kind in [
            "web_search_20250305",
            "web_fetch_20250910",
            "code_execution_20250825",
            "mcp_toolset",
            "future_tool",
        ] {
            let mut request = prompt();
            request["tools"] = json!([{"type":kind,"name":"custom","input_schema":{}}]);
            assert!(post(&route, &request).is_err(), "{kind}");
        }
        for block in [
            json!({"type":"server_tool_use","name":"web_fetch"}),
            json!({"type":"document","source":{"type":"url","url":"https://example.invalid"}}),
            json!({"type":"tool_result","content":[{"type":"image","source":{"type":"url","url":"https://example.invalid"}}]}),
        ] {
            let mut request = prompt();
            request["messages"][0]["content"] = json!([block]);
            assert!(post(&route, &request).is_err());
        }
        assert!(!route.checked());
    }

    #[test]
    fn malformed_or_oversized_input_is_refused_without_contacting_upstream() {
        let route = ClaudeInference::check();
        for body in [
            Body::from_slice(b"{"),
            Body::from_reader(std::io::empty(), Some(MAX_REQUEST + 1)),
            Body::from_reader(std::io::repeat(b' '), None),
        ] {
            assert!(matches!(
                route.request("POST", MESSAGES, &[], body),
                Err(Error::Denied(_))
            ));
        }
        let encoding = [("Content-Encoding".into(), "gzip".into())];
        let data = serde_json::to_vec(&prompt()).unwrap();
        assert!(
            route
                .request("POST", MESSAGES, &encoding, Body::from_slice(&data))
                .is_err()
        );
        assert!(!route.checked());
    }

    /// A private loopback fixture exercises the same HTTP client and host
    /// credential guard as production. Its address is set only in unit tests.
    fn local_api(
        reply: &'static str,
    ) -> (ClaudeInference, std::thread::JoinHandle<(String, Value)>) {
        local_endpoint(reply, false)
    }

    fn local_endpoint(
        reply: &'static str,
        subscription: bool,
    ) -> (ClaudeInference, std::thread::JoinHandle<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}{MESSAGES}", listener.local_addr().unwrap());
        let scope = Scope::new(&url, &["POST"]).unwrap();
        let mut destination: Arc<dyn Destination> = Arc::new(HttpDestination::new(scope));
        if !subscription {
            let credential = Credential::header("x-api-key", Secret::new(KEY).unwrap()).unwrap();
            destination = Credentialed::wrap(destination, credential).unwrap();
        }
        let worker = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            drop(listener);
            let mut reader = BufReader::new(socket);
            let mut head = String::new();
            while !head.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut head).unwrap() > 0);
            }
            let head = head.to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            reader.get_mut().write_all(reply.as_bytes()).unwrap();
            (head, serde_json::from_slice(&bytes).unwrap())
        });
        (
            ClaudeInference {
                native_tui: false,
                remaining: None,
                subscription,
                upstream: Upstream::Anthropic(destination),
            },
            worker,
        )
    }

    #[test]
    fn native_tui_keeps_tool_safety_rules_without_sending_account_or_git_details() {
        let (route, worker) =
            local_endpoint("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", true);
        let mut request = prompt();
        request["safeguards"] = json!([{
            "type":"dangerous_tool_use",
            "classifier_context":{
                "v":1, "user_identity":"private-login", "home_dir":"/Users/private-login",
                "system_reminders":[{"id":"message","provenance":"local"}],
                "restricted":true, "rules":{"deny":[{"rule":"WebFetch","source":"cli"}]},
                "git_state":{"cwd":"/tmp/work","error":"private-diagnostics",
                    "visibility":{"origin":null,"push_remote":null,"remotes":[],"visibility_cache":[]}}
            }
        }]);
        let send = |route: &ClaudeInference, body: &Value| {
            let data = serde_json::to_vec(body).unwrap();
            route.request("POST", MESSAGES, &signed_in(), Body::from_slice(&data))
        };
        assert!(send(&ClaudeInference::check_subscription(), &request).is_err());
        let route = route.with_native_tui().with_request_limit(1);
        for (pointer, bad) in [
            ("/type", json!("unknown")),
            ("/classifier_context/user_identity", json!({})),
            (
                "/classifier_context/system_reminders",
                json!([{"text":"private"}]),
            ),
            ("/classifier_context/git_state", json!({"branch":"private"})),
            (
                "/classifier_context/git_state/visibility/origin",
                json!("private"),
            ),
        ] {
            let mut changed = request.clone();
            *changed["safeguards"][0].pointer_mut(pointer).unwrap() = bad;
            assert!(send(&route, &changed).is_err());
        }
        let mut changed = request.clone();
        changed["safeguards"][0]["classifier_context"]["unexpected"] = json!("private");
        assert!(send(&route, &changed).is_err());
        send(&route, &request).unwrap();
        let (_, sent) = worker.join().unwrap();
        assert!(!sent.to_string().contains("private"));
        let guard = &sent["safeguards"][0];
        assert_eq!(guard["type"], "dangerous_tool_use");
        assert_eq!(guard["classifier_context"]["restricted"], true);
        assert_eq!(
            guard["classifier_context"]["rules"],
            request["safeguards"][0]["classifier_context"]["rules"]
        );
    }

    #[test]
    fn subscription_forwards_native_auth_and_capabilities_only_to_messages() {
        let (route, worker) =
            local_endpoint("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}", true);
        let mut headers = signed_in();
        headers.extend([
            ("X-Claude-Code-Request-Class".into(), "main".into()),
            ("x-claude-code-session-id".into(), "guest-secret".into()),
            ("cookie".into(), "guest-secret".into()),
            ("user-agent".into(), "guest-secret".into()),
            ("Host".into(), "guest-secret".into()),
        ]);
        let mut request = prompt();
        request["metadata"] = json!({"user_id":"guest-secret"});
        request["diagnostics"] = json!({"previous_message_id":"guest-secret"});
        let data = serde_json::to_vec(&request).unwrap();
        for path in [
            "/api/oauth/token",
            "/v1/messages/count_tokens",
            "/v1/messages?session=guest-secret",
        ] {
            assert!(
                route
                    .request("POST", path, &headers, Body::from_slice(&data))
                    .is_err()
            );
        }
        let reply = route
            .request("POST", MESSAGES, &headers, Body::from_slice(&data))
            .unwrap();
        assert_eq!(reply.status, 200);
        let (head, sent) = worker.join().unwrap();
        assert!(head.starts_with("post /v1/messages http/1.1\r\n"));
        assert!(head.contains(&format!("authorization: bearer {SIGN_IN}\r\n")));
        assert!(head.contains("anthropic-version: 2023-06-01\r\n"));
        assert!(head.contains("anthropic-beta: oauth-2025-04-20, future-feature-2027-01-01\r\n"));
        assert!(!head.contains("x-api-key") && !head.contains("guest-secret"));
        assert!(!head.contains("x-claude-code-"));
        assert_eq!(sent, prompt());
        assert!(!route.describe().contains(SIGN_IN));
        assert!(post(&route, &prompt()).is_err());
    }

    #[test]
    fn only_inference_fields_and_host_auth_reach_the_server() {
        let (route, worker) = local_api(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: first\n\ndata: second\n\n",
        );
        let headers = [
            ("X-Api-Key".into(), "guest-secret".into()),
            ("Authorization".into(), "Bearer guest-secret".into()),
            ("Cookie".into(), "guest-secret".into()),
            ("Host".into(), "elsewhere.invalid".into()),
            ("X-HTTP-Method-Override".into(), "DELETE".into()),
            ("x-claude-code-session-id".into(), "guest-secret".into()),
            (
                "Anthropic-Beta".into(),
                "guest-secret, claude-code-20250219".into(),
            ),
            ("anthropic-version".into(), "guest-secret".into()),
        ];
        let mut request = prompt();
        request["tools"] = json!([{"name":"Read","input_schema":{"type":"object"}}]);
        request["stream"] = json!(true);
        request["metadata"] = json!({"user_id":"guest-secret"});
        request["diagnostics"] = json!({"previous_message_id":"guest-secret"});
        let data = serde_json::to_vec(&request).unwrap();
        let response = route
            .request(
                "POST",
                "/v1/messages?beta=true",
                &headers,
                Body::from_slice(&data),
            )
            .unwrap();
        assert_eq!(
            response.body.into_bytes(1024).unwrap(),
            b"data: first\n\ndata: second\n\n"
        );
        let (head, sent) = worker.join().unwrap();
        assert!(head.starts_with("post /v1/messages?beta=true http/1.1\r\n"));
        assert!(head.contains(&format!("x-api-key: {KEY}\r\n")));
        assert!(head.contains("anthropic-version: 2023-06-01\r\n"));
        assert!(head.contains("anthropic-beta: claude-code-20250219\r\n"));
        assert!(!head.contains("guest-secret") && !head.contains("elsewhere.invalid"));
        assert!(!head.contains("method-override"));
        request.as_object_mut().unwrap().remove("metadata");
        request.as_object_mut().unwrap().remove("diagnostics");
        assert_eq!(sent, request);
        assert!(!route.checked());
    }

    #[test]
    fn redirect_is_never_followed_and_an_echoed_key_is_withheld() {
        let (route, worker) = local_api(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: /v1/messages\r\nContent-Length: 0\r\n\r\n",
        );
        assert_eq!(post(&route, &prompt()).unwrap().status, 307);
        worker.join().unwrap();
        let (route, worker) =
            local_api("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nfake-host-key-12345");
        let error = post(&route, &prompt()).unwrap_err();
        assert!(!error.to_string().contains(KEY));
        worker.join().unwrap();
    }
}
