//! A proxy that turns the HTTP of an opaque program into calls on
//! destination handlers.
//!
//! A program in a microVM cannot call a handler. It speaks HTTP, most often
//! inside TLS, and this proxy is the only thing it can connect to. The proxy:
//!
//! 1. accepts `CONNECT host:port` only for an origin that some handler has,
//! 2. answers the TLS handshake itself, with a certificate for that host
//!    signed by an authority made for this one proxy. Only the program
//!    behind the proxy is told to trust that authority, and its key never
//!    leaves this process,
//! 3. reads each request and gives its method, path, headers and body to a
//!    handler. The handler checks the request and sends it.
//!
//! The proxy has no authority of its own and opens no connection to the
//! outside. Everything it lets through went through a handler, so a
//! restricted, held or recorded handler stays restricted, held or recorded.
//!
//! Bodies are passed on as they come, in both directions, so their size is
//! not limited and a response that arrives slowly is seen as it arrives.
//! Only HTTP/1.1 is spoken, and a connection cannot change to another
//! protocol, so there is no WebSocket.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

use super::{Body, Destination, Error, Outcome, Response};

/// Longest request line and headers the proxy reads.
const MAX_HEAD: usize = 64 * 1024;
/// Most bytes of a request body that are read only to be dropped.
const DROPPED_BODY: usize = 64 * 1024;
/// Bytes of a body moved in one step.
const STEP: usize = 64 * 1024;
/// A connection that is silent for this long is closed.
const IDLE: Duration = Duration::from_secs(120);

/// A running proxy. It stops when this value is dropped.
pub struct Proxy {
    socket: PathBuf,
    server: Server,
}

/// A proxy for a local client. The URL contains an ephemeral credential.
/// Keep it out of command arguments, logs and debug representations.
pub struct LoopbackProxy {
    address: SocketAddr,
    url: String,
    server: Server,
}

struct Server {
    authority_pem: String,
    stop: Arc<AtomicBool>,
    accepting: Option<JoinHandle<()>>,
}

impl Proxy {
    /// Starts a proxy that listens on a new socket in `directory` and serves
    /// requests with `destinations` and nothing else.
    pub fn start(
        directory: &Path,
        destinations: Vec<Arc<dyn Destination>>,
    ) -> Result<Self, String> {
        let socket = directory.join("proxy.sock");
        let authority = Authority::new()?;
        let listener = UnixListener::bind(&socket)
            .map_err(|e| format!("cannot listen on {}: {e}", socket.display()))?;
        let server = Server::start(
            authority,
            destinations,
            None,
            move || listener.accept().map(|(stream, _)| stream),
            |stream: &UnixStream| {
                let _ = stream.set_read_timeout(Some(IDLE));
                let _ = stream.set_write_timeout(Some(IDLE));
            },
            |stream| stream.shutdown(Shutdown::Both),
        );
        Ok(Self { socket, server })
    }

    /// Bind a per-run loopback port. Authenticate each CONNECT before
    /// touching a destination or minting a certificate, even for localhost.
    pub fn start_loopback(
        destinations: Vec<Arc<dyn Destination>>,
    ) -> Result<LoopbackProxy, String> {
        let authority = Authority::new()?;
        let mut random = [0u8; 32];
        getrandom::fill(&mut random)
            .map_err(|_| "cannot generate local proxy password".to_string())?;
        let credentials = format!("capos:{}", URL_SAFE_NO_PAD.encode(random));
        let auth = STANDARD.encode(&credentials);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| format!("cannot listen on loopback: {e}"))?;
        let address = listener
            .local_addr()
            .map_err(|e| format!("cannot obtain local proxy address: {e}"))?;
        let server = Server::start(
            authority,
            destinations,
            Some(auth),
            move || listener.accept().map(|(stream, _)| stream),
            |stream: &TcpStream| {
                let _ = stream.set_read_timeout(Some(IDLE));
                let _ = stream.set_write_timeout(Some(IDLE));
            },
            |stream| stream.shutdown(Shutdown::Both),
        );
        Ok(LoopbackProxy {
            address,
            url: format!("http://{credentials}@{address}"),
            server,
        })
    }

    /// The socket a client connects to.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// The certificate a client must trust to speak TLS through this proxy.
    pub fn authority_pem(&self) -> &str {
        &self.server.authority_pem
    }
}

