//! Transport capabilities and TLS negotiation determine the reachable HTTP parser.
#![cfg(all(
    feature = "server",
    feature = "server-handle",
    feature = "http1",
    feature = "http2"
))]

use std::io;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Empty;
use hyper_util::rt::{TokioExecutor, TokioIo};
use salvo_core::conn::Acceptor;
use salvo_core::prelude::*;

#[handler]
async fn ok() -> &'static str {
    "ok"
}

async fn request<S>(stream: S, h2: bool) -> io::Result<hyper::Response<hyper::body::Incoming>>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::time::timeout(Duration::from_secs(3), async move {
        let message = hyper::Request::get("https://testserver.com/")
            .body(Empty::<Bytes>::new())
            .unwrap();
        if h2 {
            let (mut sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                    .await
                    .map_err(io::Error::other)?;
            let task = tokio::spawn(connection);
            let result = sender.send_request(message).await.map_err(io::Error::other);
            task.abort();
            result
        } else {
            let (mut sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(stream))
                    .await
                    .map_err(io::Error::other)?;
            let task = tokio::spawn(connection);
            let result = sender.send_request(message).await.map_err(io::Error::other);
            task.abort();
            result
        }
    })
    .await
    .map_err(io::Error::other)?
}

#[tokio::test]
async fn cleartext_http2_follows_the_feature_and_advertised_capabilities() {
    let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
    assert_eq!(
        acceptor.holdings()[0]
            .http_versions
            .contains(&salvo_core::http::Version::HTTP_2),
        cfg!(feature = "http2-cleartext")
    );
    let address = acceptor.local_addr().unwrap();
    let server = Server::new(acceptor);
    let handle = server.handle();
    let task = tokio::spawn(server.serve(Router::new().get(ok)));
    let response = request(tokio::net::TcpStream::connect(address).await.unwrap(), true).await;
    if cfg!(feature = "http2-cleartext") {
        assert_eq!(response.unwrap().status(), StatusCode::OK);
    } else {
        assert!(response.is_err());
    }
    assert_eq!(
        request(
            tokio::net::TcpStream::connect(address).await.unwrap(),
            false
        )
        .await
        .unwrap()
        .status(),
        StatusCode::OK
    );
    handle.stop_forceful();
    task.await.unwrap();
}

#[cfg(feature = "rustls")]
mod tls {
    use std::sync::Arc;

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    use salvo_core::conn::rustls::{Keycert, RustlsConfig, default_crypto_provider};

    use super::*;

