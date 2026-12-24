// SPDX-License-Identifier: MIT OR Apache-2.0
//! Capability-gated trace records: the client's subscribe message and the
//! server's one-record-per-echo payload.
//!
//! `TRACE_SUBSCRIBE` (0x08) travels on the feedback stream as a TLV
//! `[0x08][len 1][on]`, `on` 0 or 1 ([`TraceSubscribe`]).
//!
//! `TRACE_RECORD` (0x03) travels on the server's return half of that stream
//! as `[0x03][len u16 LE][payload]`. The payload is
//! `[frame_seq u32 LE][field u8][len u8][value]...`, little-endian. Unknown
//! fields are skipped by their length and a longer known field is read for
//! its known prefix (append-only growth, like `FRAME_INFO`). All values are
//! bounded; decoding never panics.

use thiserror::Error;

pub use crate::feedback_stream::TRACE_SUBSCRIBE_MSG_TYPE;
pub use crate::stats::SERVER_MSG_TRACE_RECORD;

/// Body length of a TRACE_SUBSCRIBE.
pub const TRACE_SUBSCRIBE_BODY_LEN: usize = 1;
/// Total encoded length of a TRACE_SUBSCRIBE (header plus body).
pub const TRACE_SUBSCRIBE_SIZE: usize = 3 + TRACE_SUBSCRIBE_BODY_LEN;

/// `input_echo`: the client's `client_time_us` of the echoed input.
pub const TRACE_FIELD_INPUT_ECHO: u8 = 0x01;
/// `echo_source`: 0 the library's heuristic, 1 the embedder named the frame.
pub const TRACE_FIELD_ECHO_SOURCE: u8 = 0x02;
/// `capture_us`: server monotonic capture timestamp, wrapping u32.
pub const TRACE_FIELD_CAPTURE_US: u8 = 0x03;
/// `stages`: u32 x 2, microseconds (inject to capture start; capture start to
/// FRAME_INFO built).
pub const TRACE_FIELD_STAGES: u8 = 0x04;
/// `capture_done_us`: duration from capture start to capture done.
pub const TRACE_FIELD_CAPTURE_DONE_US: u8 = 0x05;
/// `analyze_us`: duration of GPU analyze/classify.
pub const TRACE_FIELD_ANALYZE_US: u8 = 0x06;
/// `encode_us`: duration of encode.
pub const TRACE_FIELD_ENCODE_US: u8 = 0x07;
/// `pack_us`: duration of pack/FEC block.
pub const TRACE_FIELD_PACK_US: u8 = 0x08;
/// `send_us`: duration from queue to send.
pub const TRACE_FIELD_SEND_US: u8 = 0x09;
/// `bundle_seq`: the bundle that carried the frame, when known.
pub const TRACE_FIELD_BUNDLE_SEQ: u8 = 0x0A;

/// The trace-record field namespace: the one registry. Dense from 0x01,
/// 0x00 invalid. A new field is added here and to the codec below.
pub const TRACE_RECORD_FIELDS: &[(u8, &str)] = &[
    (TRACE_FIELD_INPUT_ECHO, "input_echo"),
    (TRACE_FIELD_ECHO_SOURCE, "echo_source"),
    (TRACE_FIELD_CAPTURE_US, "capture_us"),
    (TRACE_FIELD_STAGES, "stages"),
    (TRACE_FIELD_CAPTURE_DONE_US, "capture_done_us"),
    (TRACE_FIELD_ANALYZE_US, "analyze_us"),
    (TRACE_FIELD_ENCODE_US, "encode_us"),
    (TRACE_FIELD_PACK_US, "pack_us"),
    (TRACE_FIELD_SEND_US, "send_us"),
    (TRACE_FIELD_BUNDLE_SEQ, "bundle_seq"),
];

/// Bytes of the mandatory leading `frame_seq`.
pub const TRACE_RECORD_FRAME_SEQ_LEN: usize = 4;
/// Bytes in one field's `[field u8][len u8]` header.
pub const TRACE_RECORD_FIELD_HEADER_LEN: usize = 2;
/// Largest accepted trace-record payload. Every defined field with a full
/// value is far below this; a longer payload is rejected rather than walked.
pub const TRACE_RECORD_MAX_PAYLOAD: usize = 128;

