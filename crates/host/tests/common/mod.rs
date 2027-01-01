//! Helpers shared by the integration tests.
#![allow(dead_code)] // Each test file uses a different part of this module.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use wasmtime::Engine;
use wasmtime::component::Component;

use capos::handlers::Destination;
use capos::handlers::net::{HttpDestination, Scope};
use capos::runtime;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| runtime::engine().unwrap())
}

/// Builds both guests once and returns the bytes of the component `name`.
///
/// The guests get their own target directory so that this build does not
/// wait on the lock of the `cargo test` that is running it.
fn guest_bytes(name: &str) -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let directory = BUILT.get_or_init(|| {
        let target = workspace_root()
            .join(std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()))
            .join("guest-build");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let status = Command::new(cargo)
            .current_dir(workspace_root())
            .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
            .args(["-p", "capos-guest-probe", "-p", "capos-guest-reader"])
            .arg("--target-dir")
            .arg(&target)
            .status()
            .expect("cargo must be runnable");
        assert!(status.success(), "building the guests failed");
        target.join("wasm32-unknown-unknown/release")
    });
    let module = std::fs::read(directory.join(format!("capos_guest_{name}.wasm"))).unwrap();
    wit_component::ComponentEncoder::default()
        .module(&module)
        .unwrap()
        .validate(true)
        .encode()
        .unwrap()
}

pub fn guest(name: &str) -> Component {
    Component::new(engine(), guest_bytes(name)).unwrap()
}

/// One request an [`Upstream`] received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(given, _)| given.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Deterministic, dependency-free tarball for the local npm registry.
pub fn npm_package() -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let manifest = br#"{"name":"fixture","version":"1.0.0","scripts":{"install":"test -z \"$HTTPS_PROXY\" && touch offline-install"}}"#;
    let mut header = tar::Header::new_ustar();
    header.set_size(manifest.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive
        .append_data(&mut header, "package/package.json", &manifest[..])
        .unwrap();
    archive.into_inner().unwrap()
}

/// A local server that stands for a site on the internet. It records every
/// request and answers `METHOD PATH`, followed by the request body when
/// there is a short one, or by its size when it is long. Some paths answer
/// in their own way:
///
/// - `/pkg/redirect` redirects to `/secret`,
/// - `/echo-headers` answers with the headers of the request,
/// - `/late-echo` does the same after 1 MiB of other text,
/// - `/stream/N` answers with N MiB and says the length first,
/// - `/chunks/N` answers with N MiB in chunks, without a length,
/// - `/slow` answers `first`, waits for [`Upstream::release`], then
///   answers `second`.
pub struct Upstream {
    /// `http://127.0.0.1:PORT` or `https://localhost:PORT`.
    pub origin: String,
    /// For an HTTPS upstream, the private authority that signed its
    /// certificate. No public authority did.
    pub authority_pem: Option<String>,
    seen: Arc<Mutex<Vec<Seen>>>,
    gate: Arc<Gate>,
}

/// Closed until a test opens it.
#[derive(Default)]
struct Gate(Mutex<bool>, Condvar);

impl Gate {
    fn wait(&self) {
        let open = self.0.lock().unwrap();
        let _ = self
            .1
            .wait_timeout_while(open, Duration::from_secs(30), |open| !*open)
            .unwrap();
    }
}

/// 1 MiB of bytes that do not repeat at any shorter distance that matters
/// here, so that a piece that is lost, doubled or moved shows.
pub fn block() -> &'static [u8] {
    static BLOCK: OnceLock<Vec<u8>> = OnceLock::new();
    BLOCK.get_or_init(|| {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        (0..1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect()
    })
}

/// What `/stream/N` and `/chunks/N` answer with.
pub fn megabytes(count: usize) -> Vec<u8> {
    block().repeat(count)
}

impl Upstream {
    pub fn http() -> Self {
        Self::start(false, BTreeMap::new())
    }

    pub fn https() -> Self {
        Self::https_files(BTreeMap::new())
    }

    /// Serve fixed test files alongside the usual endpoints.
    pub fn https_files(files: BTreeMap<String, Vec<u8>>) -> Self {
        Self::start(true, files)
    }

