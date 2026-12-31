//! Tests of the proxy that stands between an opaque program and the
//! destination handlers. The tests play the program: they speak HTTP to the
//! proxy's socket by hand.
#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};

use capos::handlers::Destination;
use capos::handlers::credential::{Credential, Credentialed, Secret};
use capos::handlers::hold::{Decision, Held, Outbox, Pending};
use capos::handlers::net::{HttpDestination, Scope};
use capos::handlers::proxy::Proxy;

mod common;
use common::{Upstream, Wire, megabytes};

struct Reply {
    status: u16,
    /// The header lines as sent, in lower case.
    head: String,
    bytes: Vec<u8>,
    /// The body as text, when it is short enough to print.
    body: String,
}

/// Sends `request` and reads one response.
fn ask<S: Read + Write>(stream: &mut S, request: &str) -> Reply {
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    // The answer to HEAD says how long the body would be, and has none.
    read_reply(stream, !request.starts_with("HEAD "))
}

fn read_reply<S: Read>(stream: &mut S, with_body: bool) -> Reply {
    let mut wire = Wire::new(stream);
    let head = wire.head().expect("the proxy closed before it answered");
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map(|value| value.trim().parse::<usize>().unwrap());
    let bytes = match length {
        _ if !with_body => Vec::new(),
        Some(length) => wire.take(length).expect("the proxy closed inside a body"),
        None if head.contains("transfer-encoding: chunked") => {
            wire.chunks().expect("the proxy closed inside a body")
        }
        None => Vec::new(),
    };
    let body = match bytes.len() {
        0..=65536 => String::from_utf8_lossy(&bytes).into_owned(),
        _ => String::new(),
    };
    Reply {
        status,
        head,
        bytes,
        body,
    }
}

fn proxy(destinations: Vec<Arc<dyn Destination>>) -> (tempfile::TempDir, Proxy) {
    let directory = tempfile::tempdir().unwrap();
    let proxy = Proxy::start(directory.path(), destinations).unwrap();
    (directory, proxy)
}

fn connect(proxy: &Proxy) -> UnixStream {
    UnixStream::connect(proxy.socket()).unwrap()
}

/// Opens a tunnel to `authority` and starts TLS in it, trusting only the
/// authority in `trusted_pem`.
fn tunnel(
    proxy: &Proxy,
    authority: &str,
    trusted_pem: &str,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, UnixStream>, String> {
    let mut stream = connect(proxy);
    let reply = ask(
        &mut stream,
        &format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n"),
    );
    if reply.status != 200 {
        return Err(format!("{} {}", reply.status, reply.body.trim()));
    }
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(trusted_pem.as_bytes()).unwrap())
        .unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let host = authority.rsplit_once(':').unwrap().0.to_string();
    let mut session =
        rustls::ClientConnection::new(Arc::new(config), ServerName::try_from(host).unwrap())
            .unwrap();
    while session.is_handshaking() {
        session
            .complete_io(&mut stream)
            .map_err(|e| format!("handshake: {e}"))?;
    }
    Ok(rustls::StreamOwned::new(session, stream))
}

fn authority_of(origin: &str) -> &str {
    origin.split_once("://").unwrap().1
}

#[test]
fn a_plain_request_goes_to_the_handler_with_its_headers_and_body() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![upstream.destination("/pkg", &["GET", "POST"])]);
    let mut stream = connect(&proxy);

    // `Host` names another site. The handler decides where a request goes,
    // so the server must see its own name.
    let reply = ask(
        &mut stream,
        &format!(
            "POST {}/pkg/a?x=1 HTTP/1.1\r\nHost: other.example\r\nX-Token: abc\r\n\
             Content-Length: 5\r\n\r\nhello",
            upstream.origin
        ),
    );
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, "POST /pkg/a?x=1 hello");
    assert!(reply.head.contains("x-upstream: yes"), "{}", reply.head);

    // The same connection carries the next request, with a chunked body.
    let reply = ask(
        &mut stream,
        &format!(
            "POST {}/pkg/b HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
             3\r\nabc\r\n2;note=1\r\nde\r\n0\r\n\r\n",
            upstream.origin
        ),
    );
    assert_eq!(reply.body, "POST /pkg/b abcde");

    let requests = upstream.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("x-token"), Some("abc"));
    assert_eq!(
        requests[0].header("host"),
        Some(authority_of(&upstream.origin))
    );
}

