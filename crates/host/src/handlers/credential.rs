//! A destination handler that adds a credential to every request.
//!
//! With it a program can make authenticated requests without ever holding
//! the credential: the credential lives in this handler, on the host, and
//! the program only has a handle to the handler. A program that is
//! compromised can still use the handle, within its methods and its path
//! prefix, but it has nothing to carry away and use somewhere else.
//!
//! The ways a credential could reach the program anyway, and what is done
//! about each:
//!
//! - The program sets the same header itself: its value is dropped.
//! - The server redirects to another site: handlers never follow redirects.
//! - The connection is not encrypted: [`Credentialed::wrap`] refuses a
//!   destination that is not `https`, except on the local machine.
//! - `TRACE` asks the server to send the request back: it is refused.
//! - The server sends the credential back in a response, as a debug page
//!   might: the response is read through a check that stops in front of
//!   the credential as it was sent, so the program never receives it. When
//!   the credential is near the start, the request fails as a whole. When
//!   it comes later, the response is cut there. So that this check sees
//!   the text, the handler does not ask for a compressed response. A server
//!   that encodes the credential in some other way gets past this check.
//!   The path prefix of the destination is the real limit on which
//!   endpoints the credential reaches.

use std::fmt;
use std::io::{self, Read};
use std::sync::Arc;

use base64::Engine;
use ureq::http::{HeaderName, HeaderValue};

use super::net::is_owned_request_header;
use super::{Body, Destination, Error, Outcome, Response};

/// Text that must not be shown. It has no `Display`, and its `Debug` does
/// not print it.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Result<Self, String> {
        let text = text.into();
        if text.is_empty() {
            return Err("the secret is empty".into());
        }
        if text.chars().any(char::is_control) {
            return Err("the secret has a line end or another control character".into());
        }
        Ok(Self(text))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// One header that proves who is asking.
#[derive(Debug, Clone)]
pub struct Credential {
    /// Header name in lower case.
    header: String,
    value: Secret,
    /// Texts that give the credential away if a response holds them: the
    /// header value, and the secret it was made from.
    telltales: Vec<Secret>,
    /// What kind of credential this is, without the secret.
    label: String,
}

impl Credential {
    /// `Authorization: Bearer <token>`
    pub fn bearer(token: Secret) -> Result<Self, String> {
        let value = Secret(format!("Bearer {}", token.expose()));
        Self::build("authorization", value, vec![token], "bearer token".into())
    }

    /// `Authorization: Basic <user:password in base64>`
    pub fn basic(user: &str, password: Secret) -> Result<Self, String> {
        if user.contains(':') || user.chars().any(char::is_control) {
            return Err(format!("`{user}` cannot be a user name"));
        }
        let pair = format!("{user}:{}", password.expose());
        let encoded = base64::engine::general_purpose::STANDARD.encode(pair);
        Self::build(
            "authorization",
            Secret(format!("Basic {encoded}")),
            vec![Secret(encoded), password],
            format!("basic, user {user}"),
        )
    }

    /// Any other header, such as `X-Api-Key`.
    pub fn header(name: &str, value: Secret) -> Result<Self, String> {
        let lower = name.to_ascii_lowercase();
        if HeaderName::from_bytes(lower.as_bytes()).is_err() {
            return Err(format!("`{name}` is not a header name"));
        }
        if is_owned_request_header(&lower) {
            return Err(format!("the header `{name}` is set by the handler itself"));
        }
        Self::build(&lower, value, Vec::new(), format!("header {lower}"))
    }

    fn build(
        header: &str,
        value: Secret,
        mut telltales: Vec<Secret>,
        label: String,
    ) -> Result<Self, String> {
        if HeaderValue::from_str(value.expose()).is_err() {
            return Err("the secret cannot be sent in a header".into());
        }
        telltales.push(value.clone());
        Ok(Self {
            header: header.to_string(),
            value,
            telltales,
            label,
        })
    }

    fn shows_in(&self, bytes: &[u8]) -> bool {
        self.telltales.iter().any(|telltale| {
            let needle = telltale.expose().as_bytes();
            bytes.windows(needle.len()).any(|window| window == needle)
        })
    }

    /// Length of the longest text that gives the credential away.
    fn longest_telltale(&self) -> usize {
        let lengths = self
            .telltales
            .iter()
            .map(|telltale| telltale.expose().len());
        lengths.max().unwrap_or(0)
    }
}

