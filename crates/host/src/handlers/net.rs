//! Destination handlers.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::{Body, Destination, Error, Outcome, Response};

mod claude;
mod codex;
pub use claude::ClaudeInference;
pub use codex::CodexInference;

/// A connection that moves no byte for this long is given up.
const STALLED: Duration = Duration::from_secs(120);

/// Request headers the handler or its HTTP client sets. A program's values
/// for them are dropped: `host` could name another site at the same
/// address, and the rest describe a connection the program does not have.
const OWNED_REQUEST_HEADERS: [&str; 10] = [
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "upgrade",
    "expect",
    "proxy-connection",
];

/// Whether a request header is one the handler sets itself, so that a value
/// from anywhere else is dropped.
pub(crate) fn is_owned_request_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    OWNED_REQUEST_HEADERS.contains(&name.as_str()) || name.starts_with("proxy-")
}

/// Response headers that describe the handler's own connection to the
/// server, not the response.
const CONNECTION_RESPONSE_HEADERS: [&str; 5] = [
    "connection",
    "keep-alive",
    "transfer-encoding",
    "trailer",
    "upgrade",
];

/// What a destination handle may reach: some methods, on paths under one
/// prefix, at one origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// `scheme://host[:port]`, lower case, no trailing slash.
    origin: String,
    /// Path prefix without a trailing slash. Empty means the whole origin.
    prefix: String,
    methods: BTreeSet<String>,
}

impl Scope {
    /// Parses `scheme://host[:port][/prefix]` and a list of methods.
    pub fn new(url_prefix: &str, methods: &[&str]) -> Result<Self, String> {
        let (scheme, rest) = url_prefix
            .split_once("://")
            .ok_or("a destination must start with http:// or https://")?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(format!("unsupported scheme `{scheme}`"));
        }
        let (authority, path) = match rest.find('/') {
            Some(slash) => rest.split_at(slash),
            None => (rest, ""),
        };
        let valid_authority = !authority.is_empty()
            && authority
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
        if !valid_authority {
            return Err(format!("`{authority}` is not a plain host[:port]"));
        }
        let methods = normalise_methods(methods.iter().copied())?;
        if methods.is_empty() {
            return Err("a destination needs at least one method".into());
        }
        // One origin has one spelling, so that origins can be compared.
        let authority = authority.to_ascii_lowercase();
        let usual_port = if scheme == "https" { ":443" } else { ":80" };
        let authority = authority.strip_suffix(usual_port).unwrap_or(&authority);
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            prefix: normalise_prefix(path).map_err(|e| e.to_string())?,
            methods,
        })
    }

    /// Checks one request against the scope and returns the full URL.
    fn permit(&self, method: &str, path: &str) -> Outcome<String> {
        let method = method.to_ascii_uppercase();
        if !self.methods.contains(&method) {
            return Err(Error::Denied(format!(
                "method {method} is not allowed here"
            )));
        }
        let path_only = check_path(path)?;
        if !within(&self.prefix, path_only) {
            return Err(Error::Denied(format!(
                "{path_only} is outside {}/",
                self.prefix
            )));
        }
        Ok(format!("{}{path}", self.origin))
    }

    /// A scope that allows no more than this one.
    fn narrow(&self, methods: &[String], prefix: &str) -> Outcome<Scope> {
        let methods =
            normalise_methods(methods.iter().map(String::as_str)).map_err(Error::Denied)?;
        if methods.is_empty() {
            return Err(Error::Denied(
                "a destination needs at least one method".into(),
            ));
        }
        if let Some(extra) = methods.difference(&self.methods).next() {
            return Err(Error::Denied(format!(
                "cannot add method {extra}: restrict can only take authority away"
            )));
        }
        let prefix = normalise_prefix(prefix)?;
        if !within(&self.prefix, &prefix) {
            return Err(Error::Denied(format!(
                "{prefix}/ is outside {}/: restrict can only take authority away",
                self.prefix
            )));
        }
        Ok(Scope {
            origin: self.origin.clone(),
            prefix,
            methods,
        })
    }

    fn describe(&self) -> String {
        let methods: Vec<&str> = self.methods.iter().map(String::as_str).collect();
        format!(
            "destination {}{}/ [{}]",
            self.origin,
            self.prefix,
            methods.join(",")
        )
    }
}

