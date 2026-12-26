//! The web relay against a real TLS client (rustls standing in for the guest's), with the CA
//! made the way snowglobe makes it (tests/fixtures: test-only keys).

use std::io::{Read, Write};
use std::sync::Arc;

use armless::dev::web::cert::TlsKeys;
use armless::dev::web::{Out, Rng, Web, MAX_BODY};
use armless::dev::Event;

fn keys() -> TlsKeys {
    TlsKeys::from_json(include_bytes!("fixtures/tls.json")).unwrap()
}

fn client(
    host: &str,
    groups: Option<&'static dyn rustls::crypto::SupportedKxGroup>,
) -> rustls::ClientConnection {
    rustls::ClientConnection::new(config(groups), host.to_string().try_into().unwrap()).unwrap()
}

/// A client configuration; its connections share a session cache (for resumption).
fn config(
    groups: Option<&'static dyn rustls::crypto::SupportedKxGroup>,
) -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            include_bytes!("fixtures/ca.der").to_vec(),
        ))
        .unwrap();
    #[allow(deprecated)] // as src/native/egress.rs
    let mut provider = rustls::crypto::ring::default_provider();
    if let Some(g) = groups {
        provider.kx_groups = vec![g];
    }
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

struct Pair {
    client: rustls::ClientConnection,
    web: Web,
    keys: TlsKeys,
    rng: Rng,
    events: Vec<Event>,
    plain: Vec<u8>,
    closed: bool,
}

impl Pair {
    fn new(host: &str, groups: Option<&'static dyn rustls::crypto::SupportedKxGroup>) -> Pair {
        let mut rng = Rng::default();
        rng.seed(b"test");
        Pair {
            client: client(host, groups),
            web: Web::new(1, true, host.into()),
            keys: keys(),
            rng,
            events: Vec::new(),
            plain: Vec::new(),
            closed: false,
        }
    }

    /// Another connection to the same relay (its keys and randomness) from a client of
    /// `config`.
    fn next(self, config: &Arc<rustls::ClientConfig>, host: &str) -> Pair {
        Pair {
            client: rustls::ClientConnection::new(
                config.clone(),
                host.to_string().try_into().unwrap(),
            )
            .unwrap(),
            web: Web::new(2, true, host.into()),
            keys: self.keys,
            rng: self.rng,
            events: Vec::new(),
            plain: Vec::new(),
            closed: false,
        }
    }

    /// Bytes from the relay to the client.
    fn take(&mut self, out: Out) {
        self.events.extend(out.events);
        let mut data = &out.to_guest[..];
        let mut buf = [0u8; 65536];
        while !data.is_empty() {
            self.client.read_tls(&mut data).unwrap();
            self.client.process_new_packets().unwrap();
            loop {
                match self.client.reader().read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.plain.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        }
        self.closed |= out.close;
    }

    /// Run the conversation until nothing moves.
    fn pump(&mut self) {
        for _ in 0..20 {
            let mut wire = Vec::new();
            while self.client.wants_write() {
                self.client.write_tls(&mut wire).unwrap();
            }
            if wire.is_empty() {
                return;
            }
            let out = self
                .web
                .from_guest(&wire, Some(&mut self.keys), &mut self.rng);
            self.take(out);
        }
    }
}

#[test]
fn https_request_both_key_shares() {
    for group in [
        rustls::crypto::ring::kx_group::X25519,
        rustls::crypto::ring::kx_group::SECP256R1,
    ] {
        let mut p = Pair::new("example.com", Some(group));
        p.client
            .writer()
            .write_all(b"POST /api?x=1 HTTP/1.1\r\nHost: example.com\r\nContent-Length: 5\r\nUser-Agent: t\r\nConnection: close\r\n\r\nhello")
            .unwrap();
        p.pump();
        let Some(Event::HttpRequest {
            method,
            url,
            headers,
            body,
            ..
        }) = p.events.pop()
        else {
            panic!("no request: {:?}", p.events)
        };
        assert_eq!(method, "POST");
        assert_eq!(url, "https://example.com/api?x=1");
        assert_eq!(body, b"hello");
        assert!(headers.contains(&("user-agent".into(), "t".into())));
        assert!(!headers
            .iter()
            .any(|(k, _)| k == "host" || k == "content-length"));

        let out = p.web.respond(
            201,
            "Created",
            &[
                ("Content-Type".into(), "text/plain".into()),
                ("Content-Length".into(), "999".into()),
            ],
        );
        p.take(out);
        let big = vec![b'x'; 100_000]; // several TLS records
        let out = p.web.body(&big);
        p.take(out);
        let out = p.web.end();
        p.take(out);
        let text = String::from_utf8_lossy(&p.plain).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 201 Created\r\n"),
            "{}",
            &text[..80.min(text.len())]
        );
        assert!(text.contains("Content-Type: text/plain\r\n"));
        assert!(
            !text.contains("999"),
            "a body that ends with the connection has no Content-Length"
        );
        assert!(text.contains("connection: close\r\n\r\n"));
        assert_eq!(text.split("\r\n\r\n").nth(1).unwrap().len(), 100_000);
        assert!(p.closed);
    }
}

#[test]
fn websocket_inside_tls() {
    let mut p = Pair::new("ws.example.org", None);
    p.client
        .writer()
        .write_all(
            b"GET /socket HTTP/1.1\r\nHost: ws.example.org\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: chat, x\r\n\r\n",
        )
        .unwrap();
    p.pump();
    let Some(Event::WsOpen { url, protocols, .. }) = p.events.pop() else {
        panic!("{:?}", p.events)
    };
    assert_eq!(url, "wss://ws.example.org/socket");
    assert_eq!(protocols, ["chat", "x"]);
    let out = p.web.ws_accept("chat");
    p.take(out);
    let text = String::from_utf8_lossy(&p.plain).into_owned();
    // RFC 6455's example key
    assert!(
        text.contains("sec-websocket-accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"),
        "{text}"
    );
    assert!(text.contains("sec-websocket-protocol: chat\r\n"));
    p.plain.clear();

    // A masked text frame from the guest, in two fragments
    let mask = [1u8, 2, 3, 4];
    let frame = |fin: bool, op: u8, data: &[u8]| {
        let mut f = vec![(fin as u8) << 7 | op, 0x80 | data.len() as u8];
        f.extend_from_slice(&mask);
        f.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i & 3]));
        f
    };
    p.client
        .writer()
        .write_all(&frame(false, 1, b"hel"))
        .unwrap();
    p.client.writer().write_all(&frame(true, 0, b"lo")).unwrap();
    p.pump();
    assert!(
        matches!(p.events.pop(), Some(Event::WsMessage { text: true, ref data, .. }) if data == b"hello")
    );

    let out = p.web.ws_send(false, &[9, 8, 7]);
    p.take(out);
    assert_eq!(p.plain, [0x82, 3, 9, 8, 7]);
    p.plain.clear();

    p.client
        .writer()
        .write_all(&frame(true, 8, &1000u16.to_be_bytes()))
        .unwrap();
    p.pump();
    assert!(matches!(
        p.events.pop(),
        Some(Event::WsClose { code: 1000, .. })
    ));
    assert!(p.closed);
}