    fn start(tls: bool, files: BTreeMap<String, Vec<u8>>) -> Self {
        let files = Arc::new(files);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let gate = Arc::new(Gate::default());
        let waiting = gate.clone();

        let (origin, authority_pem, config) = if tls {
            let (pem, config) = tls_for_localhost();
            (format!("https://localhost:{port}"), Some(pem), Some(config))
        } else {
            (format!("http://127.0.0.1:{port}"), None, None)
        };

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let log = log.clone();
                let gate = waiting.clone();
                let files = files.clone();
                let config = config.clone();
                std::thread::spawn(move || {
                    let _ = match config {
                        Some(config) => {
                            let Ok(session) = rustls::ServerConnection::new(config) else {
                                return;
                            };
                            answer(
                                rustls::StreamOwned::new(session, stream),
                                &log,
                                &gate,
                                &files,
                            )
                        }
                        None => answer(stream, &log, &gate, &files),
                    };
                });
            }
        });
        Upstream {
            origin,
            authority_pem,
            seen,
            gate,
        }
    }

    /// Lets `/slow` send the rest of its answer.
    pub fn release(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }

    /// A handler for this server that trusts this server's certificate.
    pub fn destination(&self, prefix: &str, methods: &[&str]) -> Arc<dyn Destination> {
        let scope = Scope::new(&format!("{}{prefix}", self.origin), methods).unwrap();
        match &self.authority_pem {
            Some(pem) => Arc::new(HttpDestination::trusting(scope, pem.as_bytes()).unwrap()),
            None => Arc::new(HttpDestination::new(scope)),
        }
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// Every request received, as `METHOD PATH`.
    pub fn seen(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|seen| format!("{} {}", seen.method, seen.path))
            .collect()
    }
}

/// A new certificate authority and a TLS configuration for `localhost`
/// signed by it.
fn tls_for_localhost() -> (String, Arc<rustls::ServerConfig>) {
    let authority_key = KeyPair::generate().unwrap();
    let mut authority = CertificateParams::default();
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let authority_pem = authority.self_signed(&authority_key).unwrap().pem();
    let issuer = Issuer::new(authority, authority_key);

    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.der().clone()], key)
        .unwrap();
    (authority_pem, Arc::new(config))
}

/// A stream with the bytes read from it and not yet used. It reads HTTP
/// messages piece by piece, for the test server and for tests that play a
/// client.
pub struct Wire<S> {
    pub stream: S,
    pub buffer: Vec<u8>,
}

impl<S: Read> Wire<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            buffer: Vec::new(),
        }
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut piece = [0u8; 64 * 1024];
        match self.stream.read(&mut piece)? {
            0 => Err(io::ErrorKind::UnexpectedEof.into()),
            count => {
                self.buffer.extend_from_slice(&piece[..count]);
                Ok(())
            }
        }
    }

    /// The next `count` bytes.
    pub fn take(&mut self, count: usize) -> io::Result<Vec<u8>> {
        while self.buffer.len() < count {
            self.fill()?;
        }
        Ok(self.buffer.drain(..count).collect())
    }

    /// Everything up to and with the next `end`.
    fn through(&mut self, end: &[u8]) -> io::Result<Vec<u8>> {
        loop {
            if let Some(at) = self.buffer.windows(end.len()).position(|w| w == end) {
                return self.take(at + end.len());
            }
            self.fill()?;
        }
    }

    /// A request line or status line with its headers, in lower case.
    pub fn head(&mut self) -> io::Result<Vec<u8>> {
        self.through(b"\r\n\r\n")
    }

    fn line(&mut self) -> io::Result<String> {
        let line = self.through(b"\r\n")?;
        Ok(String::from_utf8_lossy(&line[..line.len() - 2]).into_owned())
    }

    /// The next chunk of a body sent in chunks, or `None` at its end.
    pub fn chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        let line = self.line()?;
        let size = line.split(';').next().unwrap().trim();
        let size = usize::from_str_radix(size, 16).map_err(io::Error::other)?;
        if size == 0 {
            while !self.line()?.is_empty() {}
            return Ok(None);
        }
        let chunk = self.take(size)?;
        self.take(2)?;
        Ok(Some(chunk))
    }

    /// A whole body sent in chunks.
    pub fn chunks(&mut self) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        while let Some(chunk) = self.chunk()? {
            body.extend(chunk);
        }
        Ok(body)
    }
}

