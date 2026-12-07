//! Incomplete request headers must not block independent HTTP/3 streams.
#![cfg(all(feature = "quinn", feature = "server", feature = "server-handle"))]

use std::sync::Arc;
use std::time::Duration;

use bytes::Buf;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use salvo_core::conn::quinn::QuinnAcceptor;
use salvo_core::conn::rustls::{Keycert, RustlsConfig, default_crypto_provider};
use salvo_core::prelude::*;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const DEADLINE: Duration = Duration::from_secs(5);

#[tokio::test]
async fn incomplete_h3_headers_do_not_block_a_sibling_request() {
    #[handler]
    async fn endpoint() -> &'static str {
        "done"
    }

    let server_config = RustlsConfig::new(
        Keycert::new()
            .cert(include_bytes!("../certs/cert.pem").as_slice())
            .key(include_bytes!("../certs/key.pem").as_slice()),
    )
    .build_quinn_config()
    .unwrap();
    let endpoint_quic =
        quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = endpoint_quic.local_addr().unwrap();
    let server = Server::new(QuinnAcceptor::new(
        endpoint_quic,
        address,
        CancellationToken::new(),
    ));
    let handle = server.handle();
    let server_task = tokio::spawn(server.try_serve(Router::new().get(endpoint)));

    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(include_bytes!("../certs/chain.pem")) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(config);
    let connection = timeout(DEADLINE, client.connect(address, "testserver.com").unwrap())
        .await
        .unwrap()
        .unwrap();
    let (mut driver, mut sender) = timeout(
        DEADLINE,
        salvo_http3::client::new(salvo_http3::quinn::Connection::new(connection.clone())),
    )
    .await
    .unwrap()
    .unwrap();
    let driver_task = tokio::spawn(async move { driver.wait_idle().await });

    // Open the lower-numbered request stream first and withhold its HEADERS
    // payload. QUIC accepts client-initiated streams in stream-ID order.
    let (mut incomplete, _receive) = connection.open_bi().await.unwrap();
    incomplete.write_all(&[0x01, 0x01]).await.unwrap();
    let mut sibling = sender
        .send_request(
            http::Request::get("https://testserver.com/")
                .body(())
                .unwrap(),
        )
        .await
        .unwrap();
    sibling.finish().await.unwrap();
    let response = timeout(DEADLINE, async {
        let response = sibling.recv_response().await.unwrap();
        let mut body = Vec::new();
        while let Some(mut data) = sibling.recv_data().await.unwrap() {
            body.extend_from_slice(&data.copy_to_bytes(data.remaining()));
        }
        (response.status(), body)
    })
    .await;

    // Always stop the listener, including when the regression assertion fails.
    handle.stop_forceful();
    timeout(DEADLINE, server_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    connection.close(0u32.into(), b"test complete");
    driver_task.abort();
    let (status, body) = response.expect("a stalled header stream must not block its sibling");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"done");
}

// ---------------------------------------------------------------------------
// Limits enforced on the HTTP/3 listener before any handler runs.
//
// Each test states the limit it expects, with the default Salvo ships. A test
// that fails shows the limit is absent or unbounded by default.
// ---------------------------------------------------------------------------

struct Listener {
    address: std::net::SocketAddr,
    handle: salvo_core::server::ServerHandle,
    task: tokio::task::JoinHandle<()>,
}