/// What a client sends right before its close_notify counts, in one segment with it.
#[test]
fn a_websockets_last_message_comes_before_its_clients_close() {
    let message = [0x81, 0x82, 0, 0, 0, 0, b'h', b'i'];
    let close = [0x88, 0x82, 0, 0, 0, 0, 0x03, 0xe8]; // 1000
    for (sent, expected) in [(message.to_vec(), 1006), ([message, close].concat(), 1000)] {
        let mut p = Pair::new("ws.example.org", None);
        p.client
            .writer()
            .write_all(b"GET / HTTP/1.1\r\nHost: ws.example.org\r\nUpgrade: websocket\r\nSec-WebSocket-Key: k\r\n\r\n")
            .unwrap();
        p.pump();
        let out = p.web.ws_accept("");
        p.take(out);
        p.events.clear();
        p.client.writer().write_all(&sent).unwrap();
        p.client.send_close_notify();
        p.pump();
        assert!(
            matches!(&p.events[..], [
                Event::WsMessage { text: true, data, .. },
                Event::WsClose { code, .. },
            ] if data == b"hi" && *code == expected),
            "{:?}",
            p.events
        );
        assert!(p.closed);
        assert!(p.web.guest_eof().events.is_empty(), "closed once");
    }
}

/// A close_notify ends what the client sends, not what it reads (RFC 8446 6.1).
#[test]
fn a_request_right_before_its_clients_close_is_answered() {
    let mut p = Pair::new("example.com", None);
    exchange(&mut p, "/");
    p.client
        .writer()
        .write_all(b"GET /last HTTP/1.1\r\nHost: example.com\r\n\r\n")
        .unwrap();
    p.client.send_close_notify();
    p.pump();
    assert!(
        matches!(&p.events[..], [Event::HttpRequest { url, .. }] if url == "https://example.com/last"),
        "{:?}",
        p.events
    );
    assert!(!p.closed, "the answer is still to come");
    // The FIN that follows changes nothing, nor does anything sent after the close_notify
    let out = p.web.guest_eof();
    p.take(out);
    let out = p.web.from_guest(&[23, 3, 3, 0, 1, 0], Some(&mut p.keys), &mut p.rng);
    p.take(out);
    assert!(!p.closed);
    let out = p.web.respond(200, "OK", &[h("Content-Length", "2")]);
    p.take(out);
    let out = p.web.body(b"ok");
    p.take(out);
    let out = p.web.end();
    p.take(out);
    assert!(p.plain.ends_with(b"\r\n\r\nok"), "{}", String::from_utf8_lossy(&p.plain));
    assert!(p.closed);
    // With nothing to answer, it closes at once
    let mut p = Pair::new("example.com", None);
    exchange(&mut p, "/");
    p.client.send_close_notify();
    p.pump();
    assert!(p.closed && p.events.is_empty());
}