/// Most bytes of a response that are checked before the request counts as
/// done. It is one read, so a response that comes slowly is not waited for.
const FIRST_PIECE: usize = 16 * 1024;

const SENT_BACK: &str = "the server sent the credential back, so its response is withheld";

/// Passes a response body on, and stops with an error in front of the
/// first place where the credential shows.
///
/// A credential can lie across two reads. So the last bytes of what was
/// read, one fewer than the longest telltale, are kept back until the next
/// read shows that no telltale starts in them.
struct Guard<R> {
    inner: R,
    credential: Arc<Credential>,
    /// Bytes read and checked, not yet passed on.
    held: Vec<u8>,
    /// How many bytes at the front of `held` may be passed on.
    ready: usize,
    ended: bool,
    tripped: bool,
}

impl<R: Read> Guard<R> {
    fn new(inner: R, credential: Arc<Credential>) -> Self {
        Self {
            inner,
            credential,
            held: Vec::new(),
            ready: 0,
            ended: false,
            tripped: false,
        }
    }
}

impl<R: Read> Read for Guard<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.tripped {
                return Err(io::Error::other(SENT_BACK));
            }
            if self.ready > 0 {
                let count = buffer.len().min(self.ready);
                buffer[..count].copy_from_slice(&self.held[..count]);
                self.held.drain(..count);
                self.ready -= count;
                return Ok(count);
            }
            if self.ended {
                return Ok(0);
            }
            let mut chunk = [0u8; FIRST_PIECE];
            let count = self.inner.read(&mut chunk)?;
            if count == 0 {
                // Everything held was checked when it was read.
                self.ended = true;
                self.ready = self.held.len();
                continue;
            }
            self.held.extend_from_slice(&chunk[..count]);
            if self.credential.shows_in(&self.held) {
                self.tripped = true;
                self.held.clear();
                continue;
            }
            let kept_back = self.credential.longest_telltale().saturating_sub(1);
            self.ready = self.held.len().saturating_sub(kept_back);
        }
    }
}

/// A destination that adds a [`Credential`] to each request it sends.
pub struct Credentialed {
    inner: Arc<dyn Destination>,
    credential: Arc<Credential>,
}

impl Credentialed {
    /// Wraps `inner`. Fails when requests to `inner` are not encrypted,
    /// because then anyone on the path could read the credential.
    pub fn wrap(
        inner: Arc<dyn Destination>,
        credential: Credential,
    ) -> Result<Arc<dyn Destination>, String> {
        let origin = inner.origin();
        if !keeps_a_secret(&origin) {
            return Err(format!(
                "{origin} is not encrypted, so a credential cannot be sent there"
            ));
        }
        Ok(Arc::new(Self {
            inner,
            credential: Arc::new(credential),
        }))
    }

    fn refuse_trace(method: &str) -> Outcome<()> {
        if method.eq_ignore_ascii_case("TRACE") {
            return Err(Error::Denied(
                "TRACE would make the server send the credential back".into(),
            ));
        }
        Ok(())
    }
}