async fn listener(router: Router) -> Listener {
    let server_config = RustlsConfig::new(
        Keycert::new()
            .cert(include_bytes!("../certs/cert.pem").as_slice())
            .key(include_bytes!("../certs/key.pem").as_slice()),
    )
    .build_quinn_config()
    .unwrap();
    let endpoint = quinn::Endpoint::server(server_config, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = endpoint.local_addr().unwrap();
    let server = Server::new(QuinnAcceptor::new(endpoint, address, CancellationToken::new()));
    let handle = server.handle();
    let task = tokio::spawn(async move {
        let _ = server.try_serve(router).await;
    });
    Listener { address, handle, task }
}

impl Listener {
    async fn stop(self) {
        self.handle.stop_forceful();
        let _ = timeout(DEADLINE, self.task).await;
    }
}

async fn raw_connection(address: std::net::SocketAddr) -> quinn::Connection {
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(include_bytes!("../certs/chain.pem")) {
        roots.add(certificate.unwrap()).unwrap();
    }
    let mut tls = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h3".to_vec()];
    let config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client.set_default_client_config(config);
    timeout(DEADLINE, client.connect(address, "testserver.com").unwrap())
        .await
        .unwrap()
        .unwrap()
}

/// QUIC variable-length integer.
fn varint(value: u64) -> Vec<u8> {
    match value {
        0..=63 => vec![value as u8],
        64..=16383 => ((value as u16) | 0x4000).to_be_bytes().to_vec(),
        16384..=1_073_741_823 => ((value as u32) | 0x8000_0000).to_be_bytes().to_vec(),
        _ => (value | 0xC000_0000_0000_0000).to_be_bytes().to_vec(),
    }
}

/// A `GET /` field section using only static-table entries, plus extra literal fields.
fn get_field_section(extra: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut block = vec![0x00, 0x00]; // required insert count 0, base 0
    block.push(0xd1); // :method GET
    block.push(0xd7); // :scheme https
    block.push(0xc1); // :path /
    let authority = b"testserver.com";
    block.push(0x50); // :authority, literal with static name reference
    block.push(authority.len() as u8);
    block.extend_from_slice(authority);
    for (name, value) in extra {
        // Literal field line with literal name: 001NHxxx, name length with a 3-bit prefix.
        let mut head = varint_prefixed(0b0010_0000, 3, name.len() as u64);
        head.extend_from_slice(name.as_bytes());
        head.extend(varint_prefixed(0, 7, value.len() as u64));
        head.extend_from_slice(value);
        block.extend(head);
    }
    block
}

/// QPACK prefixed integer.
fn varint_prefixed(flags: u8, prefix_bits: u8, mut value: u64) -> Vec<u8> {
    let mask = (1u64 << prefix_bits) - 1;
    if value < mask {
        return vec![flags | value as u8];
    }
    let mut out = vec![flags | mask as u8];
    value -= mask;
    while value >= 128 {
        out.push((value % 128) as u8 | 128);
        value /= 128;
    }
    out.push(value as u8);
    out
}

fn frame(kind: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = varint(kind);
    out.extend(varint(payload.len() as u64));
    out.extend_from_slice(payload);
    out
}

/// Opens the client control stream with an empty SETTINGS frame (or `settings`).
async fn open_control(connection: &quinn::Connection, settings: &[u8]) -> quinn::SendStream {
    let mut control = connection.open_uni().await.unwrap();
    let mut bytes = vec![0x00];
    bytes.extend(frame(0x04, settings));
    control.write_all(&bytes).await.unwrap();
    control
}

/// Reads the reply's first frame (the response HEADERS) and returns the status line byte.
async fn reply_status_ok(connection: &quinn::Connection, fields: &[(&str, Vec<u8>)]) -> Option<bool> {
    let (mut send, mut receive) = connection.open_bi().await.ok()?;
    let bytes = frame(0x01, &get_field_section(fields));
    send.write_all(&bytes).await.ok()?;
    send.finish().ok()?;
    let reply = timeout(DEADLINE, receive.read_to_end(64 * 1024)).await.ok()?.ok()?;
    // HEADERS frame (0x01), length, then required insert count 0, base 0, and a
    // static-table :status entry: 200 is index 25 (0xd9).
    Some(reply.len() > 4 && reply[0] == 0x01 && reply.contains(&0xd9))
}

#[handler]
async fn answer() -> &'static str {
    "done"
}