fn normalise_methods<'a>(
    methods: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<String>, String> {
    methods
        .map(|method| {
            if !method.is_empty() && method.chars().all(|c| c.is_ascii_alphabetic()) {
                Ok(method.to_ascii_uppercase())
            } else {
                Err(format!("`{method}` is not an HTTP method"))
            }
        })
        .collect()
}

fn normalise_prefix(prefix: &str) -> Outcome<String> {
    if prefix.is_empty() || prefix == "/" {
        return Ok(String::new());
    }
    let path = check_path(prefix)?;
    if path.len() != prefix.len() {
        return Err(Error::Denied("a prefix cannot have a query".into()));
    }
    Ok(path.trim_end_matches('/').to_string())
}

/// Rejects every path that a server or a proxy could read differently from
/// this check, and returns the path without its query.
fn check_path(path: &str) -> Outcome<&str> {
    let deny = |why: &str| Err(Error::Denied(format!("path `{path}`: {why}")));
    if !path.starts_with('/') {
        return deny("must start with /");
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '#' | '\\'))
    {
        return deny("contains a character that is not allowed");
    }
    let path_only = path.split_once('?').map_or(path, |(before, _)| before);
    let lower = path_only.to_ascii_lowercase();
    if ["%2e", "%2f", "%5c"]
        .iter()
        .any(|code| lower.contains(code))
    {
        return deny("contains an encoded dot, slash or backslash");
    }
    let mut segments = path_only[1..].split('/').peekable();
    while let Some(segment) = segments.next() {
        let last = segments.peek().is_none();
        if segment == "." || segment == ".." || (segment.is_empty() && !last) {
            return deny("contains an empty, `.` or `..` segment");
        }
    }
    Ok(path_only)
}

/// True when `path` is `prefix` itself or is below it. Both are already
/// checked, and `prefix` has no trailing slash.
fn within(prefix: &str, path: &str) -> bool {
    match path.strip_prefix(prefix) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

/// A destination reached with a real HTTP client.
///
/// Redirects are returned to the program, not followed: a redirect could
/// lead outside the scope. Proxy settings from the environment are ignored.
pub struct HttpDestination {
    scope: Scope,
    agent: ureq::Agent,
}

impl HttpDestination {
    /// A destination whose server must show a certificate from one of the
    /// public certificate authorities.
    pub fn new(scope: Scope) -> Self {
        Self::with_tls(scope, ureq::tls::TlsConfig::default())
    }

    /// A destination whose server must show a certificate from the
    /// authority in `root_pem` and from no other. This is for servers with a
    /// private certificate authority.
    pub fn trusting(scope: Scope, root_pem: &[u8]) -> Result<Self, String> {
        let root = ureq::tls::Certificate::from_pem(root_pem).map_err(|e| e.to_string())?;
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::new_with_certs(&[root]))
            .build();
        Ok(Self::with_tls(scope, tls))
    }

    fn with_tls(scope: Scope, tls: ureq::tls::TlsConfig) -> Self {
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .proxy(None)
            .tls_config(tls)
            // A body may take any time as long as it keeps moving. What
            // ends a request is one step that stands still.
            .timeout_resolve(Some(Duration::from_secs(30)))
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(STALLED))
            .timeout_per_write(Some(STALLED))
            .build();
        Self {
            scope,
            agent: ureq::Agent::new_with_config(config),
        }
    }
}

impl Destination for HttpDestination {
    fn describe(&self) -> String {
        self.scope.describe()
    }