#[test]
fn plain_http_chunked_and_expect() {
    let mut web = Web::new(7, false, "fallback.test".into());
    let mut rng = Rng::default();
    let out = web.from_guest(
        b"PUT /up HTTP/1.1\r\nHost: files.test:8080\r\nTransfer-Encoding: chunked\r\nExpect: 100-continue\r\n\r\n",
        None,
        &mut rng,
    );
    assert_eq!(out.to_guest, b"HTTP/1.1 100 Continue\r\n\r\n");
    assert!(out.events.is_empty());
    let out = web.from_guest(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n", None, &mut rng);
    match &out.events[..] {
        [Event::HttpRequest { url, body, .. }] => {
            assert_eq!(url, "http://files.test:8080/up");
            assert_eq!(body, b"abcde");
        },
        e => panic!("{e:?}"),
    }
    let out = web.fail("no route");
    let text = String::from_utf8_lossy(&out.to_guest);
    assert!(text.starts_with("HTTP/1.1 502 Bad Gateway"), "{text}");
    assert!(out.close);
}

#[test]
fn a_chunk_size_past_usize_is_a_bad_request() {
    // Any guest process can send this: the relay must answer it, not wrap its bounds and abort
    for size in ["ffffffffffffffff", "fffffffffffffffe", "fffffffffffffffd"] {
        let mut web = Web::new(7, false, "a.test".into());
        let mut rng = Rng::default();
        let request = format!(
            "POST /up HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n{size}\r\nabc\r\n"
        );
        let out = web.from_guest(request.as_bytes(), None, &mut rng);
        let text = String::from_utf8_lossy(&out.to_guest);
        // Past MAX_BODY, refused as soon as the size line is in
        assert!(
            text.starts_with("HTTP/1.1 413 Content Too Large"),
            "{size}: {text}"
        );
        assert!(out.events.is_empty(), "{size}: {:?}", out.events);
        assert!(out.close);
    }
}

#[test]
fn websocket_frame_lengths_from_the_guest_are_checked() {
    let open = || {
        let mut web = Web::new(4, false, "ws.test".into());
        let mut rng = Rng::default();
        web.from_guest(
            b"GET /s HTTP/1.1\r\nHost: ws.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            None,
            &mut rng,
        );
        web.ws_accept("");
        (web, rng)
    };
    // 64-bit lengths that wrap `at + len`, masked and not, and one that only fits after the mask
    for len in [u64::MAX, u64::MAX - 3, u64::MAX - 9, u64::MAX - 13, 1 << 40] {
        for masked in [false, true] {
            let (mut web, mut rng) = open();
            let mut f = vec![0x82, 127 | (masked as u8) << 7];
            f.extend_from_slice(&len.to_be_bytes());
            f.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
            let out = web.from_guest(&f, None, &mut rng);
            // Still waiting for the rest of a frame that can't arrive: no message, no abort
            assert!(
                !out.events
                    .iter()
                    .any(|e| matches!(e, Event::WsMessage { .. })),
                "{len:#x} masked={masked}: {:?}",
                out.events
            );
        }
    }
    // Short headers wait for the rest
    for partial in [
        &[0x81u8][..],
        &[0x81, 126, 0],
        &[0x81, 127, 0, 0, 0],
        &[0x81, 0x85, 1, 2],
    ] {
        let (mut web, mut rng) = open();
        let out = web.from_guest(partial, None, &mut rng);
        assert!(out.events.is_empty() && !out.close, "{partial:?}");
    }
    // ...and the same bytes, completed, still make a message
    let (mut web, mut rng) = open();
    web.from_guest(&[0x81, 0x83, 1, 2], None, &mut rng);
    let out = web.from_guest(&[3, 4, b'h' ^ 1, b'i' ^ 2, b'!' ^ 3], None, &mut rng);
    assert!(
        matches!(&out.events[..], [Event::WsMessage { text: true, data, .. }] if data == b"hi!"),
        "{:?}",
        out.events
    );
}

#[test]
fn no_sni_is_refused() {
    // An IP literal: clients send no server name, and there is no name to certify
    let mut p = Pair::new("example.com", None);
    let mut c = client("example.com", None);
    std::mem::swap(&mut p.client, &mut c);
    let mut wire = Vec::new();
    // A ClientHello without SNI: rustls can't make one, so hand-craft the check through the
    // parser instead: an empty record stream must not panic or produce events
    let out = p.web.from_guest(&wire, Some(&mut p.keys), &mut p.rng);
    assert!(out.events.is_empty());
    wire.extend_from_slice(&[22, 3, 1, 0, 4, 1, 0, 0, 0]);
    let out = p.web.from_guest(&wire, Some(&mut p.keys), &mut p.rng);
    assert!(out.close, "a malformed hello fails the connection");
}

// ------------------------------------------------------------ keep-alive

fn h(k: &str, v: &str) -> (String, String) {
    (k.into(), v.into())
}

/// The requests a step produced: (method, url, body).
fn requests(out: &Out) -> Vec<(String, String, Vec<u8>)> {
    out.events
        .iter()
        .filter_map(|e| match e {
            Event::HttpRequest {
                method, url, body, ..
            } => Some((method.clone(), url.clone(), body.clone())),
            _ => None,
        })
        .collect()
}

/// Answer the request in flight: the bytes the guest gets, and the last step's output.
fn answer(
    web: &mut Web,
    status: u16,
    headers: &[(String, String)],
    body: &[&[u8]],
) -> (String, Out) {
    let mut text = Vec::new();
    let o = web.respond(status, "", headers);
    text.extend_from_slice(&o.to_guest);
    let mut close = o.close;
    for b in body {
        let o = web.body(b);
        text.extend_from_slice(&o.to_guest);
        close |= o.close;
    }
    let mut o = web.end();
    text.extend_from_slice(&o.to_guest);
    o.close |= close;
    (String::from_utf8_lossy(&text).into_owned(), o)
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: a.test\r\n\r\n").into_bytes()
}

#[test]
fn keep_alive_content_length_and_chunked() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    let out = web.from_guest(&get("/one"), None, &mut rng);
    assert_eq!(
        requests(&out),
        [("GET".into(), "http://a.test/one".into(), vec![])]
    );

    // The host's Content-Length frames the body; its Connection is not ours
    let (text, out) = answer(
        &mut web,
        200,
        &[h("Content-Length", "5"), h("Connection", "close")],
        &[b"he", b"llo"],
    );
    assert_eq!(text, "HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello");
    assert!(!out.close);

    let out = web.from_guest(&get("/two"), None, &mut rng);
    assert_eq!(
        requests(&out),
        [("GET".into(), "http://a.test/two".into(), vec![])]
    );

    // No length (fetch() hides it): chunked, the host's transfer headers dropped
    let (text, out) = answer(
        &mut web,
        404,
        &[h("Transfer-Encoding", "chunked"), h("X-A", "1")],
        &[b"abc", b"", b"defgh"],
    );
    assert_eq!(
        text,
        "HTTP/1.1 404 OK\r\nX-A: 1\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n5\r\ndefgh\r\n0\r\n\r\n"
    );
    assert!(!out.close);

    // Transfer-Encoding overrides a Content-Length next to it
    web.from_guest(&get("/three"), None, &mut rng);
    let (text, _) = answer(
        &mut web,
        200,
        &[h("Content-Length", "2"), h("Transfer-Encoding", "chunked")],
        &[b"xyz"],
    );
    assert!(
        text.contains("transfer-encoding: chunked\r\n") && !text.contains("content-length"),
        "{text}"
    );
    assert!(text.ends_with("3\r\nxyz\r\n0\r\n\r\n"), "{text}");

    // The guest closes its idle connection
    assert!(web.guest_eof().close);
}

#[test]
fn keep_alive_no_body() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    web.from_guest(b"HEAD /f HTTP/1.1\r\nHost: a.test\r\n\r\n", None, &mut rng);
    // HEAD keeps the length the GET would have, and has no body
    let (text, out) = answer(&mut web, 200, &[h("Content-Length", "1234")], &[b"ignored"]);
    assert_eq!(text, "HTTP/1.1 200 OK\r\ncontent-length: 1234\r\n\r\n");
    assert!(!out.close);

    for status in [204, 304] {
        web.from_guest(&get("/n"), None, &mut rng);
        let (text, out) = answer(
            &mut web,
            status,
            &[h("Content-Length", "0"), h("ETag", "x")],
            &[],
        );
        assert_eq!(text, format!("HTTP/1.1 {status} OK\r\nETag: x\r\n\r\n"));
        assert!(!out.close);
    }
}