impl LoopbackProxy {
    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// A secret URL for the client's HTTPS_PROXY environment variable.
    pub fn proxy_url(&self) -> &str {
        &self.url
    }

    pub fn authority_pem(&self) -> &str {
        &self.server.authority_pem
    }
}

impl Server {
    fn start<S: Send + Sync + 'static>(
        authority: Authority,
        destinations: Vec<Arc<dyn Destination>>,
        auth: Option<String>,
        accept: impl Fn() -> io::Result<S> + Send + 'static,
        configure: fn(&S),
        shutdown: fn(&S) -> io::Result<()>,
    ) -> Self
    where
        for<'a> &'a S: Read + Write,
    {
        let authority_pem = authority.pem.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let service = Arc::new(Service {
            destinations,
            authority,
            auth,
            stopping: stop.clone(),
        });
        let stopping = stop.clone();
        let accepting = std::thread::spawn(move || {
            let mut active: Vec<Weak<S>> = Vec::new();
            // Each worker holds a sender until it exits. Disconnection
            // signals that even workers serving upstream requests are done.
            let (running, done) = mpsc::channel::<()>();
            loop {
                let stream = accept();
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        let service = service.clone();
                        active.retain(|socket| socket.strong_count() > 0);
                        // Bound worker creation even before a local client authenticates.
                        if service.auth.is_some() && active.len() >= 64 {
                            continue;
                        }
                        let stream = Arc::new(stream);
                        active.push(Arc::downgrade(&stream));
                        let worker = running.clone();
                        std::thread::spawn(move || {
                            configure(&stream);
                            service.serve(stream.as_ref());
                            drop(worker);
                        });
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
            for stream in active.iter().filter_map(Weak::upgrade) {
                let _ = shutdown(&stream);
            }
            drop(running);
            // A synchronous destination can be waiting for a remote peer
            // or human approval. Bound the wait across all workers.
            let _ = done.recv_timeout(Duration::from_secs(2));
        });
        Self {
            authority_pem,
            stop,
            accepting: Some(accepting),
        }
    }

    fn stop(&mut self, wake: impl FnOnce()) {
        self.stop.store(true, Ordering::SeqCst);
        // One more connection wakes the thread that waits in `accept`.
        wake();
        if let Some(accepting) = self.accepting.take() {
            let _ = accepting.join();
        }
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.server.stop(|| {
            let _ = UnixStream::connect(&self.socket);
        });
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Drop for LoopbackProxy {
    fn drop(&mut self) {
        self.server.stop(|| {
            let _ = TcpStream::connect(self.address);
        });
    }
}

/// The certificate authority of one proxy.
struct Authority {
    issuer: Issuer<'static, KeyPair>,
    pem: String,
    provider: Arc<CryptoProvider>,
}

impl Authority {
    fn new() -> Result<Self, String> {
        let text = |e: rcgen::Error| format!("cannot make a certificate authority: {e}");
        let key = KeyPair::generate().map_err(text)?;
        let mut params = CertificateParams::default();
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "capOS proxy authority (one run)");
        // It may sign certificates for servers, and no further authority.
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let pem = params.self_signed(&key).map_err(text)?.pem();
        Ok(Self {
            issuer: Issuer::new(params, key),
            pem,
            provider: Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        })
    }

    /// A TLS configuration that presents a new certificate for `host`.
    fn server_config(&self, host: &str) -> Result<Arc<ServerConfig>, String> {
        let text = |e: rcgen::Error| format!("cannot make a certificate for {host}: {e}");
        let key = KeyPair::generate().map_err(text)?;
        let mut params = CertificateParams::new(vec![host.to_string()]).map_err(text)?;
        params.distinguished_name = DistinguishedName::new();
        params.distinguished_name.push(DnType::CommonName, host);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let certificate = params.signed_by(&key, &self.issuer).map_err(text)?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .and_then(|builder| {
                builder
                    .with_no_client_auth()
                    .with_single_cert(vec![certificate.der().clone()], key)
            })
            .map_err(|e| format!("cannot serve TLS for {host}: {e}"))?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

struct Service {
    destinations: Vec<Arc<dyn Destination>>,
    authority: Authority,
    auth: Option<String>,
    stopping: Arc<AtomicBool>,
}

impl Service {
    fn serve<S: Read + Write>(&self, stream: S) {
        let mut connection = Connection::new(stream);
        // Errors here are the client's: it went away or sent something that
        // is not HTTP. There is nobody to report them to.
        let _ = self.serve_plain(&mut connection);
    }

    /// Serves a connection that has not started TLS: requests for `http://`
    /// URLs, or one `CONNECT`.
    fn serve_plain<S: Read + Write>(&self, connection: &mut Connection<S>) -> io::Result<()> {
        loop {
            let Some(mut head) = connection.read_head_or_refuse()? else {
                return Ok(());
            };
            if let Some(expected) = &self.auth {
                if !head.authorized(expected) {
                    return connection.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"capOS\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
                }
                if head.method != "CONNECT" {
                    return connection
                        .refuse(403, "the local proxy accepts only HTTPS via CONNECT");
                }
            }
            if head.method.eq_ignore_ascii_case("CONNECT") {
                return self.serve_tunnel(connection, &head);
            }
            let (origin, path) = match split_absolute(&head.target) {
                Ok(parts) => parts,
                Err(why) => return connection.refuse(400, &why),
            };
            head.target = path;
            if !self.exchange(connection, &origin, &head)? {
                return Ok(());
            }
        }
    }

    /// Answers a `CONNECT`, then serves the requests inside its TLS session.
    fn serve_tunnel<S: Read + Write>(
        &self,
        connection: &mut Connection<S>,
        head: &Head,
    ) -> io::Result<()> {
        let (origin, host) = match tunnel_origin(&head.target) {
            Ok(parts) => parts,
            Err(why) => return connection.refuse(400, &why),
        };
        // Refused before any handshake: the client gets a clear answer, and
        // no certificate is made for a host nobody granted.
        if !self.destinations.iter().any(|d| d.origin() == origin) {
            return connection.refuse(403, &no_destination(&origin).to_string());
        }
        let config = match self.authority.server_config(&host) {
            Ok(config) => config,
            Err(why) => return connection.refuse(502, &why),
        };
        connection.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
        let session = ServerConnection::new(config).map_err(io::Error::other)?;
        let mut tunnel = Connection::new(StreamOwned::new(session, connection));
        loop {
            let Some(mut head) = tunnel.read_head_or_refuse()? else {
                return Ok(());
            };
            if self.auth.is_some() {
                head.headers
                    .retain(|(name, _)| !name.eq_ignore_ascii_case("proxy-authorization"));
            }
            if !self.exchange(&mut tunnel, &origin, &head)? {
                return Ok(());
            }
        }
    }

    /// Handles one request for `origin`. Returns whether the connection can
    /// carry another one.
    fn exchange<S: Read + Write>(
        &self,
        connection: &mut Connection<S>,
        origin: &str,
        head: &Head,
    ) -> io::Result<bool> {
        let length = match connection.expect_body(head) {
            Ok(length) => length,
            Err(why) => {
                connection.refuse(400, &why)?;
                return Ok(false);
            }
        };
        // The handler reads the body from the connection as it sends it on.
        let body = match length {
            Some(0) => Body::empty(),
            length => Body::from_reader(RequestBody(&mut *connection), length),
        };
        let outcome = self.dispatch(origin, head, body);
        if let Some(why) = connection.malformed.take() {
            connection.refuse(400, &why)?;
            return Ok(false);
        }
        // A body the handler did not read to its end is still on the
        // connection. A short one is read and dropped. After a long one, or
        // one the client has not started to send, no further request can be
        // read from the connection.
        connection.drop_short_body();
        let reusable = head.keep_alive && connection.incoming == Incoming::Done;
        let response = outcome.unwrap_or_else(|error| {
            let status = match error {
                Error::Denied(_) | Error::Rejected(_) => 403,
                Error::NotFound(_) => 404,
                Error::Failed(_) | Error::TimedOut(_) => 502,
            };
            plain_text(status, &error.to_string())
        });
        connection.send(response, reusable, head.is_head(), !head.old_version)
    }

    /// Gives the request to a handler for `origin`: the first one that
    /// permits it, or else the first one, which then refuses it and so has
    /// the refusal on its record.
    fn dispatch(&self, origin: &str, head: &Head, body: Body<'_>) -> Outcome<Response> {
        let mut candidates = self.destinations.iter().filter(|d| d.origin() == origin);
        let first = candidates.next().ok_or_else(|| no_destination(origin))?;
        let chosen = std::iter::once(first)
            .chain(candidates)
            .find(|d| d.permits(&head.method, &head.target).is_ok())
            .unwrap_or(first);
        if self.stopping.load(Ordering::SeqCst) {
            return Err(Error::Failed("proxy stopped".into()));
        }
        chosen.request(&head.method, &head.target, &head.headers, body)
    }
}

fn no_destination(origin: &str) -> Error {
    Error::Denied(format!("no destination was granted for {origin}"))
}

fn plain_text(status: u16, text: &str) -> Response {
    Response {
        status,
        headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
        body: Body::from_bytes(format!("capOS: {text}\n").into_bytes()),
    }
}

fn valid_authority(authority: &str) -> bool {
    !authority.is_empty()
        && authority
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

/// Reads the `host:port` of a `CONNECT` as an `https` origin, and returns
/// the host on its own as well.
fn tunnel_origin(target: &str) -> Result<(String, String), String> {
    let bad = || format!("`{target}` is not host:port");
    let (host, port) = target.rsplit_once(':').ok_or_else(bad)?;
    let port: u16 = port.parse().map_err(|_| bad())?;
    if !valid_authority(host) {
        return Err(bad());
    }
    let host = host.to_ascii_lowercase();
    let origin = if port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{port}")
    };
    let name = host.trim_start_matches('[').trim_end_matches(']');
    Ok((origin, name.to_string()))
}

/// Splits `http://host[:port]/path` into its origin and its path.
fn split_absolute(target: &str) -> Result<(String, String), String> {
    let scheme = target.get(..7).unwrap_or("");
    if !scheme.eq_ignore_ascii_case("http://") {
        return Err(format!(
            "`{target}`: a request outside CONNECT must name a full http:// URL"
        ));
    }
    let rest = &target[7..];
    let (authority, path) = match rest.find('/') {
        Some(slash) => rest.split_at(slash),
        None => (rest, "/"),
    };
    if !valid_authority(authority) {
        return Err(format!("`{authority}` is not a plain host[:port]"));
    }
    let authority = authority.to_ascii_lowercase();
    let authority = authority.strip_suffix(":80").unwrap_or(&authority);
    Ok((format!("http://{authority}"), path.to_string()))
}

/// The request line and headers of one request.
struct Head {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    keep_alive: bool,
    /// HTTP/1.0, which cannot take a body sent in chunks.
    old_version: bool,
}

impl Head {
    fn authorized(&self, expected: &str) -> bool {
        let mut values = self.values("proxy-authorization");
        let Some((scheme, credentials)) = values.next().and_then(|value| value.split_once(' '))
        else {
            return false;
        };
        values.next().is_none()
            && scheme.eq_ignore_ascii_case("basic")
            && credentials.as_bytes() == expected.as_bytes()
    }
    fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(given, _)| given.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn has_token(&self, name: &str, token: &str) -> bool {
        self.values(name)
            .flat_map(|value| value.split(','))
            .any(|part| part.trim().eq_ignore_ascii_case(token))
    }

    fn is_head(&self) -> bool {
        self.method.eq_ignore_ascii_case("HEAD")
    }
}

/// Where the connection is in the body of the request it is reading.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Incoming {
    /// There is no body, or all of it was read.
    Done,
    /// This many bytes of a body with a known length are left.
    Length(u64),
    /// The next line is the size of a chunk.
    ChunkSize,
    /// This many bytes of the chunk are left.
    Chunk(u64),
    /// The next line is the empty one that ends a chunk.
    ChunkEnd,
    /// Reading failed. What is left on the connection has no meaning.
    Broken,
}

fn malformed(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// A stream, the bytes already read from it but not yet used, and the
/// state of the request body that is being read from it.
struct Connection<S> {
    stream: S,
    pending: Vec<u8>,
    incoming: Incoming,
    /// The client waits for `100 Continue` before it sends the body.
    waits_for_continue: bool,
    /// Why the body of the request is not valid, when it is not.
    malformed: Option<String>,
}

/// The body of the request a connection is reading.
struct RequestBody<'a, S>(&'a mut Connection<S>);

impl<S: Read + Write> Read for RequestBody<'_, S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read_body(buffer)
    }
}