    fn origin(&self) -> String {
        self.scope.origin.clone()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        self.scope.permit(method, path).map(|_| ())
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        mut body: Body<'_>,
    ) -> Outcome<Response> {
        let url = self.scope.permit(method, path)?;
        let failed = |e: &dyn std::fmt::Display| Error::Failed(format!("{method} {path}: {e}"));
        let invalid = |e: &dyn std::fmt::Display| Error::Denied(format!("{method} {path}: {e}"));
        let mut builder = ureq::http::Request::builder()
            .method(method.to_ascii_uppercase().as_str())
            .uri(&url);
        for (name, value) in headers {
            if !is_owned_request_header(name) {
                builder = builder.header(name.to_ascii_lowercase(), value);
            }
        }
        let result = if body.is_empty() {
            self.agent.run(builder.body(()).map_err(|e| invalid(&e))?)
        } else {
            // With a length the client sends the body as it is. Without
            // one it sends it in chunks.
            if let Some(length) = body.length() {
                builder = builder.header("content-length", length);
            }
            let sent = ureq::SendBody::from_reader(&mut body);
            self.agent.run(builder.body(sent).map_err(|e| invalid(&e))?)
        };
        let (head, body) = result.map_err(|e| failed(&e))?.into_parts();

        let status = head.status.as_u16();
        let no_body =
            method.eq_ignore_ascii_case("HEAD") || status < 200 || matches!(status, 204 | 304);
        let length = if no_body {
            Some(0)
        } else {
            head.headers
                .get("content-length")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
        };
        let headers = head
            .headers
            .iter()
            .filter(|(name, _)| !CONNECTION_RESPONSE_HEADERS.contains(&name.as_str()))
            .map(|(name, value)| {
                let value = String::from_utf8_lossy(value.as_bytes()).into_owned();
                (name.as_str().to_string(), value)
            })
            .collect();
        Ok(Response {
            status,
            headers,
            body: Body::from_reader(body.into_reader(), length),
        })
    }

    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>> {
        Ok(Arc::new(HttpDestination {
            scope: self.scope.narrow(methods, path_prefix)?,
            agent: self.agent.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        Scope::new("https://Registry.Example/pkg", &["get", "HEAD"]).unwrap()
    }

    #[test]
    fn permits_only_the_listed_methods_under_the_prefix() {
        let scope = scope();
        assert_eq!(
            scope.permit("GET", "/pkg/a?v=1").unwrap(),
            "https://registry.example/pkg/a?v=1"
        );
        assert!(scope.permit("get", "/pkg").is_ok());
        assert!(matches!(
            scope.permit("POST", "/pkg/a"),
            Err(Error::Denied(_))
        ));
        assert!(matches!(
            scope.permit("GET", "/other"),
            Err(Error::Denied(_))
        ));
    }

    #[test]
    fn an_origin_has_one_spelling() {
        let origin = |url: &str| Scope::new(url, &["GET"]).unwrap().origin;
        assert_eq!(origin("https://Host.Example:443/a"), "https://host.example");
        assert_eq!(origin("http://host.example:80"), "http://host.example");
        assert_eq!(origin("https://host.example:80"), "https://host.example:80");
        assert_eq!(
            origin("http://host.example:8443/"),
            "http://host.example:8443"
        );
    }

    #[test]
    fn a_prefix_ends_at_a_segment_boundary() {
        assert!(scope().permit("GET", "/pkgs/a").is_err());
    }

    #[test]
    fn rejects_paths_that_could_be_read_two_ways() {
        let scope = scope();
        for path in [
            "/pkg/../admin",
            "/pkg/./a",
            "/pkg//a",
            "/pkg/%2e%2e/admin",
            "/pkg/a%2Fb",
            "/pkg/a\\b",
            "/pkg/a#frag",
            "/pkg/a b",
            "pkg/a",
            "//evil.example/pkg",
        ] {
            assert!(
                scope.permit("GET", path).is_err(),
                "{path} must be rejected"
            );
        }
    }

    #[test]
    fn narrowing_can_only_take_authority_away() {
        let scope = scope();
        let narrow = scope.narrow(&["GET".into()], "/pkg/a").unwrap();
        assert!(narrow.permit("GET", "/pkg/a/1").is_ok());
        assert!(narrow.permit("HEAD", "/pkg/a/1").is_err());
        assert!(narrow.permit("GET", "/pkg/b").is_err());

        assert!(scope.narrow(&["POST".into()], "/pkg").is_err());
        assert!(scope.narrow(&["GET".into()], "/").is_err());
        assert!(scope.narrow(&["GET".into()], "/other").is_err());
        assert!(scope.narrow(&[], "/pkg").is_err());
    }

    #[test]
    fn rejects_a_destination_with_user_information() {
        assert!(Scope::new("https://user@host.example/", &["GET"]).is_err());
        assert!(Scope::new("ftp://host.example/", &["GET"]).is_err());
        assert!(Scope::new("https://host.example/", &[]).is_err());
    }
}