#[test]
fn what_the_handlers_do_not_permit_never_reaches_the_server() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![upstream.destination("/pkg", &["GET"])]);
    let origin = &upstream.origin;

    let refused = [
        format!("GET {origin}/secret HTTP/1.1\r\n\r\n"),
        format!("DELETE {origin}/pkg/a HTTP/1.1\r\n\r\n"),
        format!("GET {origin}/pkg/../secret HTTP/1.1\r\n\r\n"),
        format!("GET {origin}/pkg/%2e%2e/secret HTTP/1.1\r\n\r\n"),
        "GET http://other.example/pkg/a HTTP/1.1\r\n\r\n".to_string(),
    ];
    for request in &refused {
        let reply = ask(&mut connect(&proxy), request);
        assert_eq!(reply.status, 403, "{request}");
        assert!(reply.body.starts_with("capOS: denied"), "{}", reply.body);
    }

    let malformed = [
        // Not a full URL: there is no origin to choose a handler by.
        "GET /pkg/a HTTP/1.1\r\nHost: other.example\r\n\r\n".to_string(),
        // Two ways to read where the body ends.
        format!(
            "POST {origin}/pkg/a HTTP/1.1\r\nContent-Length: 4\r\n\
             Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        ),
        format!("POST {origin}/pkg/a HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab"),
    ];
    for request in &malformed {
        let reply = ask(&mut connect(&proxy), request);
        assert_eq!(reply.status, 400, "{request}");
    }

    assert_eq!(upstream.seen(), Vec::<String>::new());
    let reply = ask(
        &mut connect(&proxy),
        &format!("GET {origin}/pkg/a HTTP/1.1\r\n\r\n"),
    );
    assert_eq!((reply.status, reply.body.as_str()), (200, "GET /pkg/a"));
}