impl<S: Read + Write> Connection<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            incoming: Incoming::Done,
            waits_for_continue: false,
            malformed: None,
        }
    }

    /// Reads more bytes into `pending`. Returns how many; 0 is the end.
    fn fill(&mut self) -> io::Result<usize> {
        let mut chunk = [0u8; 16 * 1024];
        let count = self.stream.read(&mut chunk)?;
        self.pending.extend_from_slice(&chunk[..count]);
        Ok(count)
    }

    fn fill_or_fail(&mut self) -> io::Result<()> {
        match self.fill()? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            _ => Ok(()),
        }
    }

    /// The next request head, or `None` when the client closed the
    /// connection between requests.
    fn read_head(&mut self) -> io::Result<Option<Head>> {
        loop {
            if !self.pending.is_empty() {
                let mut headers = [httparse::EMPTY_HEADER; 128];
                let mut request = httparse::Request::new(&mut headers);
                match request.parse(&self.pending) {
                    Ok(httparse::Status::Complete(length)) => {
                        let head = Head {
                            method: request.method.unwrap_or("").to_string(),
                            target: request.path.unwrap_or("").to_string(),
                            headers: request
                                .headers
                                .iter()
                                .map(|header| {
                                    let value = String::from_utf8_lossy(header.value);
                                    (header.name.to_string(), value.into_owned())
                                })
                                .collect(),
                            keep_alive: request.version == Some(1),
                            old_version: request.version != Some(1),
                        };
                        self.pending.drain(..length);
                        let keep_alive = head.keep_alive && !head.has_token("connection", "close");
                        return Ok(Some(Head { keep_alive, ..head }));
                    }
                    Ok(httparse::Status::Partial) if self.pending.len() > MAX_HEAD => {
                        return Err(malformed("the request line and headers are too long"));
                    }
                    Ok(httparse::Status::Partial) => {}
                    Err(error) => return Err(malformed(format!("not an HTTP request: {error}"))),
                }
            }
            if self.fill()? == 0 {
                return match self.pending.is_empty() {
                    true => Ok(None),
                    false => Err(io::ErrorKind::UnexpectedEof.into()),
                };
            }
        }
    }

    /// Like [`Self::read_head`], and tells the client when what it sent is
    /// not a request.
    fn read_head_or_refuse(&mut self) -> io::Result<Option<Head>> {
        match self.read_head() {
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                self.refuse(400, &error.to_string())?;
                Ok(None)
            }
            other => other,
        }
    }

    fn take(&mut self, count: usize) -> io::Result<Vec<u8>> {
        while self.pending.len() < count {
            self.fill_or_fail()?;
        }
        Ok(self.pending.drain(..count).collect())
    }

    /// One line without its line end.
    fn read_line(&mut self) -> io::Result<String> {
        loop {
            if let Some(end) = self.pending.windows(2).position(|pair| pair == b"\r\n") {
                let line = self.take(end + 2)?;
                return Ok(String::from_utf8_lossy(&line[..end]).into_owned());
            }
            if self.pending.len() > MAX_HEAD {
                return Err(malformed("a line of the request body is too long"));
            }
            self.fill_or_fail()?;
        }
    }

    /// Gets ready to read the body that belongs to `head`, and returns its
    /// length when the request says it. A request whose length could be
    /// read in two ways is refused: the proxy and the server must never see
    /// two different requests.
    fn expect_body(&mut self, head: &Head) -> Result<Option<u64>, String> {
        let lengths: Vec<&str> = head.values("content-length").collect();
        let encodings: Vec<&str> = head.values("transfer-encoding").collect();
        let (incoming, length) = match (lengths.as_slice(), encodings.as_slice()) {
            ([], []) => (Incoming::Done, Some(0)),
            ([length], []) => match length.trim().parse::<u64>() {
                Ok(0) => (Incoming::Done, Some(0)),
                Ok(length) => (Incoming::Length(length), Some(length)),
                Err(_) => return Err("Content-Length is not a number".into()),
            },
            ([], [encoding]) if encoding.trim().eq_ignore_ascii_case("chunked") => {
                (Incoming::ChunkSize, None)
            }
            _ => return Err("the length of the request body is not clear".into()),
        };
        self.incoming = incoming;
        self.waits_for_continue =
            incoming != Incoming::Done && head.has_token("expect", "100-continue");
        self.malformed = None;
        Ok(length)
    }

    /// Reads the next bytes of the request body. 0 is its end.
    fn read_body(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let result = self.read_body_step(buffer);
        if let Err(error) = &result {
            if error.kind() == io::ErrorKind::InvalidData {
                self.malformed = Some(error.to_string());
            }
            self.incoming = Incoming::Broken;
        }
        result
    }

    /// Reads what is left of the request body and drops it, when the client
    /// is already sending it and it is short.
    fn drop_short_body(&mut self) {
        if self.waits_for_continue || matches!(self.incoming, Incoming::Broken) {
            return;
        }
        let mut dropped = [0u8; 8 * 1024];
        let mut room = DROPPED_BODY;
        while self.incoming != Incoming::Done && room > 0 {
            let most = room.min(dropped.len());
            match self.read_body(&mut dropped[..most]) {
                Ok(0) | Err(_) => return,
                Ok(count) => room -= count,
            }
        }
    }

    fn read_body_step(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            match self.incoming {
                Incoming::Done => return Ok(0),
                Incoming::Broken => {
                    return Err(io::Error::other("the request body could not be read"));
                }
                _ => {}
            }
            // The client is told to send the body only now, when a handler
            // has accepted the request and asks for it.
            if std::mem::take(&mut self.waits_for_continue) {
                self.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            }
            match self.incoming {
                Incoming::Length(left) | Incoming::Chunk(left) => {
                    let most = usize::try_from(left).unwrap_or(usize::MAX);
                    let most = most.min(buffer.len());
                    let count = Read::read(self, &mut buffer[..most])?;
                    if count == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    let left = left - count as u64;
                    self.incoming = match (self.incoming, left) {
                        (Incoming::Length(_), 0) => Incoming::Done,
                        (Incoming::Length(_), left) => Incoming::Length(left),
                        (_, 0) => Incoming::ChunkEnd,
                        (_, left) => Incoming::Chunk(left),
                    };
                    return Ok(count);
                }
                Incoming::ChunkEnd => {
                    if !self.read_line()?.is_empty() {
                        return Err(malformed("a chunk does not end where its size says"));
                    }
                    self.incoming = Incoming::ChunkSize;
                }
                Incoming::ChunkSize => {
                    let line = self.read_line()?;
                    let size = line.split(';').next().unwrap_or("").trim();
                    let size = u64::from_str_radix(size, 16)
                        .map_err(|_| malformed("a chunk size is not a number"))?;
                    if size > 0 {
                        self.incoming = Incoming::Chunk(size);
                    } else {
                        // Trailers, up to the empty line that ends the body.
                        while !self.read_line()?.is_empty() {}
                        self.incoming = Incoming::Done;
                    }
                }
                Incoming::Done | Incoming::Broken => unreachable!("handled above"),
            }
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.stream.write_all(bytes)?;
        self.stream.flush()
    }

    /// Sends an error of the proxy's own and ends the connection.
    fn refuse(&mut self, status: u16, why: &str) -> io::Result<()> {
        self.send(plain_text(status, why), false, false, true)
            .map(|_| ())
    }

    /// Sends `response`, its body piece by piece as it comes. `to_head`
    /// says the request was a `HEAD`; `chunks` says the client can take a
    /// body sent in chunks. Returns whether the connection can carry
    /// another request.
    ///
    /// An error while the body is on its way cannot be told to the client
    /// in words any more, because the status is already sent. The caller
    /// then closes the connection, and the client sees a response that
    /// stops before its end.
    fn send(
        &mut self,
        mut response: Response,
        keep_alive: bool,
        to_head: bool,
        chunks: bool,
    ) -> io::Result<bool> {
        // These answers have no body, and for them the length the server
        // gave is passed on as it is.
        let bodiless = to_head || response.status < 200 || matches!(response.status, 204 | 304);
        let length = response.body.length();
        // Without a length and without chunks, only the end of the
        // connection can show where the body ends.
        let keep_alive = keep_alive && (bodiless || length.is_some() || chunks);
        let in_chunks = !bodiless && length.is_none() && chunks;

        let reason = ureq::http::StatusCode::from_u16(response.status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or("Unknown");
        let mut out = Vec::with_capacity(1024);
        write!(out, "HTTP/1.1 {} {reason}\r\n", response.status)?;
        for (name, value) in &response.headers {
            let lower = name.to_ascii_lowercase();
            let framing = matches!(
                lower.as_str(),
                "connection" | "keep-alive" | "transfer-encoding"
            ) || (lower == "content-length" && !bodiless);
            let unsafe_text = |text: &str| text.contains(['\r', '\n']);
            if !framing && !name.is_empty() && !unsafe_text(name) && !unsafe_text(value) {
                write!(out, "{name}: {value}\r\n")?;
            }
        }
        match length {
            _ if bodiless => {}
            Some(length) => write!(out, "Content-Length: {length}\r\n")?,
            None if in_chunks => out.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
            None => {}
        }
        if !keep_alive {
            out.extend_from_slice(b"Connection: close\r\n");
        }
        out.extend_from_slice(b"\r\n");
        self.write_all(&out)?;
        if bodiless {
            return Ok(keep_alive);
        }

        let mut piece = vec![0u8; STEP];
        let mut left = length;
        loop {
            let most = left.map_or(STEP, |left| left.min(STEP as u64) as usize);
            let count = match most {
                0 => 0,
                most => response.body.read(&mut piece[..most])?,
            };
            if count == 0 {
                break;
            }
            if in_chunks {
                write!(self.stream, "{count:x}\r\n")?;
                self.stream.write_all(&piece[..count])?;
                self.stream.write_all(b"\r\n")?;
            } else {
                self.stream.write_all(&piece[..count])?;
            }
            // Each piece goes out at once, so that a response which comes
            // slowly is seen as it comes.
            self.stream.flush()?;
            left = left.map(|left| left - count as u64);
        }
        if left.is_some_and(|left| left > 0) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the response ended before the length it gave",
            ));
        }
        if in_chunks {
            self.write_all(b"0\r\n\r\n")?;
        }
        Ok(keep_alive)
    }
}