    fn identity() -> Keycert {
        Keycert::new()
            .cert(include_bytes!("../certs/cert.pem").as_slice())
            .key(include_bytes!("../certs/key.pem").as_slice())
    }
    fn client(protocols: Vec<Vec<u8>>) -> tokio_rustls::TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(include_bytes!("../certs/chain.pem")) {
            roots.add(cert.unwrap()).unwrap();
        }
        let mut config = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = protocols;
        tokio_rustls::TlsConnector::from(Arc::new(config))
    }

    #[tokio::test]
    async fn alpn_cannot_be_changed_by_sending_another_http_preface() {
        for (protocol, h2) in [(b"http/1.1".as_slice(), false), (b"h2".as_slice(), true)] {
            let acceptor = TcpListener::new("127.0.0.1:0")
                .rustls(RustlsConfig::new(identity()).alpn_protocols(vec![protocol.to_vec()]))
                .bind()
                .await;
            let address = acceptor.holdings()[0]
                .local_addr
                .clone()
                .into_std()
                .unwrap();
            let server = Server::new(acceptor);
            let handle = server.handle();
            let task = tokio::spawn(server.serve(Router::new().get(ok)));
            for compatible in [false, true] {
                let stream = client(vec![protocol.to_vec()])
                    .connect(
                        ServerName::try_from("testserver.com").unwrap(),
                        tokio::net::TcpStream::connect(address).await.unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(stream.get_ref().1.alpn_protocol(), Some(protocol));
                let response = request(stream, if compatible { h2 } else { !h2 }).await;
                if compatible {
                    assert_eq!(response.unwrap().status(), StatusCode::OK);
                } else {
                    assert!(response.is_err());
                }
            }
            handle.stop_forceful();
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn configured_sni_domains_are_case_insensitive() {
        let acceptor = TcpListener::new("127.0.0.1:0")
            .rustls(RustlsConfig::new(None).keycert("TESTSERVER.COM", identity()))
            .bind()
            .await;
        let address = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let task = tokio::spawn(server.serve(Router::new().get(ok)));
        let stream = client(vec![b"http/1.1".to_vec()])
            .connect(
                ServerName::try_from("testserver.com").unwrap(),
                tokio::net::TcpStream::connect(address).await.unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            request(stream, false).await.unwrap().status(),
            StatusCode::OK
        );
        handle.stop_forceful();
        task.await.unwrap();
    }

    #[cfg(feature = "quinn")]
    #[tokio::test]
    async fn quic_uses_the_bound_port_and_only_advertises_supported_http3() {
        let config: rustls::ServerConfig = RustlsConfig::new(identity()).try_into().unwrap();
        assert!(
            !config
                .alpn_protocols
                .iter()
                .any(|protocol| protocol == b"h3")
        );
        let acceptor = TcpListener::new("127.0.0.1:0")
            .join(QuinnListener::new(
                RustlsConfig::new(identity()),
                "127.0.0.1:0",
            ))
            .bind()
            .await;
        let tcp = acceptor.holdings()[0]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        let udp = acceptor.holdings()[1]
            .local_addr
            .clone()
            .into_std()
            .unwrap();
        assert_ne!(udp.port(), 0);
        let server = Server::new(acceptor);
        let handle = server.handle();
        let task = tokio::spawn(server.serve(Router::new().get(ok)));
        let response = request(tokio::net::TcpStream::connect(tcp).await.unwrap(), false)
            .await
            .unwrap();
        assert_eq!(
            response.headers()["alt-svc"],
            format!("h3=\":{}\"; ma=2592000", udp.port())
        );
        handle.stop_forceful();
        task.await.unwrap();
    }
}

// ---------------------------------------------------------------------------
// Limits on the HTTP/1 and HTTP/2 parsers, at the defaults `Server::new` ships.
// ---------------------------------------------------------------------------
mod limits {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[handler]
    async fn payload_len(req: &mut Request) -> String {
        match req.payload().await {
            Ok(bytes) => format!("accepted {}", bytes.len()),
            Err(_) => "refused".to_owned(),
        }
    }

    async fn serve() -> (std::net::SocketAddr, salvo_core::server::ServerHandle, tokio::task::JoinHandle<()>) {
        let acceptor = TcpListener::new("127.0.0.1:0").bind().await;
        let address = acceptor.local_addr().unwrap();
        let server = Server::new(acceptor);
        let handle = server.handle();
        let router = Router::new().get(ok).post(payload_len);
        let task = tokio::spawn(server.serve(router));
        (address, handle, task)
    }

    /// Sends `bytes` and returns what the server answered before it closed or went quiet.
    async fn exchange(address: std::net::SocketAddr, bytes: Vec<u8>) -> String {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut read, mut write) = stream.split();
        let sending = async {
            let _ = write.write_all(&bytes).await;
        };
        let receiving = async {
            let mut out = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match tokio::time::timeout(Duration::from_secs(2), read.read(&mut buf)).await {
                    Ok(Ok(n)) if n > 0 => out.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            out
        };
        let (_, out) = tokio::join!(sending, receiving);
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Limit: HTTP/1 header section. hyper's default read buffer is 8192 + 4096 * 100 bytes.
    #[tokio::test]
    async fn limit_http1_header_section_size() {
        let (address, handle, task) = serve().await;
        let mut request = b"GET / HTTP/1.1\r\nHost: x\r\nX-Large: ".to_vec();
        request.extend(std::iter::repeat_n(b'a', 1024 * 1024));
        request.extend_from_slice(b"\r\n\r\n");
        let reply = exchange(address, request).await;
        handle.stop_forceful();
        let _ = task.await;
        assert!(!reply.starts_with("HTTP/1.1 200"), "a 1 MiB header was accepted");
    }

    /// Limit: HTTP/1 header count. hyper parses at most 100 headers.
    #[tokio::test]
    async fn limit_http1_header_count() {
        let (address, handle, task) = serve().await;
        let mut request = b"GET / HTTP/1.1\r\nHost: x\r\n".to_vec();
        for i in 0..150 {
            request.extend_from_slice(format!("X-{i}: v\r\n").as_bytes());
        }
        request.extend_from_slice(b"\r\n");
        let reply = exchange(address, request).await;
        handle.stop_forceful();
        let _ = task.await;
        assert!(!reply.starts_with("HTTP/1.1 200"), "150 headers were accepted");
    }

    /// Limit: request body through `Request::payload`: 64 KiB by default.
    #[tokio::test]
    async fn limit_http1_request_body_payload_default() {
        let (address, handle, task) = serve().await;
        let body = vec![b'x'; 1024 * 1024];
        let mut request =
            format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        request.extend(body);
        let reply = exchange(address, request).await;
        handle.stop_forceful();
        let _ = task.await;
        assert!(!reply.contains("accepted"), "a 1 MiB body passed payload(): {reply}");
    }

    /// Limit: HTTP/1 request line / URI length, which shares the header read buffer.
    #[tokio::test]
    async fn limit_http1_request_target_length() {
        let (address, handle, task) = serve().await;
        let mut request = b"GET /".to_vec();
        request.extend(std::iter::repeat_n(b'a', 1024 * 1024));
        request.extend_from_slice(b" HTTP/1.1\r\nHost: x\r\n\r\n");
        let reply = exchange(address, request).await;
        handle.stop_forceful();
        let _ = task.await;
        assert!(!reply.starts_with("HTTP/1.1 200"), "a 1 MiB request target was accepted");
    }

    /// Reads the server's initial HTTP/2 SETTINGS and returns (identifier, value) pairs.
    async fn h2_server_settings(address: std::net::SocketAddr) -> Vec<(u16, u32)> {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        hello.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]); // empty SETTINGS
        stream.write_all(&hello).await.unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while out.len() < 9 + 128 && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => out.extend_from_slice(&buf[..n]),
                _ => break,
            }
            if out.len() >= 9 {
                let len = u32::from_be_bytes([0, out[0], out[1], out[2]]) as usize;
                if out[3] == 4 && out.len() >= 9 + len {
                    break;
                }
            }
        }
        assert!(out.len() >= 9 && out[3] == 4, "no SETTINGS frame from the server");
        let len = u32::from_be_bytes([0, out[0], out[1], out[2]]) as usize;
        out[9..9 + len]
            .chunks_exact(6)
            .map(|c| (u16::from_be_bytes([c[0], c[1]]), u32::from_be_bytes([c[2], c[3], c[4], c[5]])))
            .collect()
    }

    /// Limit: HTTP/2 concurrent streams. hyper advertises SETTINGS_MAX_CONCURRENT_STREAMS = 200.
    #[cfg(feature = "http2-cleartext")]
    #[tokio::test]
    async fn limit_http2_concurrent_streams_advertised() {
        let (address, handle, task) = serve().await;
        let settings = h2_server_settings(address).await;
        handle.stop_forceful();
        let _ = task.await;
        let value = settings.iter().find(|(id, _)| *id == 3).map(|(_, v)| *v);
        assert!(matches!(value, Some(v) if v <= 256), "MAX_CONCURRENT_STREAMS = {value:?}");
    }

    /// Limit: HTTP/2 header list. hyper advertises SETTINGS_MAX_HEADER_LIST_SIZE = 16 KiB.
    #[cfg(feature = "http2-cleartext")]
    #[tokio::test]
    async fn limit_http2_header_list_size_advertised() {
        let (address, handle, task) = serve().await;
        let settings = h2_server_settings(address).await;
        handle.stop_forceful();
        let _ = task.await;
        let value = settings.iter().find(|(id, _)| *id == 6).map(|(_, v)| *v);
        assert!(matches!(value, Some(v) if v <= 64 * 1024), "MAX_HEADER_LIST_SIZE = {value:?}");
    }

    /// Limit: an over-limit HTTP/2 header block is refused, not just advertised against.
    /// The client below ignores the advertised limit by sending the block as raw frames.
    #[cfg(feature = "http2-cleartext")]
    #[tokio::test]
    async fn limit_http2_oversized_header_block_refused() {
        let (address, handle, task) = serve().await;
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut bytes = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        // HEADERS (no END_HEADERS) then CONTINUATION frames carrying 1 MiB of literal header value.
        let mut block = vec![0x82, 0x84, 0x86, 0x41, 0x01, b'x']; // :method GET, :path /, :scheme http, :authority x
        block.extend_from_slice(&[0x40, 0x07]);
        block.extend_from_slice(b"x-large");
        let value_len = 1024 * 1024usize;
        // value length as HPACK integer with 7-bit prefix
        let mut n = value_len - 127;
        block.push(127);
        while n >= 128 {
            block.push((n % 128) as u8 | 128);
            n /= 128;
        }
        block.push(n as u8);
        let first = block.len().min(16000);
        let header = |len: usize, kind: u8, flags: u8| {
            let mut h = (len as u32).to_be_bytes()[1..].to_vec();
            h.extend_from_slice(&[kind, flags, 0, 0, 0, 1]);
            h
        };
        bytes.extend(header(block.len(), 1, 0));
        bytes.extend(&block);
        let mut remaining = value_len;
        while remaining > 0 {
            let chunk = remaining.min(16000);
            remaining -= chunk;
            bytes.extend(header(chunk, 9, if remaining == 0 { 4 } else { 0 }));
            bytes.extend(std::iter::repeat_n(b'a', chunk));
        }
        let _ = first;
        let _ = stream.write_all(&bytes).await;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => out.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        handle.stop_forceful();
        let _ = task.await;
        // A refusal is a GOAWAY (type 7), RST_STREAM (type 3) or a 431 HEADERS reply; a 200 would
        // carry the "ok" body in a DATA frame (type 0).
        assert!(!out.windows(2).any(|w| w == b"ok"), "a 1 MiB HTTP/2 header block reached the handler");
        let mut kinds = Vec::new();
        let mut at = 0;
        while at + 9 <= out.len() {
            kinds.push(out[at + 3]);
            at += 9 + u32::from_be_bytes([0, out[at], out[at + 1], out[at + 2]]) as usize;
        }
        assert!(
            kinds.iter().any(|k| *k == 3 || *k == 7),
            "the server answered the oversized block with neither RST_STREAM nor GOAWAY: frames {kinds:?}"
        );
    }
}