/// Reads one request from `stream`, records it and answers it.
fn answer<S: Read + Write>(
    stream: S,
    log: &Mutex<Vec<Seen>>,
    gate: &Gate,
    files: &BTreeMap<String, Vec<u8>>,
) -> io::Result<()> {
    let mut wire = Wire::new(stream);
    let head = wire.head()?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&head).map_err(io::Error::other)?;
    let mut seen = Seen {
        method: request.method.unwrap().to_string(),
        path: request.path.unwrap().to_string(),
        headers: request
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_string(),
                    String::from_utf8_lossy(h.value).into_owned(),
                )
            })
            .collect(),
        body: Vec::new(),
    };
    seen.body = match seen.header("transfer-encoding") {
        Some(_) => wire.chunks()?,
        None => {
            let length = seen.header("content-length");
            wire.take(length.map_or(0, |value| value.trim().parse().unwrap()))?
        }
    };
    log.lock().unwrap().push(seen.clone());

    let mut stream = wire.stream;
    let headers_as_text = || {
        let lines: Vec<String> = seen
            .headers
            .iter()
            .map(|(name, value)| format!("\n{name}: {value}"))
            .collect();
        lines.concat()
    };
    let count = |prefix: &str| -> Option<usize> { seen.path.strip_prefix(prefix)?.parse().ok() };
    let ok = "HTTP/1.1 200 OK\r\nX-Upstream: yes\r\nConnection: close\r\n";

    if let Some(data) = files.get(&seen.path) {
        let kind = if seen.path.ends_with('/') {
            "text/html"
        } else {
            "application/octet-stream"
        };
        write!(
            stream,
            "{ok}Content-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
            data.len()
        )?;
        stream.write_all(data)?;
    } else if matches!(
        seen.path.as_str(),
        "/pkg/fixture.tgz" | "/pkg/corrupt.tgz" | "/pkg/paused.tgz"
    ) {
        if seen.path == "/pkg/paused.tgz" {
            gate.wait();
        }
        let mut bytes = npm_package();
        if seen.path == "/pkg/corrupt.tgz" {
            bytes.extend_from_slice(&[0; 512]);
        }
        write!(
            stream,
            "{ok}Content-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )?;
        stream.write_all(&bytes)?;
    } else if seen.path == "/pkg/download.tgz" {
        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /pkg/fixture.tgz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    } else if seen.path == "/pkg/redirect" {
        stream.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: /secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?;
    } else if let Some(count) = count("/stream/") {
        write!(
            stream,
            "{ok}Content-Length: {}\r\n\r\n",
            count * block().len()
        )?;
        for _ in 0..count {
            stream.write_all(block())?;
        }
    } else if let Some(count) = count("/chunks/") {
        write!(stream, "{ok}Transfer-Encoding: chunked\r\n\r\n")?;
        for _ in 0..count {
            write!(stream, "{:x}\r\n", block().len())?;
            stream.write_all(block())?;
            stream.write_all(b"\r\n")?;
        }
        stream.write_all(b"0\r\n\r\n")?;
    } else if seen.path == "/slow" {
        write!(
            stream,
            "{ok}Transfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n"
        )?;
        stream.flush()?;
        gate.wait();
        stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n")?;
    } else {
        let mut text = format!("{} {}", seen.method, seen.path);
        match seen.path.as_str() {
            "/echo-headers" => text.push_str(&headers_as_text()),
            "/late-echo" => {
                text.push_str(&"-".repeat(block().len()));
                text.push_str(&headers_as_text());
            }
            _ => {}
        }
        if seen.body.len() > 256 {
            text.push_str(&format!(" {} bytes", seen.body.len()));
        } else if !seen.body.is_empty() {
            text.push(' ');
            text.push_str(&String::from_utf8_lossy(&seen.body));
        }
        let body = if seen.method == "HEAD" { "" } else { &text };
        write!(stream, "{ok}Content-Length: {}\r\n\r\n{body}", text.len())?;
    }
    stream.flush()
}