#[test]
fn tls_is_opened_at_the_proxy_so_each_request_inside_is_checked() {
    let upstream = Upstream::https();
    let (_directory, proxy) = proxy(vec![upstream.destination("/pkg", &["GET", "HEAD"])]);
    let authority = authority_of(&upstream.origin);

    // The program trusts the proxy's authority and nothing else. That the
    // handshake succeeds shows the proxy presented a certificate for the
    // host the program asked for.
    let mut tls = tunnel(&proxy, authority, proxy.authority_pem()).unwrap();

    let reply = ask(&mut tls, "GET /pkg/a HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!((reply.status, reply.body.as_str()), (200, "GET /pkg/a"));
    let reply = ask(&mut tls, "GET /secret HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(reply.status, 403);
    let reply = ask(
        &mut tls,
        "POST /pkg/a HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nhi",
    );
    assert_eq!(reply.status, 403);
    let reply = ask(&mut tls, "HEAD /pkg/b HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!((reply.status, reply.body.as_str()), (200, ""));
    assert!(reply.head.contains("content-length: 11"), "{}", reply.head);
    // A redirect is given back, not followed.
    let reply = ask(
        &mut tls,
        "GET /pkg/redirect HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(reply.status, 302);

    assert_eq!(
        upstream.seen(),
        ["GET /pkg/a", "HEAD /pkg/b", "GET /pkg/redirect"]
    );
}

#[test]
fn app_https_restricted_handler_filters_requests_before_the_upstream() {
    let registry = Upstream::https();
    let other = Upstream::https();
    let catalog = registry.destination("/pkg", &["GET", "HEAD"]);
    let lookup = catalog.restrict(&["GET".into()], "/pkg/public").unwrap();
    let (_dir, server) = proxy(vec![lookup]);
    let pem = server.authority_pem();
    assert!(
        tunnel(&server, authority_of(&other.origin), pem)
            .unwrap_err()
            .starts_with("403")
    );
    let mut tls = tunnel(&server, authority_of(&registry.origin), pem).unwrap();
    for (method, path, status) in [
        ("GET", "/pkg/public", 200),
        ("GET", "/pkg/public/sub", 200),
        ("HEAD", "/pkg/public", 403),
        ("POST", "/pkg/public", 403),
        ("GET", "/pkg/publicity", 403),
        ("GET", "/pkg/redirect", 403),
    ] {
        let reply = ask(
            &mut tls,
            &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"),
        );
        assert_eq!(reply.status, status, "{method} {path}");
    }
    assert_eq!(registry.seen(), ["GET /pkg/public", "GET /pkg/public/sub"]);
    assert!(other.seen().is_empty());

    let lookup = catalog.restrict(&["GET".into()], "/pkg").unwrap();
    let (_dir, server) = proxy(vec![lookup]);
    let mut tls = tunnel(
        &server,
        authority_of(&registry.origin),
        server.authority_pem(),
    )
    .unwrap();
    let redirect = ask(
        &mut tls,
        "GET /pkg/redirect HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(redirect.status, 302);
    assert!(redirect.head.contains("location: /secret"));
    assert_eq!(
        ask(&mut tls, "GET /secret HTTP/1.1\r\nHost: localhost\r\n\r\n").status,
        403
    );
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
fn a_tunnel_opens_only_to_an_origin_that_was_granted() {
    let web = Upstream::http();
    let secure = Upstream::https();
    let (_directory, proxy) = proxy(vec![
        web.destination("/", &["GET"]),
        secure.destination("/", &["GET"]),
    ]);
    let pem = proxy.authority_pem();

    assert!(tunnel(&proxy, authority_of(&secure.origin), pem).is_ok());
    for authority in [
        "other.example:443",
        // Granted for http only: a tunnel would be a different origin.
        authority_of(&web.origin),
        // The right host on another port.
        "localhost:443",
    ] {
        let refused = tunnel(&proxy, authority, pem).unwrap_err();
        assert!(refused.starts_with("403 capOS: denied"), "{refused}");
    }
}

#[test]
fn the_handler_still_checks_the_real_certificate_of_the_server() {
    let upstream = Upstream::https();
    // A handler with the usual public authorities. No public authority
    // signed the certificate of the local server.
    let scope = Scope::new(&upstream.origin, &["GET"]).unwrap();
    let (_directory, proxy) = proxy(vec![Arc::new(HttpDestination::new(scope))]);

    let mut tls = tunnel(
        &proxy,
        authority_of(&upstream.origin),
        proxy.authority_pem(),
    )
    .unwrap();
    let reply = ask(&mut tls, "GET /pkg/a HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(reply.status, 502, "{}", reply.body);
    assert!(upstream.seen().is_empty());
}

#[test]
fn the_program_cannot_use_the_real_certificate_of_the_server() {
    let upstream = Upstream::https();
    let (_directory, proxy) = proxy(vec![upstream.destination("/", &["GET"])]);
    // A program that trusts the server's own authority, and not the
    // proxy's, finds out that somebody else answered.
    let outcome = tunnel(
        &proxy,
        authority_of(&upstream.origin),
        upstream.authority_pem.as_deref().unwrap(),
    );
    assert!(outcome.unwrap_err().starts_with("handshake"));
}

#[test]
fn two_handlers_for_one_origin_each_serve_their_own_part() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![
        upstream.destination("/read", &["GET"]),
        upstream.destination("/write", &["POST"]),
    ]);
    let origin = &upstream.origin;
    let status = |request: String| ask(&mut connect(&proxy), &request).status;

    assert_eq!(status(format!("GET {origin}/read/a HTTP/1.1\r\n\r\n")), 200);
    assert_eq!(
        status(format!(
            "POST {origin}/write/a HTTP/1.1\r\nContent-Length: 1\r\n\r\nx"
        )),
        200
    );
    assert_eq!(
        status(format!("GET {origin}/write/a HTTP/1.1\r\n\r\n")),
        403
    );
    assert_eq!(
        status(format!(
            "POST {origin}/read/a HTTP/1.1\r\nContent-Length: 1\r\n\r\nx"
        )),
        403
    );
    assert_eq!(upstream.seen(), ["GET /read/a", "POST /write/a"]);
}

#[test]
fn a_held_handler_is_asked_about_each_request_it_could_send() {
    let upstream = Upstream::http();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = asked.clone();
    let approver = Arc::new(move |pending: &Pending| {
        log.lock().unwrap().push(pending.detail.clone());
        match pending.detail.contains("/pkg/ok") {
            true => Decision::Allow,
            false => Decision::Reject("not this one".into()),
        }
    });
    let held: Arc<dyn Destination> = Held::wrap(
        upstream.destination("/pkg", &["GET"]),
        approver,
        Outbox::default(),
    );
    let (_directory, proxy) = proxy(vec![held]);
    let origin = &upstream.origin;
    let get = |path: &str| {
        ask(
            &mut connect(&proxy),
            &format!("GET {origin}{path} HTTP/1.1\r\n\r\n"),
        )
    };

    assert_eq!(get("/pkg/ok").status, 200);
    let rejected = get("/pkg/no");
    assert_eq!(rejected.status, 403);
    assert_eq!(rejected.body, "capOS: rejected: not this one\n");
    // Outside the scope: refused, and nobody is asked.
    assert_eq!(get("/secret").status, 403);

    assert_eq!(
        *asked.lock().unwrap(),
        ["GET /pkg/ok (0 bytes)", "GET /pkg/no (0 bytes)"]
    );
    assert_eq!(upstream.seen(), ["GET /pkg/ok"]);
}

#[test]
fn a_credential_is_added_on_the_host_and_never_reaches_the_program() {
    const TOKEN: &str = "tok_51c0ffee9d";
    let upstream = Upstream::https();
    let credential = Credential::bearer(Secret::new(TOKEN).unwrap()).unwrap();
    let handler =
        Credentialed::wrap(upstream.destination("/pkg", &["GET", "POST"]), credential).unwrap();
    // The narrower handle keeps the credential.
    let narrower = handler.restrict(&["GET".into()], "/pkg/api").unwrap();
    let (_directory, proxy) = proxy(vec![narrower]);

    let mut tls = tunnel(
        &proxy,
        authority_of(&upstream.origin),
        proxy.authority_pem(),
    )
    .unwrap();
    // The program tries its own credential. Only the handler's is sent.
    let reply = ask(
        &mut tls,
        "GET /pkg/api/user HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer mine\r\n\r\n",
    );
    assert_eq!(reply.status, 200);
    assert!(!reply.head.contains("tok_") && !reply.body.contains("tok_"));
    // Outside the narrower scope the credential is not sent at all.
    let reply = ask(
        &mut tls,
        "GET /pkg/other HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(reply.status, 403);

    let requests = upstream.requests();
    assert_eq!(requests.len(), 1);
    let sent: Vec<&str> = requests[0]
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(sent, [format!("Bearer {TOKEN}")]);
}

#[test]
fn a_server_that_sends_the_credential_back_does_not_get_it_to_the_program() {
    const TOKEN: &str = "tok_7ac4d2b810";
    let upstream = Upstream::https();
    let credential = Credential::header("X-Api-Key", Secret::new(TOKEN).unwrap()).unwrap();
    let handler = Credentialed::wrap(upstream.destination("/", &["GET"]), credential).unwrap();
    let (_directory, proxy) = proxy(vec![handler]);
    let mut tls = tunnel(
        &proxy,
        authority_of(&upstream.origin),
        proxy.authority_pem(),
    )
    .unwrap();

    // `/echo-headers` answers with every header it received.
    let reply = ask(
        &mut tls,
        "GET /echo-headers HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(reply.status, 502, "{}", reply.body);
    assert!(!reply.body.contains(TOKEN), "{}", reply.body);
    assert_eq!(upstream.requests()[0].header("x-api-key"), Some(TOKEN));
}

#[test]
fn a_body_of_any_size_passes_in_both_directions() {
    let web = Upstream::http();
    let secure = Upstream::https();
    let (_directory, proxy) = proxy(vec![
        web.destination("/", &["GET", "POST"]),
        secure.destination("/", &["GET", "PUT"]),
    ]);

    // Down, with a length the server gives first. Larger than anything the
    // proxy would hold if it kept bodies in memory.
    let reply = ask(
        &mut connect(&proxy),
        &format!("GET {}/stream/80 HTTP/1.1\r\n\r\n", web.origin),
    );
    assert!(
        reply.head.contains("content-length: 83886080"),
        "{}",
        reply.head
    );
    assert!(reply.bytes == megabytes(80), "80 MiB must arrive unchanged");

    // Down inside TLS, in chunks, with no length.
    let mut tls = tunnel(&proxy, authority_of(&secure.origin), proxy.authority_pem()).unwrap();
    let reply = ask(
        &mut tls,
        "GET /chunks/70 HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(
        reply.head.contains("transfer-encoding: chunked"),
        "{}",
        reply.head
    );
    assert!(reply.bytes == megabytes(70), "70 MiB must arrive unchanged");

    // Up with a length: the server is sent the same length, not chunks.
    let upload = megabytes(20);
    let mut stream = connect(&proxy);
    let head = format!(
        "POST {}/up HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        web.origin,
        upload.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&upload).unwrap();
    let reply = read_reply(&mut stream, true);
    assert_eq!(reply.body, "POST /up 20971520 bytes");
    let received = web.requests().pop().unwrap();
    assert!(received.body == upload, "20 MiB must arrive unchanged");
    assert_eq!(received.header("content-length"), Some("20971520"));
    assert_eq!(received.header("transfer-encoding"), None);

    // Up inside TLS in chunks of uneven sizes, with no length.
    let upload = megabytes(10);
    tls.write_all(b"PUT /up HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    for (index, chunk) in upload.chunks(70_001).enumerate() {
        let size = format!("{:x};n={index}\r\n", chunk.len());
        tls.write_all(size.as_bytes()).unwrap();
        tls.write_all(chunk).unwrap();
        tls.write_all(b"\r\n").unwrap();
    }
    tls.write_all(b"0\r\n\r\n").unwrap();
    let reply = read_reply(&mut tls, true);
    assert_eq!(reply.body, "PUT /up 10485760 bytes");
    let received = secure.requests().pop().unwrap();
    assert!(received.body == upload, "10 MiB must arrive unchanged");
    assert_eq!(received.header("transfer-encoding"), Some("chunked"));
}

#[test]
fn a_response_is_passed_on_while_it_is_still_coming() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![upstream.destination("/", &["GET"])]);
    let mut stream = connect(&proxy);
    // Without this the test would wait for ever if the proxy held the
    // response back until its end.
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let request = format!("GET {}/slow HTTP/1.1\r\n\r\n", upstream.origin);
    stream.write_all(request.as_bytes()).unwrap();

    let mut wire = Wire::new(&mut stream);
    let head = String::from_utf8(wire.head().unwrap()).unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    // The server has sent only the first part and waits.
    assert_eq!(wire.chunk().unwrap().as_deref(), Some(&b"first\n"[..]));
    upstream.release();
    assert_eq!(wire.chunk().unwrap().as_deref(), Some(&b"second\n"[..]));
    assert_eq!(wire.chunk().unwrap(), None);
}

#[test]
fn the_client_is_asked_for_its_body_only_when_a_handler_takes_the_request() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![upstream.destination("/pkg", &["POST"])]);
    let head = |path: &str| {
        format!(
            "POST {}{path} HTTP/1.1\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n",
            upstream.origin
        )
    };

    // Refused: the answer comes without the body ever being asked for, and
    // the connection ends, because the client may still send the body.
    let reply = ask(&mut connect(&proxy), &head("/secret"));
    assert_eq!(reply.status, 403);
    assert!(reply.head.contains("connection: close"), "{}", reply.head);

    // Accepted: first the go-ahead, then, after the body, the answer.
    let mut stream = connect(&proxy);
    let go_ahead = ask(&mut stream, &head("/pkg/a"));
    assert_eq!(go_ahead.status, 100);
    let reply = ask(&mut stream, "hello");
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (200, "POST /pkg/a hello")
    );
    assert_eq!(upstream.seen(), ["POST /pkg/a"]);
}

#[test]
fn a_long_response_is_cut_before_a_credential_it_would_give_back() {
    const TOKEN: &str = "tok_c81e7203bb";
    let upstream = Upstream::http();
    let credential = Credential::bearer(Secret::new(TOKEN).unwrap()).unwrap();
    let handler = Credentialed::wrap(upstream.destination("/", &["GET"]), credential).unwrap();
    let (_directory, proxy) = proxy(vec![handler]);

    // `/late-echo` answers with 1 MiB of text and then the headers it got.
    // The status is long sent when the credential comes, so the proxy can
    // only stop: the client gets less than the length it was told.
    let mut stream = connect(&proxy);
    let request = format!("GET {}/late-echo HTTP/1.1\r\n\r\n", upstream.origin);
    stream.write_all(request.as_bytes()).unwrap();
    let mut received = Vec::new();
    let _ = stream.read_to_end(&mut received);

    let text = String::from_utf8_lossy(&received);
    assert!(text.starts_with("HTTP/1.1 200"));
    assert!(!text.contains(TOKEN), "the credential reached the client");
    let body = text.split_once("\r\n\r\n").unwrap().1;
    // Most of the filler arrived. The cut is at most one read before the
    // credential.
    assert!(
        (900_000..1024 * 1024 + 14).contains(&body.len()),
        "{}",
        body.len()
    );
    assert!(
        body.ends_with('-'),
        "the response must stop inside the filler"
    );
    assert_eq!(
        upstream.requests()[0].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[test]
fn an_old_client_gets_a_body_that_ends_with_the_connection() {
    let upstream = Upstream::http();
    let (_directory, proxy) = proxy(vec![upstream.destination("/", &["GET"])]);
    // HTTP/1.0 has no chunks. The server gives no length, so the only way
    // left to show the end of the body is to close the connection.
    let mut stream = connect(&proxy);
    let request = format!("GET {}/chunks/2 HTTP/1.0\r\n\r\n", upstream.origin);
    stream.write_all(request.as_bytes()).unwrap();
    let mut received = Vec::new();
    stream.read_to_end(&mut received).unwrap();

    let end_of_head = received.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let head = String::from_utf8_lossy(&received[..end_of_head]).to_ascii_lowercase();
    assert!(head.contains("connection: close"), "{head}");
    assert!(!head.contains("transfer-encoding"), "{head}");
    assert!(
        received[end_of_head..] == megabytes(2),
        "2 MiB must arrive unchanged"
    );
}

#[test]
fn shutdown_closes_idle_connections_and_waits_for_active_handlers() {
    use std::sync::mpsc;
    use std::time::Duration;
    let upstream = Upstream::http();
    let (started, ready) = mpsc::channel();
    let (finished, done) = mpsc::channel();
    let held: Arc<dyn Destination> = Held::wrap(
        upstream.destination("/pkg", &["GET"]),
        Arc::new(move |_: &Pending| {
            started.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            finished.send(()).unwrap();
            Decision::Reject("test".into())
        }),
        Outbox::default(),
    );
    let (_directory, proxy) = proxy(vec![held]);
    let mut idle = connect(&proxy);
    idle.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut client = connect(&proxy);
    write!(client, "GET {}/pkg/item HTTP/1.1\r\n\r\n", upstream.origin).unwrap();
    ready.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(proxy);
    done.try_recv().unwrap();
    assert_eq!(idle.read(&mut [0]).unwrap(), 0);
}