/// Why a trace message or record did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TraceWireError {
    #[error("trace message truncated")]
    Truncated,
    #[error("trace record over its size limit")]
    TooLong,
    #[error("trace field {field:#04x} is {got} bytes, not {want}")]
    BadFieldLength { field: u8, want: u8, got: u8 },
    #[error("trace subscribe `on` is neither 0 nor 1")]
    BadMessage,
}

/// `[0x08][len 1][on]`: ask the server to start or stop trace records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceSubscribe {
    pub on: bool,
}

impl TraceSubscribe {
    /// Append the whole message, header included.
    pub fn encode(&self, out: &mut Vec<u8>) {
        crate::stream::write_tlv(out, TRACE_SUBSCRIBE_MSG_TYPE, &[u8::from(self.on)]);
    }

    /// Decode a body: `[on u8]`, 0 or 1. Trailing bytes inside `len` are the
    /// message's own future fields and are ignored.
    pub fn decode_body(body: &[u8]) -> Result<Self, TraceWireError> {
        match body.first() {
            None => Err(TraceWireError::Truncated),
            Some(0) => Ok(Self { on: false }),
            Some(1) => Ok(Self { on: true }),
            Some(_) => Err(TraceWireError::BadMessage),
        }
    }
}

/// The plain-data server trace record for one echoed input/frame. Phase 1
/// fills the echo fields; the finer stage durations stay `None` until Phase 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ServerTraceRecord {
    pub frame_seq: u32,
    pub input_echo: u32,
    pub echo_source: u8,
    pub capture_us: u32,
    pub stages: [u32; 2],
    pub capture_done_us: Option<u32>,
    pub analyze_us: Option<u32>,
    pub encode_us: Option<u32>,
    pub pack_us: Option<u32>,
    pub send_us: Option<u32>,
    pub bundle_seq: Option<u32>,
}

/// One `TRACE_RECORD` payload (`frame_seq` plus TLV fields). Every field is
/// `None` when not on the wire; [`Self::from_record`] fills the fields this
/// build sends and [`Self::into_record`] defaults missing ones to zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TraceRecordWire {
    pub frame_seq: u32,
    pub input_echo: Option<u32>,
    pub echo_source: Option<u8>,
    pub capture_us: Option<u32>,
    pub stages: Option<[u32; 2]>,
    pub capture_done_us: Option<u32>,
    pub analyze_us: Option<u32>,
    pub encode_us: Option<u32>,
    pub pack_us: Option<u32>,
    pub send_us: Option<u32>,
    pub bundle_seq: Option<u32>,
}

fn put_field(out: &mut Vec<u8>, field: u8, value: &[u8]) {
    out.push(field);
    out.push(value.len() as u8);
    out.extend_from_slice(value);
}

impl TraceRecordWire {
    /// Build the wire form of a server record, sending every populated field.
    pub fn from_record(record: &ServerTraceRecord) -> Self {
        Self {
            frame_seq: record.frame_seq,
            input_echo: Some(record.input_echo),
            echo_source: Some(record.echo_source),
            capture_us: Some(record.capture_us),
            stages: Some(record.stages),
            capture_done_us: record.capture_done_us,
            analyze_us: record.analyze_us,
            encode_us: record.encode_us,
            pack_us: record.pack_us,
            send_us: record.send_us,
            bundle_seq: record.bundle_seq,
        }
    }

    /// Convert a decoded payload to the caller-facing record. Missing fields
    /// default to zero (a partial/older sender never invents a duration).
    pub fn into_record(self) -> ServerTraceRecord {
        ServerTraceRecord {
            frame_seq: self.frame_seq,
            input_echo: self.input_echo.unwrap_or(0),
            echo_source: self.echo_source.unwrap_or(0),
            capture_us: self.capture_us.unwrap_or(0),
            stages: self.stages.unwrap_or([0, 0]),
            capture_done_us: self.capture_done_us,
            analyze_us: self.analyze_us,
            encode_us: self.encode_us,
            pack_us: self.pack_us,
            send_us: self.send_us,
            bundle_seq: self.bundle_seq,
        }
    }