/// So that a TLS session can run on a connection whose first bytes were
/// already read.
impl<S: Read> Read for Connection<S> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            return self.stream.read(buffer);
        }
        let count = buffer.len().min(self.pending.len());
        buffer[..count].copy_from_slice(&self.pending[..count]);
        self.pending.drain(..count);
        Ok(count)
    }
}

impl<S: Write> Write for Connection<S> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.stream.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use crate::handlers::net::ClaudeInference;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};

    use super::*;

    fn offline_proxy() -> LoopbackProxy {
        Proxy::start_loopback(vec![Arc::new(ClaudeInference::check())]).unwrap()
    }

    fn basic(proxy: &LoopbackProxy) -> String {
        let url = proxy.proxy_url().strip_prefix("http://").unwrap();
        let (pair, address) = url.split_once('@').unwrap();
        assert_eq!(address, format!("127.0.0.1:{}", proxy.port()));
        format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode(pair))
    }

    fn open(proxy: &LoopbackProxy, request: &str, authorization: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy.port())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        write!(stream, "{request} HTTP/1.1\r\n{authorization}\r\n").unwrap();
        let mut head = String::new();
        let mut reader = BufReader::new(&stream);
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        (stream, head)
    }

    #[test]
    fn loopback_requires_one_run_specific_credential_before_consulting_destinations() {
        let first = offline_proxy();
        let proxy = offline_proxy();
        let auth = basic(&proxy);
        let connect = "CONNECT api.anthropic.com:443";
        for invalid in [
            String::new(),
            "Authorization: Basic invalid\r\n".into(),
            "Proxy-Authorization: Basic invalid\r\n".into(),
            basic(&first),
            format!("{auth}{auth}"),
            auth.replace("Basic ", "Bearer "),
        ] {
            let (_, head) = open(&proxy, connect, &invalid);
            assert!(head.starts_with("HTTP/1.1 407 "));
            assert!(head.contains("Proxy-Authenticate: Basic "));
            assert!(!head.contains(&auth));
        }
        for request in [
            "CONNECT example.invalid:443",
            "GET http://api.anthropic.com/v1/messages",
        ] {
            assert!(open(&proxy, request, &auth).1.starts_with("HTTP/1.1 403 "));
        }
    }

    #[test]
    fn loopback_serves_messages_through_the_same_tls_policy_and_closes_on_drop() {
        let proxy = offline_proxy();
        assert_eq!(proxy.address.ip(), Ipv4Addr::LOCALHOST);
        let address = proxy.address;
        let (stream, head) = open(&proxy, "CONNECT api.anthropic.com:443", &basic(&proxy));
        assert!(head.starts_with("HTTP/1.1 200 "));
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(proxy.authority_pem().as_bytes()).unwrap())
            .unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let session = rustls::ClientConnection::new(
            Arc::new(config),
            ServerName::try_from("api.anthropic.com").unwrap(),
        )
        .unwrap();
        let mut tls = StreamOwned::new(session, stream);
        let prompt = r#"{"model":"offline","messages":[{"role":"user","content":"hello"}]}"#;
        write!(tls, "POST /v1/messages HTTP/1.1\r\nHost: api.anthropic.com\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{prompt}", prompt.len()).unwrap();
        tls.flush().unwrap();
        let mut bytes = Vec::new();
        // Closing the underlying TCP stream may omit TLS close_notify.
        let mut reader = BufReader::new(tls);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0);
        }
        assert!(head.starts_with("HTTP/1.1 200 "));
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap()
            .parse()
            .unwrap();
        reader
            .by_ref()
            .take(length as u64)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains("capos-inference-ok")
        );
        let mut idle = TcpStream::connect(address).unwrap();
        idle.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        drop(proxy);
        assert!(TcpStream::connect(address).is_err());
        match idle.read(&mut [0u8; 1]) {
            Ok(0) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) => {}
            result => panic!("idle loopback worker still active after drop: {result:?}"),
        }
    }

    #[test]
    fn a_tunnel_names_an_https_origin() {
        let origin = |target: &str| tunnel_origin(target).map(|(origin, _)| origin);
        assert_eq!(origin("Host.Example:443").unwrap(), "https://host.example");
        assert_eq!(
            origin("host.example:8443").unwrap(),
            "https://host.example:8443"
        );
        assert_eq!(
            tunnel_origin("[::1]:443").unwrap(),
            ("https://[::1]".to_string(), "::1".to_string())
        );
        for target in [
            "host.example",
            "host.example:x",
            "user@host:443",
            "a/b:443",
            ":443",
        ] {
            assert!(tunnel_origin(target).is_err(), "{target}");
        }
    }

    #[test]
    fn a_plain_request_must_name_its_whole_url() {
        assert_eq!(
            split_absolute("http://Host.Example:80/a/b?c=1").unwrap(),
            ("http://host.example".to_string(), "/a/b?c=1".to_string())
        );
        assert_eq!(
            split_absolute("HTTP://host.example:8080").unwrap(),
            ("http://host.example:8080".to_string(), "/".to_string())
        );
        for target in [
            "/a/b",
            "https://host.example/",
            "http://user@host/",
            "http:///a",
            "*",
        ] {
            assert!(split_absolute(target).is_err(), "{target}");
        }
    }
}