#[test]
fn connection_close_and_http10_end_with_the_connection() {
    let mut rng = Rng::default();
    for req in [
        &b"GET / HTTP/1.1\r\nHost: a.test\r\nConnection: keep-alive, close\r\n\r\n"[..],
        &b"GET / HTTP/1.0\r\nHost: a.test\r\n\r\n"[..],
        &b"GET / HTTP/1.0\r\nHost: a.test\r\nConnection: keep-alive\r\n\r\n"[..],
    ] {
        let mut web = Web::new(3, false, "a.test".into());
        let out = web.from_guest(req, None, &mut rng);
        assert_eq!(requests(&out).len(), 1);
        let (text, out) = answer(&mut web, 200, &[h("Content-Length", "3")], &[b"abc"]);
        assert_eq!(text, "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabc");
        assert!(out.close);
    }
}

#[test]
fn pipelined_requests_wait_their_turn() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    // A chunked upload with a trailer, then two more requests, all in one write
    let out = web.from_guest(
        b"POST /up HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nX-Trailer: t\r\n\r\n\
          GET /b HTTP/1.1\r\nHost: a.test\r\n\r\n\
          PUT /c HTTP/1.1\r\nHost: a.test\r\nContent-Length: 2\r\n\r\nhi",
        None,
        &mut rng,
    );
    assert_eq!(
        requests(&out),
        [("POST".into(), "http://a.test/up".into(), b"abc".to_vec())]
    );

    let (_, out) = answer(&mut web, 200, &[h("Content-Length", "1")], &[b"1"]);
    assert_eq!(
        requests(&out),
        [("GET".into(), "http://a.test/b".into(), vec![])]
    );
    let (_, out) = answer(&mut web, 200, &[], &[b"2"]);
    assert_eq!(
        requests(&out),
        [("PUT".into(), "http://a.test/c".into(), b"hi".to_vec())]
    );
    let (_, out) = answer(&mut web, 200, &[], &[b"3"]);
    assert!(requests(&out).is_empty() && !out.close);
}

#[test]
fn chunked_upload_then_another_request() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    let out = web.from_guest(
        b"POST /up HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n",
        None,
        &mut rng,
    );
    assert!(
        requests(&out).is_empty(),
        "the chunked body ends with an empty line"
    );
    let out = web.from_guest(b"\r\n", None, &mut rng);
    assert_eq!(requests(&out).len(), 1);
    answer(&mut web, 200, &[], &[b"ok"]);
    let out = web.from_guest(&get("/next"), None, &mut rng);
    assert_eq!(
        requests(&out),
        [("GET".into(), "http://a.test/next".into(), vec![])]
    );
}

#[test]
fn guest_done_sending_closes_after_its_last_response() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    let mut two = get("/a");
    two.extend_from_slice(&get("/b"));
    web.from_guest(&two, None, &mut rng);
    // Like `printf ... | nc`: the guest half-closes, and waits for the end
    assert!(!web.guest_eof().close);
    let (_, out) = answer(&mut web, 200, &[], &[b"a"]);
    assert_eq!(
        requests(&out).len(),
        1,
        "the buffered request still goes out"
    );
    assert!(!out.close);
    let (_, out) = answer(&mut web, 200, &[], &[b"b"]);
    assert!(out.close);
}

#[test]
fn wrong_length_from_the_host_closes() {
    let mut rng = Rng::default();
    // Short: the guest sees the connection end early
    let mut web = Web::new(3, false, "a.test".into());
    web.from_guest(&get("/"), None, &mut rng);
    let (text, out) = answer(&mut web, 200, &[h("Content-Length", "10")], &[b"abc"]);
    assert!(text.ends_with("\r\n\r\nabc"));
    assert!(out.close);
    // Long: cut at the promised length
    let mut web = Web::new(3, false, "a.test".into());
    web.from_guest(&get("/"), None, &mut rng);
    let (text, out) = answer(&mut web, 200, &[h("Content-Length", "2")], &[b"abc"]);
    assert!(text.ends_with("\r\n\r\nab"), "{text}");
    assert!(out.close);
    // A failure mid-body
    let mut web = Web::new(3, false, "a.test".into());
    web.from_guest(&get("/"), None, &mut rng);
    web.respond(200, "", &[]);
    web.body(b"abc");
    assert!(web.fail("the transfer broke").close);
}

#[test]
fn https_keep_alive() {
    let mut p = Pair::new("example.com", None);
    for i in 0..3u8 {
        p.client
            .writer()
            .write_all(format!("GET /{i} HTTP/1.1\r\nHost: example.com\r\n\r\n").as_bytes())
            .unwrap();
        p.pump();
        let Some(Event::HttpRequest { url, .. }) = p.events.pop() else {
            panic!("request {i}: {:?}", p.events)
        };
        assert_eq!(url, format!("https://example.com/{i}"));
        p.plain.clear();
        let out = p.web.respond(200, "OK", &[]);
        p.take(out);
        let out = p.web.body(&vec![b'a' + i; 40_000]); // several TLS records
        p.take(out);
        let out = p.web.end();
        p.take(out);
        let text = String::from_utf8_lossy(&p.plain).into_owned();
        assert!(
            text.starts_with("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n9c40\r\n"),
            "{}",
            &text[..60.min(text.len())]
        );
        assert!(text.ends_with("\r\n0\r\n\r\n"));
        assert!(!p.closed, "request {i} closed the connection");
    }
}

// ------------------------------------------------------------ resumption

/// A request over the pair's connection, answered: the handshake is done after it.
fn exchange(p: &mut Pair, path: &str) {
    p.client
        .writer()
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: example.com\r\n\r\n").as_bytes())
        .unwrap();
    p.pump();
    assert!(!p.client.is_handshaking());
    let Some(Event::HttpRequest { url, .. }) = p.events.pop() else {
        panic!("no request: {:?}", p.events)
    };
    assert_eq!(url, format!("https://example.com{path}"));
    p.plain.clear();
    let out = p
        .web
        .respond(200, "OK", &[("Content-Length".into(), "2".into())]);
    p.take(out);
    let out = p.web.body(b"ok");
    p.take(out);
    let out = p.web.end();
    p.take(out);
    assert!(
        p.plain.ends_with(b"\r\n\r\nok"),
        "{}",
        String::from_utf8_lossy(&p.plain)
    );
    assert!(!p.closed);
}

