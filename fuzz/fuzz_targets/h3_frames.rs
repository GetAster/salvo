#![no_main]
//! HTTP/3 frame, SETTINGS and QPACK field-section decode.
//!
//! The first byte selects the sub-target so the binary links once.

#[path = "../src/h3_support.rs"]
mod h3_support;

use std::task::Poll;

use bytes::{Buf, Bytes};
use h3::frame::FrameStream;
use h3::fuzz_api::{decode_stateless, settings_from_frame};
use h3::proto::frame::{Frame, FrameError, PayloadLen};
use h3::stream::BufRecvStream;
use h3_support::{MockRecv, noop_cx, split_chunks, take};
use libfuzzer_sys::fuzz_target;

fn contiguous_frames(data: &[u8]) {
    // Frame::decode over a contiguous buffer, as a loop until it stops.
    let mut buf = Bytes::copy_from_slice(data);
    for _ in 0..4096 {
        let before = buf.remaining();
        match Frame::decode(&mut buf) {
            Ok(Frame::Settings(settings)) => {
                let _ = settings_from_frame(&settings);
            }
            Ok(_) => {}
            Err(FrameError::Incomplete(_)) => break,
            Err(FrameError::UnknownFrame(_)) => {}
            Err(_) => break,
        }
        if buf.remaining() == before || !buf.has_remaining() {
            break;
        }
    }
}

fn frame_stream(data: &[u8], guarded: bool) {
    // FrameStream over a chunked stream: the decoder the request and control
    // streams use. `guarded` stops before the call that asserts an undrained
    // DATA payload; the unguarded mode mirrors the request body path, which
    // calls it after a body that ended early.
    let (shape, payload) = take(data, 4);
    let fin = shape.first().is_some_and(|b| b & 0x80 != 0);
    let chunks = split_chunks(shape, payload);
    let recv = MockRecv::new(chunks, fin);
    let mut stream: FrameStream<MockRecv, Bytes> = FrameStream::new(BufRecvStream::new(recv));
    let mut cx = noop_cx();
    for _ in 0..4096 {
        match stream.poll_next(&mut cx) {
            Poll::Ready(Ok(Some(Frame::Data(PayloadLen(len))))) => {
                let mut got = 0usize;
                for _ in 0..4096 {
                    match stream.poll_data(&mut cx) {
                        Poll::Ready(Ok(Some(chunk))) => got += chunk.remaining(),
                        _ => break,
                    }
                }
                if guarded && got != len {
                    break;
                }
            }
            Poll::Ready(Ok(Some(Frame::WebTransportStream(_)))) => {
                for _ in 0..4096 {
                    match stream.poll_data(&mut cx) {
                        Poll::Ready(Ok(Some(_))) => {}
                        _ => break,
                    }
                }
                break;
            }
            Poll::Ready(Ok(Some(Frame::Settings(settings)))) => {
                let _ = settings_from_frame(&settings);
            }
            Poll::Ready(Ok(Some(_))) => {}
            _ => break,
        }
    }
}

fn qpack_block(data: &[u8]) {
    let (head, block) = take(data, 8);
    let mut max = [0u8; 8];
    max[..head.len()].copy_from_slice(head);
    let max_size = u64::from_le_bytes(max);
    let mut buf = Bytes::copy_from_slice(block);
    if let Ok(decoded) = decode_stateless(&mut buf, max_size) {
        // The size accounting must stay within the cap it was given.
        assert!(decoded.mem_size <= max_size);
        let total: u64 = decoded.fields.iter().map(|f| f.mem_size() as u64).sum();
        assert_eq!(total, decoded.mem_size);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    match selector % 4 {
        0 => contiguous_frames(rest),
        1 => frame_stream(rest, true),
        2 => qpack_block(rest),
        // The unguarded mode panics on the truncated-DATA finding; keep it off
        // for long runs so the other paths keep getting explored.
        _ => frame_stream(rest, !cfg!(feature = "unguarded")),
    }
});