/// True for `https` origins, and for `http` on this machine, where there is
/// no network path to listen on.
fn keeps_a_secret(origin: &str) -> bool {
    if origin.starts_with("https://") {
        return true;
    }
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

impl Destination for Credentialed {
    fn describe(&self) -> String {
        format!(
            "{}, credential added by the handler ({})",
            self.inner.describe(),
            self.credential.label
        )
    }

    fn origin(&self) -> String {
        self.inner.origin()
    }

    fn permits(&self, method: &str, path: &str) -> Outcome<()> {
        Self::refuse_trace(method)?;
        self.inner.permits(method, path)
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(String, String)],
        body: Body<'_>,
    ) -> Outcome<Response> {
        Self::refuse_trace(method)?;
        let credential = &self.credential;
        let mut sent: Vec<(String, String)> = headers
            .iter()
            .filter(|(name, _)| {
                !name.eq_ignore_ascii_case(&credential.header)
                    && !name.eq_ignore_ascii_case("accept-encoding")
            })
            .cloned()
            .collect();
        sent.push((
            credential.header.clone(),
            credential.value.expose().to_string(),
        ));

        let response = self.inner.request(method, path, &sent, body)?;
        let withheld = || {
            Error::Failed(format!(
                "{} {path}: {SENT_BACK}",
                method.to_ascii_uppercase()
            ))
        };
        let in_a_header = response.headers.iter().any(|(name, value)| {
            credential.shows_in(name.as_bytes()) || credential.shows_in(value.as_bytes())
        });
        if in_a_header {
            return Err(withheld());
        }
        // The first piece of the body is checked now, so that the usual
        // case, a short answer that repeats the request, fails as a whole.
        // The rest is checked as it is read.
        let length = response.body.length();
        let mut guard = Guard::new(response.body, credential.clone());
        let mut first = vec![0u8; FIRST_PIECE];
        match guard.read(&mut first) {
            Ok(count) => first.truncate(count),
            Err(_) => return Err(withheld()),
        }
        Ok(Response {
            body: Body::from_reader(io::Cursor::new(first).chain(guard), length),
            ..response
        })
    }

    fn restrict(&self, methods: &[String], path_prefix: &str) -> Outcome<Arc<dyn Destination>> {
        Ok(Arc::new(Self {
            inner: self.inner.restrict(methods, path_prefix)?,
            credential: self.credential.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const TOKEN: &str = "tok_3f9a1c77e2";

    /// Stands for a server. It records the headers it is sent and answers
    /// with a fixed body.
    struct Server {
        origin: &'static str,
        answer: Vec<u8>,
        received: Mutex<Vec<Vec<(String, String)>>>,
    }

    impl Server {
        fn answering(origin: &'static str, answer: &str) -> Arc<Self> {
            Arc::new(Self {
                origin,
                answer: answer.as_bytes().to_vec(),
                received: Mutex::new(Vec::new()),
            })
        }
    }

    impl Destination for Server {
        fn describe(&self) -> String {
            format!("destination {}", self.origin)
        }

        fn origin(&self) -> String {
            self.origin.into()
        }

        fn permits(&self, _: &str, _: &str) -> Outcome<()> {
            Ok(())
        }

        fn request(
            &self,
            _: &str,
            _: &str,
            headers: &[(String, String)],
            _: Body<'_>,
        ) -> Outcome<Response> {
            self.received.lock().unwrap().push(headers.to_vec());
            Ok(Response {
                status: 200,
                headers: Vec::new(),
                body: Body::from_bytes(self.answer.clone()),
            })
        }

        fn restrict(&self, _: &[String], _: &str) -> Outcome<Arc<dyn Destination>> {
            Err(Error::Denied("not in this test".into()))
        }
    }

    fn bearer() -> Credential {
        Credential::bearer(Secret::new(TOKEN).unwrap()).unwrap()
    }

    #[test]
    fn the_handler_sets_the_header_whatever_the_program_sends() {
        let server = Server::answering("https://api.example", "fine");
        let handler = Credentialed::wrap(server.clone(), bearer()).unwrap();
        let from_program = [
            ("Authorization".to_string(), "Bearer mine".to_string()),
            ("authorization".to_string(), "Basic bWU6bWU=".to_string()),
            ("Accept-Encoding".to_string(), "gzip".to_string()),
            ("X-Other".to_string(), "kept".to_string()),
        ];
        handler
            .request("GET", "/a", &from_program, Body::empty())
            .unwrap();

        assert_eq!(
            server.received.lock().unwrap()[0],
            [
                ("X-Other".to_string(), "kept".to_string()),
                ("authorization".to_string(), format!("Bearer {TOKEN}")),
            ]
        );
    }

    #[test]
    fn nothing_that_describes_the_handler_shows_the_secret() {
        let server = Server::answering("https://api.example", "fine");
        let credential = bearer();
        let shown = format!("{credential:?} {:?}", Secret::new(TOKEN).unwrap());
        let handler = Credentialed::wrap(server, credential).unwrap();
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(!handler.describe().contains(TOKEN));
        assert!(handler.describe().contains("bearer token"));
    }

    #[test]
    fn a_response_that_holds_the_credential_is_withheld() {
        let password = Secret::new("hunter2-hunter2").unwrap();
        let basic = Credential::basic("bot", password).unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode("bot:hunter2-hunter2");
        let cases = [
            (bearer(), format!("you sent: Bearer {TOKEN}")),
            (bearer(), format!("{{\"token\":\"{TOKEN}\"}}")),
            (basic.clone(), format!("Authorization: Basic {encoded}")),
            (basic, "password was hunter2-hunter2".to_string()),
        ];
        for (credential, answer) in cases {
            let server = Server::answering("https://api.example", &answer);
            let handler = Credentialed::wrap(server, credential).unwrap();
            let outcome = handler.request("GET", "/debug", &[], Body::empty());
            let Err(Error::Failed(why)) = outcome else {
                panic!("`{answer}` must be withheld");
            };
            assert!(!why.contains(TOKEN) && !why.contains("hunter2"), "{why}");
        }
    }

    #[test]
    fn trace_is_refused() {
        let server = Server::answering("https://api.example", "fine");
        let handler = Credentialed::wrap(server.clone(), bearer()).unwrap();
        assert!(matches!(
            handler.permits("trace", "/a"),
            Err(Error::Denied(_))
        ));
        assert!(matches!(
            handler.request("TRACE", "/a", &[], Body::empty()),
            Err(Error::Denied(_))
        ));
        assert!(server.received.lock().unwrap().is_empty());
    }

    #[test]
    fn a_credential_goes_only_where_the_connection_is_encrypted() {
        for origin in [
            "https://api.example",
            "http://localhost:8080",
            "http://127.0.0.1",
            "http://[::1]:9",
        ] {
            let server = Server::answering(origin, "fine");
            assert!(Credentialed::wrap(server, bearer()).is_ok(), "{origin}");
        }
        for origin in [
            "http://api.example",
            "http://localhost.example:80",
            "http://10.0.0.1:8080",
        ] {
            let server = Server::answering(origin, "fine");
            assert!(Credentialed::wrap(server, bearer()).is_err(), "{origin}");
        }
    }

    #[test]
    fn a_credential_must_be_something_a_header_can_carry() {
        assert!(Secret::new("").is_err());
        assert!(Secret::new("a\r\nX-Injected: 1").is_err());
        let secret = || Secret::new("value").unwrap();
        assert!(Credential::basic("a:b", secret()).is_err());
        assert!(Credential::header("X-Api-Key", secret()).is_ok());
        for name in [
            "Host",
            "content-length",
            "Proxy-Authorization",
            "bad name",
            "",
        ] {
            assert!(Credential::header(name, secret()).is_err(), "{name:?}");
        }
    }

    /// Gives its bytes a few at a time, as a slow connection does.
    struct Trickle(io::Cursor<Vec<u8>>, usize);

    impl Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = buffer.len().min(self.1);
            self.0.read(&mut buffer[..count])
        }
    }

    fn through_guard(text: &[u8], step: usize) -> (Vec<u8>, bool) {
        let credential = Arc::new(bearer());
        let mut guard = Guard::new(Trickle(io::Cursor::new(text.to_vec()), step), credential);
        let mut passed = Vec::new();
        let mut buffer = [0u8; 7];
        loop {
            match guard.read(&mut buffer) {
                Ok(0) => return (passed, false),
                Ok(count) => passed.extend_from_slice(&buffer[..count]),
                Err(_) => return (passed, true),
            }
        }
    }

    #[test]
    fn a_long_response_is_cut_in_front_of_the_credential() {
        let before = "x".repeat(300_000);
        let text = format!("{before}{TOKEN} and more");
        // Whatever the size of each read, also when the credential lies
        // across two of them, no part of the response from the credential
        // on is passed.
        for step in [1, 2, 3, 5, 8, 13, 4096, 1 << 20] {
            let (passed, stopped) = through_guard(text.as_bytes(), step);
            assert!(stopped, "step {step}");
            assert!(before.as_bytes().starts_with(&passed), "step {step}");
        }
        // The same through the handler: the request itself succeeds, because
        // the start of the response is clean, and the body ends in an error.
        let server = Server::answering("https://api.example", &text);
        let handler = Credentialed::wrap(server, bearer()).unwrap();
        let response = handler.request("GET", "/a", &[], Body::empty()).unwrap();
        let failure = response.body.into_bytes(u64::MAX).unwrap_err();
        assert!(failure.to_string().contains("withheld"));
    }

    #[test]
    fn a_response_without_the_credential_passes_whole() {
        // Text that is almost the credential, at the very end as well.
        let almost = &TOKEN[..TOKEN.len() - 1];
        let text = format!("{}{almost} {almost}", "y".repeat(100_000));
        for step in [1, 3, 4096, 1 << 20] {
            let (passed, stopped) = through_guard(text.as_bytes(), step);
            assert!(!stopped, "step {step}");
            assert_eq!(passed, text.as_bytes(), "step {step}");
        }
        let server = Server::answering("https://api.example", &text);
        let handler = Credentialed::wrap(server, bearer()).unwrap();
        let response = handler.request("GET", "/a", &[], Body::empty()).unwrap();
        assert_eq!(response.body.length(), Some(text.len() as u64));
        assert_eq!(response.body.into_bytes(u64::MAX).unwrap(), text.as_bytes());
    }
}
