//! HTTP/3 client and server
#![cfg_attr(not(fuzzing), deny(missing_docs))]
#![deny(clippy::self_named_module_files)]
#![allow(clippy::derive_partial_eq_without_eq)]

pub mod client;

mod config;
//pub mod error;
pub mod ext;
pub mod quic;

pub mod server;

//pub use error::Error;

mod buf;

mod shared_state;

#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
pub use shared_state::{ConnectionState, SharedState};

pub mod error;

#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
#[allow(missing_docs)]
pub mod connection;
#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
#[allow(missing_docs)]
pub mod frame;
#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
#[allow(missing_docs)]
pub mod proto;
#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
#[allow(missing_docs)]
pub mod stream;
#[cfg(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes")]
#[allow(missing_docs)]
pub mod webtransport;

#[cfg(not(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes"))]
mod connection;
#[cfg(not(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes"))]
mod frame;
#[cfg(not(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes"))]
mod proto;
#[cfg(not(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes"))]
mod stream;
#[cfg(not(feature = "i-implement-a-third-party-backend-and-opt-into-breaking-changes"))]
mod webtransport;

#[allow(dead_code)]
mod qpack;
#[cfg(test)]
mod tests;
#[cfg(test)]
extern crate self as h3;

/// Entry points the fuzz harness needs that are otherwise private.
#[cfg(fuzzing)]
#[allow(missing_docs)]
pub mod fuzz_api {
    use std::task::{Context, Poll};

    pub use crate::qpack::{decode_stateless, Decoded, DecoderError, HeaderField};

    /// The `Settings` a peer's SETTINGS frame turns into.
    pub fn settings_from_frame(settings: &crate::proto::frame::Settings) -> crate::config::Settings {
        settings.into()
    }

    /// What a pending unidirectional stream resolved to.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Accepted {
        Control,
        Push,
        Encoder,
        Decoder,
        WebTransportUni(u64),
        Unknown,
    }

    /// Outcome of polling the stream-type prefix of an incoming unidirectional stream.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Probe {
        Resolved(Accepted),
        Pending,
        Ended,
        Error,
    }

    pub struct AcceptProbe<S: crate::quic::RecvStream>(
        Option<crate::stream::AcceptRecvStream<S, bytes::Bytes>>,
    );

    impl<S: crate::quic::RecvStream> AcceptProbe<S> {
        pub fn new(stream: S) -> Self {
            Self(Some(crate::stream::AcceptRecvStream::new(stream)))
        }

        pub fn poll(&mut self, cx: &mut Context<'_>) -> Probe {
            use crate::stream::{AcceptedRecvStream as A, PollTypeError};
            let Some(inner) = self.0.as_mut() else {
                return Probe::Ended;
            };
            match inner.poll_type(cx) {
                Poll::Pending => Probe::Pending,
                Poll::Ready(Err(PollTypeError::EndOfStream)) => {
                    self.0 = None;
                    Probe::Ended
                }
                Poll::Ready(Err(_)) => {
                    self.0 = None;
                    Probe::Error
                }
                Poll::Ready(Ok(())) => {
                    let accepted = match self.0.take().unwrap().into_stream() {
                        A::Control(_) => Accepted::Control,
                        A::Push(_) => Accepted::Push,
                        A::Encoder(_) => Accepted::Encoder,
                        A::Decoder(_) => Accepted::Decoder,
                        A::WebTransportUni(id, _) => Accepted::WebTransportUni(id.into_inner()),
                        A::Unknown(_) => Accepted::Unknown,
                    };
                    Probe::Resolved(accepted)
                }
            }
        }
    }
}