    /// Append the payload (`frame_seq` + TLV fields, no frame header).
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame_seq.to_le_bytes());
        if let Some(v) = self.input_echo {
            put_field(out, TRACE_FIELD_INPUT_ECHO, &v.to_le_bytes());
        }
        if let Some(v) = self.echo_source {
            put_field(out, TRACE_FIELD_ECHO_SOURCE, &[v]);
        }
        if let Some(v) = self.capture_us {
            put_field(out, TRACE_FIELD_CAPTURE_US, &v.to_le_bytes());
        }
        if let Some([a, b]) = self.stages {
            let mut v = [0u8; 8];
            v[..4].copy_from_slice(&a.to_le_bytes());
            v[4..].copy_from_slice(&b.to_le_bytes());
            put_field(out, TRACE_FIELD_STAGES, &v);
        }
        if let Some(v) = self.capture_done_us {
            put_field(out, TRACE_FIELD_CAPTURE_DONE_US, &v.to_le_bytes());
        }
        if let Some(v) = self.analyze_us {
            put_field(out, TRACE_FIELD_ANALYZE_US, &v.to_le_bytes());
        }
        if let Some(v) = self.encode_us {
            put_field(out, TRACE_FIELD_ENCODE_US, &v.to_le_bytes());
        }
        if let Some(v) = self.pack_us {
            put_field(out, TRACE_FIELD_PACK_US, &v.to_le_bytes());
        }
        if let Some(v) = self.send_us {
            put_field(out, TRACE_FIELD_SEND_US, &v.to_le_bytes());
        }
        if let Some(v) = self.bundle_seq {
            put_field(out, TRACE_FIELD_BUNDLE_SEQ, &v.to_le_bytes());
        }
    }

    /// The whole server-frame bytes, `[0x03][len u16 LE][payload]`, or
    /// [`TraceWireError::TooLong`] if a caller built an over-limit wire.
    pub fn try_encode_frame(&self) -> Result<Vec<u8>, TraceWireError> {
        let mut payload = Vec::new();
        self.encode_payload(&mut payload);
        if payload.len() > TRACE_RECORD_MAX_PAYLOAD {
            return Err(TraceWireError::TooLong);
        }
        let mut out = Vec::with_capacity(3 + payload.len());
        out.push(SERVER_MSG_TRACE_RECORD);
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// [`Self::try_encode_frame`] for a record within the limits.
    ///
    /// # Panics
    /// When the payload exceeds [`TRACE_RECORD_MAX_PAYLOAD`].
    pub fn encode_frame(&self) -> Vec<u8> {
        self.try_encode_frame()
            .expect("trace record is within the wire limits")
    }

    /// Decode a payload (bytes after the 3-byte server frame header).
    pub fn decode_payload(payload: &[u8]) -> Result<Self, TraceWireError> {
        if payload.len() > TRACE_RECORD_MAX_PAYLOAD {
            return Err(TraceWireError::TooLong);
        }
        if payload.len() < TRACE_RECORD_FRAME_SEQ_LEN {
            return Err(TraceWireError::Truncated);
        }
        let frame_seq = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let mut out = Self {
            frame_seq,
            ..Self::default()
        };
        let mut rest = &payload[TRACE_RECORD_FRAME_SEQ_LEN..];
        while !rest.is_empty() {
            let [field, len, tail @ ..] = rest else {
                return Err(TraceWireError::Truncated);
            };
            let len_us = usize::from(*len);
            if tail.len() < len_us {
                return Err(TraceWireError::Truncated);
            }
            let (value, next) = tail.split_at(len_us);
            let want = |want: u8| {
                if *len >= want {
                    Ok(())
                } else {
                    Err(TraceWireError::BadFieldLength {
                        field: *field,
                        want,
                        got: *len,
                    })
                }
            };
            let u32_at =
                |i: usize| u32::from_le_bytes([value[i], value[i + 1], value[i + 2], value[i + 3]]);
            match *field {
                TRACE_FIELD_INPUT_ECHO => {
                    want(4)?;
                    out.input_echo = Some(u32_at(0));
                }
                TRACE_FIELD_ECHO_SOURCE => {
                    want(1)?;
                    out.echo_source = Some(value[0]);
                }
                TRACE_FIELD_CAPTURE_US => {
                    want(4)?;
                    out.capture_us = Some(u32_at(0));
                }
                TRACE_FIELD_STAGES => {
                    want(8)?;
                    out.stages = Some([u32_at(0), u32_at(4)]);
                }
                TRACE_FIELD_CAPTURE_DONE_US => {
                    want(4)?;
                    out.capture_done_us = Some(u32_at(0));
                }
                TRACE_FIELD_ANALYZE_US => {
                    want(4)?;
                    out.analyze_us = Some(u32_at(0));
                }
                TRACE_FIELD_ENCODE_US => {
                    want(4)?;
                    out.encode_us = Some(u32_at(0));
                }
                TRACE_FIELD_PACK_US => {
                    want(4)?;
                    out.pack_us = Some(u32_at(0));
                }
                TRACE_FIELD_SEND_US => {
                    want(4)?;
                    out.send_us = Some(u32_at(0));
                }
                TRACE_FIELD_BUNDLE_SEQ => {
                    want(4)?;
                    out.bundle_seq = Some(u32_at(0));
                }
                _ => {}
            }
            rest = next;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_subscribe_golden_and_trailing_bytes() {
        for (on, byte) in [(true, 1u8), (false, 0u8)] {
            let mut wire = Vec::new();
            TraceSubscribe { on }.encode(&mut wire);
            assert_eq!(wire, [0x08, 0x01, 0x00, byte]);
            assert_eq!(wire.len(), TRACE_SUBSCRIBE_SIZE);
            assert_eq!(
                TraceSubscribe::decode_body(&wire[3..]),
                Ok(TraceSubscribe { on })
            );
        }
        assert_eq!(
            TraceSubscribe::decode_body(&[1, 0xAA, 0xBB]),
            Ok(TraceSubscribe { on: true }),
            "trailing bytes are future fields"
        );
        assert_eq!(
            TraceSubscribe::decode_body(&[]),
            Err(TraceWireError::Truncated)
        );
        assert_eq!(
            TraceSubscribe::decode_body(&[7]),
            Err(TraceWireError::BadMessage)
        );
    }

    #[test]
    fn record_fields_are_registered_and_dense() {
        let mut seen = std::collections::HashSet::new();
        for (i, (v, name)) in TRACE_RECORD_FIELDS.iter().enumerate() {
            assert_eq!(*v, i as u8 + 1, "{name}: field IDs are dense from 1");
            assert!(seen.insert(*v), "{name}: {v:#04x} defined twice");
        }
        assert_eq!(TRACE_RECORD_FIELDS.len(), 10);
    }

    fn full_record() -> ServerTraceRecord {
        ServerTraceRecord {
            frame_seq: 0x0403_0201,
            input_echo: 0x0807_0605,
            echo_source: 1,
            capture_us: 0x0C0B_0A09,
            stages: [0x11, 0x22],
            capture_done_us: Some(0x33),
            analyze_us: Some(0x44),
            encode_us: Some(0x55),
            pack_us: Some(0x66),
            send_us: Some(0x77),
            bundle_seq: Some(0x88),
        }
    }

    #[test]
    fn record_golden_core_bytes_and_header() {
        let record = ServerTraceRecord {
            frame_seq: 0x0403_0201,
            input_echo: 0x0807_0605,
            echo_source: 1,
            capture_us: 0x0C0B_0A09,
            stages: [0x11, 0x22],
            ..Default::default()
        };
        let frame = TraceRecordWire::from_record(&record).encode_frame();
        assert_eq!(
            frame,
            [
                0x03, 0x1D, 0x00, // type, payload len 29
                0x01, 0x02, 0x03, 0x04, // frame_seq
                0x01, 4, 0x05, 0x06, 0x07, 0x08, // input_echo
                0x02, 1, 1, // echo_source
                0x03, 4, 0x09, 0x0A, 0x0B, 0x0C, // capture_us
                0x04, 8, 0x11, 0, 0, 0, 0x22, 0, 0, 0, // stages
            ]
        );
        let got = TraceRecordWire::decode_payload(&frame[3..]).expect("decodes");
        assert_eq!(got.into_record(), record);
    }

    #[test]
    fn full_record_roundtrips_every_field() {
        let record = full_record();
        let wire = TraceRecordWire::from_record(&record);
        let payload = {
            let mut p = Vec::new();
            wire.encode_payload(&mut p);
            p
        };
        assert!(payload.len() <= TRACE_RECORD_MAX_PAYLOAD);
        let decoded = TraceRecordWire::decode_payload(&payload).expect("decodes");
        assert_eq!(decoded.into_record(), record);
        assert_eq!(decoded, wire);
    }

    #[test]
    fn unknown_field_is_skipped_and_later_fields_parse() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x0403_0201u32.to_le_bytes());
        payload.extend_from_slice(&[TRACE_FIELD_INPUT_ECHO, 4, 1, 0, 0, 0]);
        payload.extend_from_slice(&[0x7F, 3, 0xDE, 0xAD, 0xBE]);
        payload.extend_from_slice(&[TRACE_FIELD_ECHO_SOURCE, 1, 1]);
        let got = TraceRecordWire::decode_payload(&payload).expect("unknown skipped");
        assert_eq!(got.frame_seq, 0x0403_0201);
        assert_eq!(got.input_echo, Some(1));
        assert_eq!(got.echo_source, Some(1));
    }

    #[test]
    fn longer_known_field_reads_its_prefix_and_repeated_takes_last() {
        let mut payload = 9u32.to_le_bytes().to_vec();
        payload.extend_from_slice(&[TRACE_FIELD_INPUT_ECHO, 7, 5, 0, 0, 0, 0xAA, 0xBB, 0xCC]);
        payload.extend_from_slice(&[TRACE_FIELD_INPUT_ECHO, 4, 6, 0, 0, 0]);
        let got = TraceRecordWire::decode_payload(&payload).expect("longer field ok");
        assert_eq!(got.input_echo, Some(6));
    }

    #[test]
    fn malformed_and_oversized_records_are_errors() {
        assert_eq!(
            TraceRecordWire::decode_payload(&[1, 2, 3]),
            Err(TraceWireError::Truncated)
        );
        let mut payload = 1u32.to_le_bytes().to_vec();
        payload.push(TRACE_FIELD_INPUT_ECHO);
        assert_eq!(
            TraceRecordWire::decode_payload(&payload),
            Err(TraceWireError::Truncated),
            "field header cut short"
        );
        payload.push(4);
        payload.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            TraceRecordWire::decode_payload(&payload),
            Err(TraceWireError::Truncated),
            "field value cut short"
        );
        let payload = [
            1u32.to_le_bytes().to_vec(),
            vec![TRACE_FIELD_INPUT_ECHO, 2, 0, 0],
        ]
        .concat();
        assert_eq!(
            TraceRecordWire::decode_payload(&payload),
            Err(TraceWireError::BadFieldLength {
                field: TRACE_FIELD_INPUT_ECHO,
                want: 4,
                got: 2
            })
        );
        let over = vec![0u8; TRACE_RECORD_MAX_PAYLOAD + 1];
        assert_eq!(
            TraceRecordWire::decode_payload(&over),
            Err(TraceWireError::TooLong)
        );
    }

    #[test]
    fn partial_record_defaults_missing_core_fields() {
        let payload = 42u32.to_le_bytes();
        let record = TraceRecordWire::decode_payload(&payload)
            .expect("frame_seq alone")
            .into_record();
        assert_eq!(record.frame_seq, 42);
        assert_eq!(record.input_echo, 0);
        assert_eq!(record.stages, [0, 0]);
        assert_eq!(record.capture_done_us, None);
    }
}
