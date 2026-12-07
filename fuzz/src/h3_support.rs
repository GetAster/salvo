//! Shared mock transport for the HTTP/3 fuzz targets.
//!
//! The mock is a receive stream that serves fuzzer-chosen chunks, then either
//! ends (FIN) or stays pending. It feeds the real `h3` stream, frame and
//! stream-type code, so the parsers see chunk boundaries the fuzzer picks.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use h3::quic::{RecvStream, StreamErrorIncoming, StreamId};

pub struct MockRecv {
    chunks: VecDeque<Bytes>,
    fin: bool,
}

impl MockRecv {
    pub fn new(chunks: Vec<Bytes>, fin: bool) -> Self {
        Self {
            chunks: chunks.into_iter().filter(|c| !c.is_empty()).collect(),
            fin,
        }
    }
}

impl RecvStream for MockRecv {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        match self.chunks.pop_front() {
            Some(chunk) => Poll::Ready(Ok(Some(chunk))),
            None if self.fin => Poll::Ready(Ok(None)),
            None => Poll::Pending,
        }
    }

    fn stop_sending(&mut self, _error_code: u64) {}

    fn recv_id(&self) -> StreamId {
        StreamId::try_from(0u64).unwrap()
    }
}

/// Splits `payload` into chunks. `shape` bytes pick the chunk sizes cyclically.
pub fn split_chunks(shape: &[u8], payload: &[u8]) -> Vec<Bytes> {
    let mut chunks = Vec::new();
    let mut rest = payload;
    let mut i = 0usize;
    while !rest.is_empty() {
        let size = match shape.get(i % shape.len().max(1)) {
            Some(b) => (*b as usize % 24) + 1,
            None => rest.len(),
        };
        let take = size.min(rest.len());
        chunks.push(Bytes::copy_from_slice(&rest[..take]));
        rest = &rest[take..];
        i += 1;
        if i > 4096 {
            chunks.push(Bytes::copy_from_slice(rest));
            break;
        }
    }
    chunks
}

pub fn noop_cx() -> Context<'static> {
    Context::from_waker(Waker::noop())
}

/// Reads `n` bytes off the front of `data`, returning (taken, rest).
pub fn take<'a>(data: &'a [u8], n: usize) -> (&'a [u8], &'a [u8]) {
    let n = n.min(data.len());
    data.split_at(n)
}