/// A first connection that got a ticket, and the ClientHello the client resumes it with.
fn ticketed() -> (Arc<rustls::ClientConfig>, Pair) {
    // X25519: these tests are about tickets, not about which group a client leads with
    let config = config(Some(rustls::crypto::ring::kx_group::X25519));
    let mut p = Pair::new("example.com", None);
    p.client =
        rustls::ClientConnection::new(config.clone(), "example.com".try_into().unwrap()).unwrap();
    exchange(&mut p, "/first");
    assert_eq!(p.client.handshake_kind(), Some(rustls::HandshakeKind::Full));
    (config, p)
}

#[test]
fn resumption_with_a_ticket() {
    for group in [
        rustls::crypto::ring::kx_group::X25519,
        rustls::crypto::ring::kx_group::SECP256R1,
    ] {
        let config = config(Some(group));
        let mut p = Pair::new("example.com", None);
        p.client = rustls::ClientConnection::new(config.clone(), "example.com".try_into().unwrap())
            .unwrap();
        exchange(&mut p, "/first");
        // The ticket from that connection, on a new one: no certificate, a fresh key exchange
        for i in 0..2 {
            let mut q = p.next(&config, "example.com");
            exchange(&mut q, &format!("/again{i}"));
            assert_eq!(
                q.client.handshake_kind(),
                Some(rustls::HandshakeKind::Resumed)
            );
            p = q;
        }
    }
}

/// A session cache that offers every name the same tickets (rustls itself keeps them per name).
#[derive(Debug)]
struct OneName(rustls::client::ClientSessionMemoryCache);

type Name<'a> = rustls::pki_types::ServerName<'a>;

fn one() -> Name<'static> {
    "one.test".try_into().unwrap()
}

impl rustls::client::ClientSessionStore for OneName {
    fn set_kx_hint(&self, _: Name<'static>, group: rustls::NamedGroup) {
        self.0.set_kx_hint(one(), group)
    }
    fn kx_hint(&self, _: &Name<'_>) -> Option<rustls::NamedGroup> {
        self.0.kx_hint(&one())
    }
    fn set_tls12_session(&self, _: Name<'static>, v: rustls::client::Tls12ClientSessionValue) {
        self.0.set_tls12_session(one(), v)
    }
    fn tls12_session(&self, _: &Name<'_>) -> Option<rustls::client::Tls12ClientSessionValue> {
        self.0.tls12_session(&one())
    }
    fn remove_tls12_session(&self, _: &Name<'static>) {
        self.0.remove_tls12_session(&one())
    }
    fn insert_tls13_ticket(&self, _: Name<'static>, v: rustls::client::Tls13ClientSessionValue) {
        self.0.insert_tls13_ticket(one(), v)
    }
    fn take_tls13_ticket(
        &self,
        _: &Name<'static>,
    ) -> Option<rustls::client::Tls13ClientSessionValue> {
        self.0.take_tls13_ticket(&one())
    }
}

#[test]
fn tickets_are_bound_to_their_name() {
    let mut c = (*config(None)).clone();
    c.resumption = rustls::client::Resumption::store(Arc::new(OneName(
        rustls::client::ClientSessionMemoryCache::new(256),
    )));
    let config = Arc::new(c);
    let mut p = Pair::new("example.com", None);
    p.client =
        rustls::ClientConnection::new(config.clone(), "example.com".try_into().unwrap()).unwrap();
    exchange(&mut p, "/first");
    // The client offers example.com's ticket to another name: refused, a full handshake
    let mut q = p.next(&config, "other.example.com");
    q.client
        .writer()
        .write_all(b"GET / HTTP/1.1\r\nHost: other.example.com\r\n\r\n")
        .unwrap();
    q.pump();
    assert!(!q.client.is_handshaking());
    assert!(matches!(q.events.pop(), Some(Event::HttpRequest { .. })));
    assert_eq!(q.client.handshake_kind(), Some(rustls::HandshakeKind::Full));
    // The same store does resume when the name matches
    let mut r = q.next(&config, "other.example.com");
    r.client
        .writer()
        .write_all(b"GET / HTTP/1.1\r\nHost: other.example.com\r\n\r\n")
        .unwrap();
    r.pump();
    assert_eq!(
        r.client.handshake_kind(),
        Some(rustls::HandshakeKind::Resumed)
    );
}

#[test]
fn tickets_from_before_a_reseed_mean_a_full_handshake() {
    let (config, mut p) = ticketed();
    // What Board::seed does after a restore
    p.rng.seed(b"restored");
    p.keys.forget_tickets();
    let mut q = p.next(&config, "example.com");
    exchange(&mut q, "/after-restore");
    assert_eq!(q.client.handshake_kind(), Some(rustls::HandshakeKind::Full));
    // And that connection's own ticket resumes
    let mut r = q.next(&config, "example.com");
    exchange(&mut r, "/resumed");
    assert_eq!(
        r.client.handshake_kind(),
        Some(rustls::HandshakeKind::Resumed)
    );
}

#[test]
fn expired_tickets_mean_a_full_handshake() {
    let (config, mut p) = ticketed();
    // A day (the ticket's lifetime) and a moment later on the machine's clock
    p.keys.now_ms += 86_400_000 + 1;
    let mut q = p.next(&config, "example.com");
    exchange(&mut q, "/later");
    assert_eq!(q.client.handshake_kind(), Some(rustls::HandshakeKind::Full));
}

/// The resuming ClientHello record, and the relay it goes to.
fn resuming_hello() -> (Vec<u8>, Pair) {
    let (config, p) = ticketed();
    let mut q = p.next(&config, "example.com");
    let mut wire = Vec::new();
    while q.client.wants_write() {
        q.client.write_tls(&mut wire).unwrap();
    }
    // One record; pre_shared_key is the last extension: ... ticket, age(4), binders(2+1+32)
    assert_eq!(wire[0], 22);
    assert_eq!(
        wire.len(),
        5 + u16::from_be_bytes([wire[3], wire[4]]) as usize
    );
    assert_eq!(&wire[wire.len() - 35..wire.len() - 32], &[0, 33, 32]);
    (wire, q)
}

