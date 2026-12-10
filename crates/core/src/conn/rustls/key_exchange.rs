//! TLS key-exchange policy for servers.
use std::io::{Error as IoError, Result as IoResult};
use std::sync::Arc;

use tokio_rustls::rustls::NamedGroup;
use tokio_rustls::rustls::crypto::{CryptoProvider, SupportedKxGroup};

/// Groups a [`KeyExchangePolicy::Require`] server accepts. A set, so further post-quantum groups
/// can join it without changing the policy's meaning.
const POST_QUANTUM_GROUPS: &[NamedGroup] = &[NamedGroup::X25519MLKEM768];

fn is_post_quantum(group: &dyn SupportedKxGroup) -> bool {
    POST_QUANTUM_GROUPS.contains(&group.name())
}

/// How a TLS server treats the post-quantum hybrid key exchange (`X25519MLKEM768`).
///
/// A rustls server picks the first group in the *client's* preference order that it also
/// supports, so the order of the server's groups never matters, only the set. The policy
/// therefore shapes the set:
///
/// - [`Prefer`](Self::Prefer): the provider's groups as they are. A client that offers the
///   hybrid gets it when the provider has it; clients that do not still connect.
/// - [`Require`](Self::Require): the hybrid is the only group. A client that offers nothing but
///   classical groups is refused with a `handshake_failure` alert. TLS 1.2 has no hybrid group,
///   so a TLS 1.2 client is refused too, even if the config's `tls_versions` still lists
///   TLS 1.2.
///
/// The policy applies to every handshake of the listener it configures, TCP and QUIC alike.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyExchangePolicy {
    /// Keep the provider's groups unchanged.
    #[default]
    Prefer,
    /// Accept only post-quantum hybrid groups.
    Require,
}

impl KeyExchangePolicy {
    /// Returns `provider` with its key-exchange groups shaped by this policy.
    ///
    /// `Prefer` returns `provider` itself: it never adds a group, so it cannot mix crypto
    /// backends in one provider. `Require` keeps only the post-quantum groups the provider
    /// already has and never adds one.
    ///
    /// # Errors
    ///
    /// `Require` fails when the provider has no post-quantum group, so a listener never starts
    /// with a policy it cannot honour.
    pub fn apply(self, provider: Arc<CryptoProvider>) -> IoResult<Arc<CryptoProvider>> {
        match self {
            Self::Prefer => Ok(provider),
            Self::Require => {
                if provider.kx_groups.iter().all(|group| is_post_quantum(*group)) {
                    return Self::non_empty(provider);
                }
                let mut shaped = (*provider).clone();
                shaped.kx_groups.retain(|group| is_post_quantum(*group));
                Self::non_empty(Arc::new(shaped))
            }
        }
    }

