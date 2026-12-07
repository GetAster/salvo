#![no_main]
//! WebTransport over HTTP/3: extended CONNECT request parsing, incoming
//! unidirectional stream type and session ID, bidirectional stream signal and
//! session ID, and HTTP datagram headers.
//!
//! The first byte selects the sub-target so the binary links once.

#[path = "../src/h3_support.rs"]
mod h3_support;

use std::task::Poll;

use bytes::{Buf, Bytes};
use h3::frame::FrameStream;
use h3::fuzz_api::{AcceptProbe, HeaderField, Probe, decode_stateless};
use h3::proto::coding::{Decode, Encode};
use h3::proto::frame::{Frame, PayloadLen};
use h3::proto::headers::Header;
use h3::proto::stream::{StreamId, StreamType};
use h3::proto::varint::VarInt;
use h3::stream::BufRecvStream;
use h3::webtransport::SessionId;
use h3_datagram::datagram::Datagram;
use h3_support::{MockRecv, noop_cx, split_chunks, take};
use libfuzzer_sys::fuzz_target;

/// Raw QPACK field section -> request parts, the path a CONNECT takes.
fn connect_from_block(data: &[u8]) {
    let mut buf = Bytes::copy_from_slice(data);
    let Ok(decoded) = decode_stateless(&mut buf, 64 * 1024) else {
        return;
    };
    parse_request(decoded.fields);
}

/// Structured field list: names and values separated by 0x00 / 0x01 bytes, so
/// the fuzzer can reach pseudo-header combinations without a valid QPACK block.
fn connect_from_fields(data: &[u8]) {
    let mut fields = Vec::new();
    for line in data.split(|b| *b == 0x01).take(64) {
        let mut parts = line.splitn(2, |b| *b == 0x00);
        let name = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        fields.push(HeaderField::new(name.to_vec(), value.to_vec()));
    }
    parse_request(fields);
}

fn parse_request(fields: Vec<HeaderField>) {
    let Ok(header) = Header::try_from(fields) else {
        return;
    };
    if let Ok((method, uri, protocol, headers)) = header.into_request_parts() {
        // Touch what the CONNECT handler reads.
        let _ = (method.as_str(), uri.to_string(), headers.len());
        if let Some(protocol) = protocol {
            let _ = protocol == h3::ext::Protocol::WEB_TRANSPORT;
        }
    }
}

/// Incoming unidirectional stream: type, push or session ID, in chunks.
fn uni_stream(data: &[u8]) {
    let (shape, payload) = take(data, 4);
    let fin = shape.first().is_some_and(|b| b & 0x80 != 0);
    let recv = MockRecv::new(split_chunks(shape, payload), fin);
    let mut probe = AcceptProbe::new(recv);
    let mut cx = noop_cx();
    for _ in 0..64 {
        match probe.poll(&mut cx) {
            Probe::Pending => break,
            Probe::Resolved(accepted) => {
                // A WebTransport stream's session ID is the varint after the type.
                if let h3::fuzz_api::Accepted::WebTransportUni(id) = accepted {
                    assert!(id <= VarInt::MAX.into_inner());
                }
                break;
            }
            Probe::Ended | Probe::Error => break,
        }
    }
}

/// Bidirectional stream: the 0x41 signal plus session ID, then the stream body.
fn bidi_stream(data: &[u8]) {
    let (shape, payload) = take(data, 4);
    let fin = shape.first().is_some_and(|b| b & 0x80 != 0);
    let recv = MockRecv::new(split_chunks(shape, payload), fin);
    let mut stream: FrameStream<MockRecv, Bytes> = FrameStream::new(BufRecvStream::new(recv));
    let mut cx = noop_cx();
    if let Poll::Ready(Ok(Some(frame))) = stream.poll_next(&mut cx) {
        if let Frame::WebTransportStream(_) = frame {
            for _ in 0..4096 {
                match stream.poll_data(&mut cx) {
                    Poll::Ready(Ok(Some(_))) => {}
                    _ => break,
                }
            }
        } else if let Frame::Data(PayloadLen(_)) = frame {
            // not a WebTransport stream; the request path takes over
        }
    }
}

/// Header values that must round-trip, and the decoders that take raw varints.
fn primitives(data: &[u8]) {
    let mut buf = Bytes::copy_from_slice(data);
    let _ = StreamType::decode(&mut buf.clone());
    if let Ok(id) = SessionId::decode(&mut buf) {
        let mut out = Vec::new();
        id.encode(&mut out);
        let again = SessionId::decode(&mut Bytes::from(out)).expect("session id re-decodes");
        assert_eq!(id, again);
        let stream_id: StreamId = id.into();
        let _ = stream_id.is_request();
        let _ = stream_id + 1;
    }
    let mut buf = Bytes::copy_from_slice(data);
    if let Ok(v) = VarInt::decode(&mut buf) {
        let _ = StreamId::from(v).is_push();
    }
    let _ = SessionId::try_from(u64::from_le_bytes({
        let mut b = [0u8; 8];
        let n = data.len().min(8);
        b[..n].copy_from_slice(&data[..n]);
        b
    }));
}

/// HTTP datagram: quarter stream ID varint then payload.
fn datagram(data: &[u8]) {
    let buf = Bytes::copy_from_slice(data);
    if let Ok(d) = Datagram::decode(buf) {
        let id = d.stream_id();
        assert_eq!(id.into_inner() % 4, 0);
        let payload_len = d.payload().remaining();
        let encoded = d.encode();
        assert_eq!(encoded.remaining() >= payload_len, true);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, rest)) = data.split_first() else {
        return;
    };
    match selector % 7 {
        0 => connect_from_block(rest),
        1 => connect_from_fields(rest),
        2 => uni_stream(rest),
        3 => bidi_stream(rest),
        4 => primitives(rest),
        5 => datagram(rest),
        _ => connect_from_fields(rest),
    }
});