/// Limit: request header section size. RFC 9114 section 4.2.2 lets an endpoint bound it
/// and advertise `SETTINGS_MAX_FIELD_SECTION_SIZE`. A 1 MiB header must be refused.
#[tokio::test]
async fn limit_h3_request_header_section_size() {
    let server = listener(Router::new().get(answer)).await;
    let connection = raw_connection(server.address).await;
    let _control = open_control(&connection, &[]).await;
    let accepted = reply_status_ok(&connection, &[("x-large", vec![b'a'; 1024 * 1024])]).await;
    connection.close(0u32.into(), b"done");
    server.stop().await;
    assert_ne!(
        accepted,
        Some(true),
        "a 1 MiB request header was accepted: SETTINGS_MAX_FIELD_SECTION_SIZE defaults to 2^62-1"
    );
}

/// Limit: SETTINGS frame size on the peer's control stream. A 1 MiB SETTINGS frame of
/// unknown identifiers must close the connection; it carries at most a dozen entries.
#[tokio::test]
async fn limit_h3_settings_frame_size() {
    let server = listener(Router::new().get(answer)).await;
    let connection = raw_connection(server.address).await;
    // Unknown identifier 0x0a with value 0, repeated.
    let settings: Vec<u8> = [0x0a, 0x00].repeat(512 * 1024);
    let _control = open_control(&connection, &settings).await;
    let reply = timeout(DEADLINE, async {
        // Wait for either the connection to close or a request to be served.
        tokio::select! {
            _ = connection.closed() => None,
            status = reply_status_ok(&connection, &[]) => status,
        }
    })
    .await
    .unwrap_or(None);
    connection.close(0u32.into(), b"done");
    server.stop().await;
    assert_ne!(
        reply,
        Some(true),
        "a 1 MiB SETTINGS frame was buffered and accepted: no bound on control-frame length"
    );
}

/// Limit: bytes buffered for one frame that the request path has not finished decoding.
/// A HEADERS frame that declares 1 GiB and delivers 32 MiB must reset the stream or close
/// the connection long before the frame completes.
#[tokio::test]
async fn limit_h3_partial_frame_buffering() {
    let server = listener(Router::new().get(answer)).await;
    let connection = raw_connection(server.address).await;
    let _control = open_control(&connection, &[]).await;
    let (mut send, _receive) = connection.open_bi().await.unwrap();
    let mut head = varint(0x01);
    head.extend(varint(1u64 << 30));
    send.write_all(&head).await.unwrap();
    let block = vec![0x00u8; 1024 * 1024];
    let mut refused = false;
    for _ in 0..32 {
        match timeout(DEADLINE, send.write_all(&block)).await {
            Ok(Ok(())) => {}
            _ => {
                refused = true;
                break;
            }
        }
    }
    connection.close(0u32.into(), b"done");
    server.stop().await;
    assert!(
        refused,
        "the server read 32 MiB of a 1 GiB HEADERS frame without refusing it: it buffers the whole frame"
    );
}

/// Limit: concurrent bidirectional streams. The QUIC default is 100; stream 101 must not open.
#[tokio::test]
async fn limit_h3_concurrent_request_streams() {
    let server = listener(Router::new().get(answer)).await;
    let connection = raw_connection(server.address).await;
    let _control = open_control(&connection, &[]).await;
    let mut held = Vec::new();
    let mut opened = 0usize;
    for _ in 0..150 {
        match timeout(Duration::from_millis(500), connection.open_bi()).await {
            Ok(Ok(stream)) => {
                opened += 1;
                held.push(stream);
            }
            _ => break,
        }
    }
    connection.close(0u32.into(), b"done");
    server.stop().await;
    assert_eq!(opened, 100, "the server allowed {opened} concurrent request streams");
}