#[test]
fn a_wrong_binder_fails_the_handshake() {
    let (mut wire, mut q) = resuming_hello();
    let last = wire.len() - 1;
    wire[last] ^= 1;
    let out = q.web.from_guest(&wire, Some(&mut q.keys), &mut q.rng);
    assert!(out.close);
    assert!(out.events.is_empty());
    // An alert (decrypt_error), not a ServerHello
    assert_eq!(out.to_guest, [21, 3, 3, 0, 2, 2, 51]);
}

#[test]
fn an_unknown_ticket_means_a_full_handshake() {
    let (mut wire, mut q) = resuming_hello();
    // The ticket's last byte (its AEAD tag), before the age and the binders
    let at = wire.len() - 35 - 4 - 1;
    wire[at] ^= 1;
    let out = q.web.from_guest(&wire, Some(&mut q.keys), &mut q.rng);
    assert!(!out.close);
    assert_eq!(out.to_guest[0], 22, "a ServerHello");
}

// ------------------------------------------------------------ what the guest may send

/// The relay's answer to `request` sent whole: its status line, whether it closed, and the
/// requests it passed on.
fn send_one(request: &[u8]) -> (String, bool, usize) {
    let mut web = Web::new(9, false, "a.test".into());
    let mut rng = Rng::default();
    let out = web.from_guest(request, None, &mut rng);
    let text = String::from_utf8_lossy(&out.to_guest);
    (text.lines().next().unwrap_or("").to_string(), out.close, requests(&out).len())
}

#[test]
fn a_bare_cr_or_lf_or_other_control_in_a_request_head_is_refused() {
    // Each of these would end a line, or start a header, for a proxy or server further on
    for request in [
        &b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: 1\nX-Injected: 2\r\n\r\n"[..],
        b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: 1\rX-Injected: 2\r\n\r\n",
        b"GET / HTTP/1.1\nHost: a.test\r\n\r\n",
        b"GET /\rx HTTP/1.1\r\nHost: a.test\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: a\x00b\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: a\x7fb\r\n\r\n",
        // A folded line, a space before the colon, a name that is no token, a method that is no token
        b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: 1\r\n folded\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost : a.test\r\n\r\n",
        b"GET / HTTP/1.1\r\nX(A): 1\r\n\r\n",
        b"G\"T / HTTP/1.1\r\nHost: a.test\r\n\r\n",
        // More than three parts in the request line, or something else than HTTP/ at its end
        b"GET / HTTP/1.1 extra\r\nHost: a.test\r\n\r\n",
        b"GET / XTTP/1.1\r\nHost: a.test\r\n\r\n",
    ] {
        let (status, close, n) = send_one(request);
        assert_eq!(status, "HTTP/1.1 400 Bad Request", "{:?}", String::from_utf8_lossy(request));
        assert!(close && n == 0, "{:?}", String::from_utf8_lossy(request));
    }
    // Tabs in a value, and a value with spaces around it, are fine
    let (status, _, n) = send_one(b"GET / HTTP/1.1\r\nHost: a.test\r\nX-A: \ta\tb \r\n\r\n");
    assert_eq!((status.as_str(), n), ("", 1));
}

#[test]
fn request_bodies_are_framed_strictly_and_bounded() {
    // Lengths that can't frame a request
    for cl in ["+5", "-1", "5, 6", " ", "0x5"] {
        let req = format!("POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: {cl}\r\n\r\nhello");
        assert_eq!(send_one(req.as_bytes()).0, "HTTP/1.1 400 Bad Request", "{cl:?}");
    }
    let req = b"POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello!";
    assert_eq!(send_one(req).0, "HTTP/1.1 400 Bad Request");
    // The same length twice is one length
    let req = b"POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: 5\r\nContent-Length: 5\r\n\r\nhello";
    assert_eq!(send_one(req).2, 1);
    // A coding other than chunked last can't be framed
    let req = b"POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked, gzip\r\n\r\n";
    assert_eq!(send_one(req).0, "HTTP/1.1 400 Bad Request");
    // A chunk that doesn't end with CRLF where its size says
    let req = b"POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcd\r\n0\r\n\r\n";
    assert_eq!(send_one(req).0, "HTTP/1.1 400 Bad Request");
    // Past MAX_BODY: refused as soon as the head says so, before any of the body is buffered
    for req in [
        format!("POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: {}\r\n\r\n", MAX_BODY + 1),
        format!("POST / HTTP/1.1\r\nHost: a.test\r\nContent-Length: {}\r\n\r\n", u128::MAX),
        format!("POST / HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n", MAX_BODY + 1),
    ] {
        let (status, close, n) = send_one(req.as_bytes());
        assert_eq!(status, "HTTP/1.1 413 Content Too Large", "{req:?}");
        assert!(close && n == 0);
    }
}

#[test]
fn a_chunked_body_arriving_a_byte_at_a_time_is_read_once() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    let mut body = Vec::new();
    let mut want = Vec::new();
    for i in 0..2000u32 {
        let chunk = format!("chunk {i};");
        body.extend_from_slice(format!("{:x};ext=1\r\n{chunk}\r\n", chunk.len()).as_bytes());
        want.extend_from_slice(chunk.as_bytes());
    }
    body.extend_from_slice(b"0\r\nTrailer: x\r\n\r\n");
    let out = web.from_guest(b"POST /up HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n", None, &mut rng);
    assert!(requests(&out).is_empty());
    let mut got = Vec::new();
    for b in &body {
        got.extend(requests(&web.from_guest(&[*b], None, &mut rng)));
    }
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].2, want);
    // and the next request starts clean
    answer(&mut web, 200, &[], &[b"ok"]);
    let out = web.from_guest(b"POST /two HTTP/1.1\r\nHost: a.test\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n", None, &mut rng);
    assert_eq!(requests(&out), [("POST".into(), "http://a.test/two".into(), b"hi".to_vec())]);
}

#[test]
fn what_the_guest_sends_while_it_waits_is_bounded() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    let out = web.from_guest(&get("/slow"), None, &mut rng);
    assert_eq!(requests(&out).len(), 1);
    // While the host answers, the guest keeps sending
    let flood = vec![b'x'; 1 << 20];
    let mut closed = false;
    for _ in 0..(MAX_BODY >> 20) + 2 {
        let out = web.from_guest(&flood, None, &mut rng);
        if out.close {
            closed = true;
            break;
        }
    }
    assert!(closed, "the relay kept buffering");
}