    fn non_empty(provider: Arc<CryptoProvider>) -> IoResult<Arc<CryptoProvider>> {
        if provider.kx_groups.is_empty() {
            return Err(IoError::other(
                "key exchange policy `Require` needs a post-quantum group (X25519MLKEM768), \
                 but the crypto provider has none; use the aws-lc-rs backend",
            ));
        }
        Ok(provider)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// The `ring` backend has no hybrid, so `Require` cannot be honoured; `Prefer` serves it
    /// unchanged.
    #[test]
    #[expect(deprecated, reason = "the ring provider is the backend with no post-quantum group")]
    fn ring_backend_cannot_honour_require() {
        let ring = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        KeyExchangePolicy::Require.apply(ring.clone()).unwrap_err();
        let prefer = KeyExchangePolicy::Prefer.apply(ring).unwrap();
        assert!(prefer.kx_groups.iter().all(|group| !is_post_quantum(*group)));
    }

    /// Handshakes and group sets that need the hybrid, which only the `aws-lc-rs` backend has.
    #[cfg(feature = "aws-lc-rs")]
    mod aws_lc {
        use std::io;
        use std::time::Duration;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        use tokio_rustls::TlsConnector;
        use tokio_rustls::rustls::crypto::aws_lc_rs::{self, kx_group};
        use tokio_rustls::rustls::pki_types::ServerName;
        use tokio_rustls::rustls::{
            AlertDescription, ClientConfig, Error as TlsError, NamedGroup, SupportedProtocolVersion,
        };

        use super::*;
        use crate::conn::rustls::{Keycert, RustlsConfig, read_trust_anchor};
        use crate::conn::{Accepted, Acceptor, Listener, TcpListener};

        /// Hang guard only: every handshake below ends by a signal well before it.
        const HANG_GUARD: Duration = Duration::from_secs(30);

        fn server_config(policy: KeyExchangePolicy) -> RustlsConfig {
            RustlsConfig::new(
                Keycert::new()
                    .cert(include_bytes!("../../../certs/cert.pem").as_slice())
                    .key(include_bytes!("../../../certs/key.pem").as_slice()),
            )
            .key_exchange(policy)
        }

        fn provider_with(groups: &[&'static dyn SupportedKxGroup]) -> Arc<CryptoProvider> {
            let mut provider = aws_lc_rs::default_provider();
            provider.kx_groups = groups.to_vec();
            Arc::new(provider)
        }

        /// The groups a browser-like client offers, hybrid first.
        fn hybrid_first() -> Arc<CryptoProvider> {
            provider_with(&[kx_group::X25519MLKEM768, kx_group::X25519])
        }

        fn x25519_only() -> Arc<CryptoProvider> {
            provider_with(&[kx_group::X25519])
        }

        fn client_tls(
            provider: Arc<CryptoProvider>,
            versions: &[&'static SupportedProtocolVersion],
        ) -> ClientConfig {
            ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(versions)
                .unwrap()
                .with_root_certificates(
                    read_trust_anchor(include_bytes!("../../../certs/chain.pem")).unwrap(),
                )
                .with_no_client_auth()
        }

        fn rustls_error(error: &io::Error) -> Option<&TlsError> {
            error.get_ref()?.downcast_ref::<TlsError>()
        }

        struct TcpOutcome {
            /// The client's view of the handshake: the negotiated group, or why it failed.
            client: io::Result<NamedGroup>,
            /// Whether the server completed the handshake and read the client's bytes.
            served: bool,
        }

        async fn tcp(
            policy: KeyExchangePolicy,
            client_provider: Arc<CryptoProvider>,
            versions: &[&'static SupportedProtocolVersion],
        ) -> TcpOutcome {
            let mut acceptor = TcpListener::new("127.0.0.1:0")
                .rustls(server_config(policy))
                .bind()
                .await;
            let addr = acceptor.holdings()[0].local_addr.clone().into_std().unwrap();
            let server = tokio::spawn(async move {
                let Accepted { mut stream, .. } = acceptor.accept(None).await.unwrap();
                stream.read_i32().await.is_ok_and(|value| value == 518)
            });

            let connector = TlsConnector::from(Arc::new(client_tls(client_provider, versions)));
            let stream = TcpStream::connect(addr).await.unwrap();
            let client = match connector
                .connect(ServerName::try_from("testserver.com").unwrap(), stream)
                .await
            {
                Ok(mut stream) => {
                    let group = stream.get_ref().1.negotiated_key_exchange_group().map(|g| g.name());
                    stream.write_i32(518).await.unwrap();
                    stream.flush().await.unwrap();
                    Ok(group.expect("a completed handshake has a group"))
                }
                Err(error) => Err(error),
            };
            let served = tokio::time::timeout(HANG_GUARD, server).await.unwrap().unwrap();
            TcpOutcome { client, served }
        }

        fn assert_refused(outcome: TcpOutcome) {
            let error = outcome.client.expect_err("the handshake must fail");
            assert!(
                matches!(
                    rustls_error(&error),
                    Some(TlsError::AlertReceived(AlertDescription::HandshakeFailure))
                ),
                "expected a handshake_failure alert, got {error:?}"
            );
            assert!(!outcome.served, "the server must not have served the client");
        }

        #[tokio::test]
        async fn tcp_prefer_negotiates_the_hybrid_with_a_hybrid_first_client() {
            let outcome = tcp(KeyExchangePolicy::Prefer, hybrid_first(), &[&tokio_rustls::rustls::version::TLS13]).await;
            assert_eq!(outcome.client.unwrap(), NamedGroup::X25519MLKEM768);
            assert!(outcome.served);
        }

        #[tokio::test]
        async fn tcp_prefer_serves_an_x25519_only_client() {
            let outcome = tcp(KeyExchangePolicy::Prefer, x25519_only(), &[&tokio_rustls::rustls::version::TLS13]).await;
            assert_eq!(outcome.client.unwrap(), NamedGroup::X25519);
            assert!(outcome.served);
        }

        #[tokio::test]
        async fn tcp_require_negotiates_the_hybrid_with_a_hybrid_first_client() {
            let outcome = tcp(KeyExchangePolicy::Require, hybrid_first(), &[&tokio_rustls::rustls::version::TLS13]).await;
            assert_eq!(outcome.client.unwrap(), NamedGroup::X25519MLKEM768);
            assert!(outcome.served);
        }

        #[tokio::test]
        async fn tcp_require_refuses_an_x25519_only_client() {
            assert_refused(
                tcp(KeyExchangePolicy::Require, x25519_only(), &[&tokio_rustls::rustls::version::TLS13]).await,
            );
        }

        /// A client that lists X25519 first sends only an X25519 share; the server asks for the
        /// hybrid with a HelloRetryRequest when it is the only group left.
        #[tokio::test]
        async fn tcp_require_retries_a_client_whose_first_share_is_classical() {
            let provider = provider_with(&[kx_group::X25519, kx_group::X25519MLKEM768]);
            let outcome = tcp(KeyExchangePolicy::Require, provider, &[&tokio_rustls::rustls::version::TLS13]).await;
            assert_eq!(outcome.client.unwrap(), NamedGroup::X25519MLKEM768);
            assert!(outcome.served);
        }

        #[cfg(feature = "tls12")]
        #[tokio::test]
        async fn tls12_is_served_under_prefer_and_refused_under_require() {
            let versions: &[&SupportedProtocolVersion] = &[&tokio_rustls::rustls::version::TLS12];
            let served = tcp(KeyExchangePolicy::Prefer, hybrid_first(), versions).await;
            assert_eq!(served.client.unwrap(), NamedGroup::X25519);
            assert_refused(tcp(KeyExchangePolicy::Require, hybrid_first(), versions).await);
        }

        #[test]
        fn prefer_returns_the_provider_unchanged() {
            for before in [hybrid_first(), x25519_only()] {
                let after = KeyExchangePolicy::Prefer.apply(before.clone()).unwrap();
                assert!(Arc::ptr_eq(&before, &after));
            }
        }

        #[test]
        fn require_keeps_only_the_hybrid() {
            let provider = KeyExchangePolicy::Require.apply(hybrid_first()).unwrap();
            let names: Vec<_> = provider.kx_groups.iter().map(|group| group.name()).collect();
            assert_eq!(names, [NamedGroup::X25519MLKEM768]);
        }

        #[test]
        fn require_fails_when_the_provider_has_no_hybrid() {
            let error = KeyExchangePolicy::Require.apply(x25519_only()).unwrap_err();
            assert!(error.to_string().contains("X25519MLKEM768"), "{error}");
            assert!(provider_with(&[]).kx_groups.is_empty());
            KeyExchangePolicy::Require.apply(provider_with(&[])).unwrap_err();
        }

        #[cfg(feature = "quinn")]
        mod quic {
            use super::*;
            use crate::proto::quinn::crypto::rustls::{HandshakeData, QuicClientConfig};
            use crate::proto::quinn::{ClientConfig as QuicClient, ConnectionError, Endpoint};

            async fn quic(
                policy: KeyExchangePolicy,
                client_provider: Arc<CryptoProvider>,
            ) -> Result<NamedGroup, ConnectionError> {
                let server_config = server_config(policy).build_quinn_config().unwrap();
                let server = Endpoint::server(server_config, ([127, 0, 0, 1], 0).into()).unwrap();
                let addr = server.local_addr().unwrap();
                let accepting = tokio::spawn(async move {
                    // Keep the connection alive until the client has read its handshake data.
                    let incoming = server.accept().await.unwrap();
                    if let Ok(connection) = incoming.await {
                        let _ = connection.closed().await;
                    }
                    server.wait_idle().await;
                });

                let mut tls = client_tls(client_provider, &[&tokio_rustls::rustls::version::TLS13]);
                tls.alpn_protocols = vec![b"h3".to_vec()];
                let crypto = QuicClientConfig::try_from(tls).unwrap();
                let client = Endpoint::client(([127, 0, 0, 1], 0).into()).unwrap();
                client.set_default_client_config(QuicClient::new(Arc::new(crypto)));
                let outcome = tokio::time::timeout(
                    HANG_GUARD,
                    client.connect(addr, "testserver.com").unwrap(),
                )
                .await
                .unwrap();
                let group = outcome.map(|connection| {
                    let data = connection
                        .handshake_data()
                        .unwrap()
                        .downcast::<HandshakeData>()
                        .unwrap();
                    connection.close(0u32.into(), b"done");
                    data.negotiated_key_exchange_group
                        .expect("a completed handshake has a group")
                });
                client.wait_idle().await;
                tokio::time::timeout(HANG_GUARD, accepting).await.unwrap().unwrap();
                group
            }

            fn assert_refused(outcome: Result<NamedGroup, ConnectionError>) {
                let error = outcome.expect_err("the handshake must fail");
                let ConnectionError::ConnectionClosed(close) = &error else {
                    panic!("expected the server's close, got {error:?}");
                };
                // QUIC carries a TLS alert as 0x100 plus the alert code; 40 is handshake_failure.
                assert_eq!(
                    u64::from(close.error_code),
                    0x100 + u64::from(u8::from(AlertDescription::HandshakeFailure)),
                    "{error:?}"
                );
            }

            #[tokio::test]
            async fn quic_prefer_negotiates_the_hybrid_with_a_hybrid_first_client() {
                let group = quic(KeyExchangePolicy::Prefer, hybrid_first()).await.unwrap();
                assert_eq!(group, NamedGroup::X25519MLKEM768);
            }

            #[tokio::test]
            async fn quic_prefer_serves_an_x25519_only_client() {
                let group = quic(KeyExchangePolicy::Prefer, x25519_only()).await.unwrap();
                assert_eq!(group, NamedGroup::X25519);
            }

            #[tokio::test]
            async fn quic_require_negotiates_the_hybrid_with_a_hybrid_first_client() {
                let group = quic(KeyExchangePolicy::Require, hybrid_first()).await.unwrap();
                assert_eq!(group, NamedGroup::X25519MLKEM768);
            }

            #[tokio::test]
            async fn quic_require_refuses_an_x25519_only_client() {
                assert_refused(quic(KeyExchangePolicy::Require, x25519_only()).await);
            }
        }
    }
}