/// Limit: concurrent unidirectional streams (control, QPACK, WebTransport). Default 100.
#[tokio::test]
async fn limit_h3_concurrent_uni_streams() {
    let server = listener(Router::new().get(answer)).await;
    let connection = raw_connection(server.address).await;
    let mut held = Vec::new();
    let mut opened = 0usize;
    for _ in 0..150 {
        match timeout(Duration::from_millis(500), connection.open_uni()).await {
            Ok(Ok(stream)) => {
                opened += 1;
                held.push(stream);
            }
            _ => break,
        }
    }
    connection.close(0u32.into(), b"done");
    server.stop().await;
    assert_eq!(opened, 100, "the server allowed {opened} concurrent unidirectional streams");
}

/// Limit: HTTP/3 request body read through `Request::payload`: 64 KiB by default.
#[tokio::test]
async fn limit_h3_request_body_payload_default() {
    #[handler]
    async fn echo_len(req: &mut Request) -> String {
        match req.payload().await {
            Ok(bytes) => format!("accepted {}", bytes.len()),
            Err(_) => "refused".to_owned(),
        }
    }
    let server = listener(Router::new().post(echo_len)).await;
    let connection = raw_connection(server.address).await;
    let _control = open_control(&connection, &[]).await;
    let (mut send, mut receive) = connection.open_bi().await.unwrap();
    let mut block = get_field_section(&[]);
    block[2] = 0xd4; // :method POST (static index 20)
    let mut bytes = frame(0x01, &block);
    bytes.extend(frame(0x00, &vec![b'x'; 1024 * 1024]));
    send.write_all(&bytes).await.unwrap();
    send.finish().unwrap();
    let reply = timeout(DEADLINE, receive.read_to_end(1024 * 1024)).await;
    connection.close(0u32.into(), b"done");
    server.stop().await;
    let reply = reply.unwrap().unwrap();
    let text = String::from_utf8_lossy(&reply);
    assert!(!text.contains("accepted"), "a 1 MiB body passed payload(): {text}");
}

/// A DATA frame that declares more bytes than arrive before the stream finishes is
/// truncated (RFC 9114 section 7.1: H3_FRAME_ERROR). The body must fail; it must not
/// end cleanly, and reading the trailers after it must not panic.
///
/// The peer sends part of the payload, waits for the server to read it, then finishes
/// the stream, so the end of the stream arrives in a later read than the data.
#[tokio::test]
async fn truncated_h3_data_frame_is_an_error_not_a_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PANICKED: AtomicBool = AtomicBool::new(false);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if info.to_string().contains("still data to read") {
            PANICKED.store(true, Ordering::SeqCst);
        }
        previous(info);
    }));

    #[handler]
    async fn body_len(req: &mut Request) -> String {
        match req.payload().await {
            Ok(bytes) => format!("accepted {}", bytes.len()),
            Err(_) => "refused".to_owned(),
        }
    }
    let server = listener(Router::new().post(body_len)).await;
    let connection = raw_connection(server.address).await;
    let _control = open_control(&connection, &[]).await;
    let (mut send, mut receive) = connection.open_bi().await.unwrap();
    let mut block = get_field_section(&[]);
    block[2] = 0xd4; // :method POST
    let mut bytes = frame(0x01, &block);
    // DATA frame header declaring 10 bytes, followed by 5.
    bytes.extend([0x00, 0x0a, b'h', b'e', b'l', b'l', b'o']);
    send.write_all(&bytes).await.unwrap();
    // Wait until the server has acknowledged the data before finishing the stream.
    tokio::time::sleep(Duration::from_millis(500)).await;
    send.finish().unwrap();
    let reply = timeout(DEADLINE, receive.read_to_end(1024 * 1024)).await;
    connection.close(0u32.into(), b"done");
    server.stop().await;
    let _ = std::panic::take_hook();
    let text = reply.ok().and_then(|r| r.ok()).map(|r| String::from_utf8_lossy(&r).into_owned());
    assert!(!PANICKED.load(Ordering::SeqCst), "the request task panicked on a truncated DATA frame");
    assert!(
        !text.is_some_and(|t| t.contains("accepted")),
        "a truncated DATA frame ended the body cleanly"
    );
}