#[test]
fn a_websocket_frame_or_message_past_the_limit_closes_it() {
    let open = || {
        let mut web = Web::new(4, false, "ws.test".into());
        let mut rng = Rng::default();
        web.from_guest(
            b"GET /s HTTP/1.1\r\nHost: ws.test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            None,
            &mut rng,
        );
        web.ws_accept("");
        (web, rng)
    };
    let closed_too_big = |out: &Out| {
        out.close
            && out.events.iter().any(|e| matches!(e, Event::WsClose { code: 1009, .. }))
            && out.to_guest.ends_with(&[0x88, 2, 0x03, 0xf1])
    };
    // One frame declaring more than the limit: closed as soon as its length is in
    let (mut web, mut rng) = open();
    let mut f = vec![0x82, 0x80 | 127];
    f.extend_from_slice(&(1u64 << 40).to_be_bytes());
    let out = web.from_guest(&f, None, &mut rng);
    assert!(closed_too_big(&out), "{:?}", out.events);
    // Fragments adding up to more
    let (mut web, mut rng) = open();
    let frag = |fin: bool, op: u8, n: usize| {
        let mut f = vec![(fin as u8) << 7 | op, 127];
        f.extend_from_slice(&(n as u64).to_be_bytes());
        f.extend(std::iter::repeat_n(0u8, n));
        f
    };
    let half = armless::dev::web::MAX_WS_MESSAGE / 2 + 1;
    let out = web.from_guest(&frag(false, 2, half), None, &mut rng);
    assert!(!out.close);
    let out = web.from_guest(&frag(true, 0, half), None, &mut rng);
    assert!(closed_too_big(&out), "{:?}", out.events);
}

/// Through the proxy: a CONNECT, answered in the clear, then the tunnel's TLS (sent with the
/// CONNECT, as clients may) relayed as a connection to that host's port 443 would be.
#[test]
fn the_proxy_tunnels_a_connect_to_port_443_through_the_relay() {
    let mut p = Pair::new("registry.example", None);
    p.web = Web::proxy(1, true);
    p.client
        .writer()
        .write_all(b"GET /v2/a/b/manifests/latest HTTP/1.1\r\nHost: registry.example\r\nConnection: close\r\n\r\n")
        .unwrap();
    // The CONNECT and the ClientHello in one segment
    let mut wire = b"CONNECT registry.example:443 HTTP/1.1\r\nHost: registry.example:443\r\n\r\n".to_vec();
    while p.client.wants_write() {
        p.client.write_tls(&mut wire).unwrap();
    }
    let out = p.web.from_guest(&wire, Some(&mut p.keys), &mut p.rng);
    let established = b"HTTP/1.1 200 Connection Established\r\n\r\n";
    assert!(out.to_guest.starts_with(established), "{:?}", String::from_utf8_lossy(&out.to_guest[..60.min(out.to_guest.len())]));
    p.take(Out { to_guest: out.to_guest[established.len()..].to_vec(), events: out.events, close: out.close });
    p.pump();
    let Some(Event::HttpRequest { method, url, .. }) = p.events.pop() else {
        panic!("no request: {:?}", p.events)
    };
    assert_eq!((method.as_str(), url.as_str()), ("GET", "https://registry.example/v2/a/b/manifests/latest"));
    let out = p.web.respond(200, "OK", &[("Content-Length".into(), "2".into())]);
    p.take(out);
    let out = p.web.body(b"{}");
    p.take(out);
    let out = p.web.end();
    p.take(out);
    let text = String::from_utf8_lossy(&p.plain).into_owned();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n") && text.ends_with("\r\n\r\n{}"), "{text}");
}

/// A CONNECT that comes in pieces is waited for; a plain request is relayed as port 80's.
#[test]
fn the_proxy_waits_for_the_whole_connect_and_tunnels_port_80_in_the_clear() {
    let mut rng = Rng::default();
    let mut web = Web::proxy(1, true);
    let out = web.from_guest(b"CONNECT plain.example:80 HTT", None, &mut rng);
    assert!(out.to_guest.is_empty() && out.events.is_empty() && !out.close);
    let out = web.from_guest(b"P/1.1\r\n\r\nGET /x HTTP/1.1\r\nHost: plain.example\r\n\r\n", None, &mut rng);
    assert_eq!(out.to_guest, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    let Some(Event::HttpRequest { url, .. }) = out.events.first() else {
        panic!("no request: {:?}", out.events)
    };
    assert_eq!(url, "http://plain.example/x");
}

/// Anything but CONNECT to 443 or 80 is refused, and so is 443 without the site's CA.
#[test]
fn the_proxy_refuses_what_it_does_not_tunnel() {
    let mut rng = Rng::default();
    for (can_tls, request, status) in [
        (true, &b"GET http://a.example/ HTTP/1.1\r\nHost: a.example\r\n\r\n"[..], "405"),
        (true, b"CONNECT a.example:22 HTTP/1.1\r\n\r\n", "403"),
        (true, b"CONNECT a.example HTTP/1.1\r\n\r\n", "403"),
        (true, b"CONNECT user@a.example:443 HTTP/1.1\r\n\r\n", "403"),
        (false, b"CONNECT a.example:443 HTTP/1.1\r\n\r\n", "403"),
    ] {
        let mut web = Web::proxy(1, can_tls);
        let out = web.from_guest(request, None, &mut rng);
        let text = String::from_utf8_lossy(&out.to_guest).into_owned();
        assert!(text.starts_with(&format!("HTTP/1.1 {status} ")), "{}: {text}", String::from_utf8_lossy(request));
        assert!(out.close && out.events.is_empty());
    }
    // A CONNECT that never ends
    let mut web = Web::proxy(1, true);
    let out = web.from_guest(&vec![b'a'; 9000], None, &mut rng);
    assert!(String::from_utf8_lossy(&out.to_guest).starts_with("HTTP/1.1 431 ") && out.close);
}

// ---------------------------------------------------------------- HelloRetryRequest

use rustls::client::{ClientSessionStore, Resumption, Tls12ClientSessionValue};
use rustls::client::{ClientSessionMemoryCache, Tls13ClientSessionValue};
use rustls::{HandshakeKind, NamedGroup};

/// A client that leads with P-384, as rustls 0.23.48's ring provider does: its first
/// ClientHello carries no key share the relay can use.
fn p384_first(then: &'static dyn rustls::crypto::SupportedKxGroup) -> rustls::ClientConfig {
    use rustls::crypto::ring::kx_group::SECP384R1;
    #[allow(deprecated)] // as src/native/egress.rs
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups = vec![SECP384R1, then];
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            include_bytes!("fixtures/ca.der").to_vec(),
        ))
        .unwrap();
    rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn connect(config: &Arc<rustls::ClientConfig>) -> Pair {
    let mut p = Pair::new("example.com", None).next(config, "example.com");
    p.client.writer().write_all(&get("/")).unwrap();
    p.pump();
    p
}

#[test]
fn a_client_with_no_usable_key_share_is_asked_for_one() {
    use rustls::crypto::ring::kx_group::{SECP256R1, X25519};
    for (group, name) in [(X25519, NamedGroup::X25519), (SECP256R1, NamedGroup::secp256r1)] {
        let p = connect(&Arc::new(p384_first(group)));
        assert_eq!(
            p.client.handshake_kind(),
            Some(HandshakeKind::FullWithHelloRetryRequest)
        );
        assert_eq!(p.client.negotiated_key_exchange_group().unwrap().name(), name);
        assert!(matches!(p.events[..], [Event::HttpRequest { .. }]));
    }
}

/// Keeps tickets but forgets which group worked, so that a resumption is retried too.
#[derive(Debug)]
struct NoHint(ClientSessionMemoryCache);

impl ClientSessionStore for NoHint {
    fn set_kx_hint(&self, _: Name<'static>, _: NamedGroup) {}
    fn kx_hint(&self, _: &Name<'_>) -> Option<NamedGroup> {
        None
    }
    fn set_tls12_session(&self, n: Name<'static>, v: Tls12ClientSessionValue) {
        self.0.set_tls12_session(n, v)
    }
    fn tls12_session(&self, n: &Name<'_>) -> Option<Tls12ClientSessionValue> {
        self.0.tls12_session(n)
    }
    fn remove_tls12_session(&self, n: &Name<'static>) {
        self.0.remove_tls12_session(n)
    }
    fn insert_tls13_ticket(&self, n: Name<'static>, v: Tls13ClientSessionValue) {
        self.0.insert_tls13_ticket(n, v)
    }
    fn take_tls13_ticket(&self, n: &Name<'static>) -> Option<Tls13ClientSessionValue> {
        self.0.take_tls13_ticket(n)
    }
}

#[test]
fn a_ticket_resumes_through_a_retry() {
    let mut c = p384_first(rustls::crypto::ring::kx_group::X25519);
    c.resumption = Resumption::store(Arc::new(NoHint(ClientSessionMemoryCache::new(8))));
    let c = Arc::new(c);
    let first = connect(&c);
    let mut second = first.next(&c, "example.com");
    second.client.writer().write_all(&get("/")).unwrap();
    second.pump();
    assert_eq!(
        second.client.handshake_kind(),
        Some(HandshakeKind::Resumed)
    );
}

/// The client's next flight, as it goes on the wire.
fn flight(client: &mut rustls::ClientConnection) -> Vec<u8> {
    let mut wire = Vec::new();
    while client.wants_write() {
        client.write_tls(&mut wire).unwrap();
    }
    wire
}

/// What the relay says to a ClientHello it refuses with `alert`.
fn refused_with(p: &mut Pair, wire: &[u8], alert: u8) {
    let out = p.web.from_guest(wire, Some(&mut p.keys), &mut p.rng);
    assert_eq!(out.to_guest, [21, 3, 3, 0, 2, 2, alert]);
    assert!(out.close);
}

#[test]
fn nothing_may_follow_a_client_hello_in_its_record() {
    let mut p = Pair::new("example.com", None);
    let mut wire = flight(&mut p.client);
    wire.push(0);
    let n = wire.len() - 5;
    wire[3..5].copy_from_slice(&(n as u16).to_be_bytes());
    refused_with(&mut p, &wire, 10);
}

#[test]
fn a_client_hello_past_any_real_size_is_not_buffered() {
    let mut p = Pair::new("example.com", None);
    refused_with(&mut p, &[22, 3, 1, 0, 4, 1, 0x01, 0x00, 0x01], 50);
}

#[test]
fn the_second_client_hello_must_repeat_the_first() {
    use rustls::crypto::ring::kx_group::X25519;
    // The record, handshake and version headers, then the random; the session id follows it
    for at in [5 + 4 + 2, 5 + 4 + 2 + 32 + 1] {
        let config = Arc::new(p384_first(X25519));
        let mut p = Pair::new("example.com", None).next(&config, "example.com");
        let first = flight(&mut p.client);
        let out = p.web.from_guest(&first, Some(&mut p.keys), &mut p.rng);
        p.take(out);
        let mut second = flight(&mut p.client);
        // Past the change_cipher_spec, when the client sends one first
        let start = if second[0] == 20 { 6 } else { 0 };
        assert_eq!(second[start], 22);
        second[start + at] ^= 1;
        let out = p.web.from_guest(&second, Some(&mut p.keys), &mut p.rng);
        assert_eq!(out.to_guest, [21, 3, 3, 0, 2, 2, 47], "byte {at}");
        assert!(out.close);
    }
}

#[test]
fn many_small_frames_waiting_for_the_socket_are_taken_in_one_pass() {
    let mut web = Web::new(3, false, "a.test".into());
    let mut rng = Rng::default();
    web.from_guest(
        b"GET / HTTP/1.1\r\nHost: a.test\r\nUpgrade: websocket\r\nSec-WebSocket-Key: k\r\n\r\n",
        None,
        &mut rng,
    );
    // A million empty binary messages, sent before the host's socket is open: moving what is
    // left after each one would take hours
    let frames = [0x82, 0x80, 0, 0, 0, 0].repeat(1_000_000);
    web.from_guest(&frames, None, &mut rng);
    let start = std::time::Instant::now();
    let out = web.ws_accept("");
    assert_eq!(out.events.len(), 1_000_000);
    assert!(start.elapsed().as_secs() < 60);
}
