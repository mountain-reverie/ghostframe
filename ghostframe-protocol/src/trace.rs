// SPDX-License-Identifier: MIT OR Apache-2.0
//! Capability-gated trace records: the client's subscribe message and the
//! server's one-record-per-echo payload.
//!
//! `TRACE_SUBSCRIBE` (0x08) travels on the feedback stream as a TLV
//! `[0x08][len 1][on]`, `on` 0 or 1 ([`TraceSubscribe`]).
//!
//! `TRACE_RECORD` (0x03) and `TRACE_EVENT` (0x04) travel on the server's
//! return half of that stream as `[type][len u16 LE][payload]`. A record
//! payload is `[frame_seq u32 LE][field u8][len u8][value]...`; an event
//! payload has the same shape. Little-endian. Unknown fields are skipped by
//! their length and a longer known field is read for its known prefix
//! (append-only growth, like `FRAME_INFO`). All values are bounded; decoding
//! never panics.

use thiserror::Error;

pub use crate::feedback_stream::TRACE_SUBSCRIBE_MSG_TYPE;
pub use crate::stats::{SERVER_MSG_TRACE_EVENT, SERVER_MSG_TRACE_RECORD};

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
/// `input_us`: duration of handling one INPUT message from stream decode
/// through injection and bookkeeping, microseconds.
pub const TRACE_FIELD_INPUT_US: u8 = 0x0B;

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
    (TRACE_FIELD_INPUT_US, "input_us"),
];

/// `kind`: the event kind ([`TraceEventKind`]), mandatory in an event payload.
pub const TRACE_EVENT_FIELD_KIND: u8 = 0x01;
/// `offset_us`: microseconds since the traced frame's server capture-start
/// mark, wrapping u32.
pub const TRACE_EVENT_FIELD_OFFSET_US: u8 = 0x02;
/// `bundle_seq`: the affected or triggering bundle.
pub const TRACE_EVENT_FIELD_BUNDLE_SEQ: u8 = 0x03;
/// `reason`: event-kind-specific code (loss, retransmit, FEC close, or ACK).
pub const TRACE_EVENT_FIELD_REASON: u8 = 0x04;
/// `block_id`: the FEC block.
pub const TRACE_EVENT_FIELD_BLOCK_ID: u8 = 0x05;
/// `block_k`: source symbols in the FEC block.
pub const TRACE_EVENT_FIELD_BLOCK_K: u8 = 0x06;
/// `block_r`: repair symbols in the FEC block.
pub const TRACE_EVENT_FIELD_BLOCK_R: u8 = 0x07;
/// `flags`: bit 0 late ACK, bit 1 ACK completes the frame.
pub const TRACE_EVENT_FIELD_FLAGS: u8 = 0x08;

/// The trace-event field namespace: the one registry. Dense from 0x01,
/// 0x00 invalid.
pub const TRACE_EVENT_FIELDS: &[(u8, &str)] = &[
    (TRACE_EVENT_FIELD_KIND, "kind"),
    (TRACE_EVENT_FIELD_OFFSET_US, "offset_us"),
    (TRACE_EVENT_FIELD_BUNDLE_SEQ, "bundle_seq"),
    (TRACE_EVENT_FIELD_REASON, "reason"),
    (TRACE_EVENT_FIELD_BLOCK_ID, "block_id"),
    (TRACE_EVENT_FIELD_BLOCK_K, "block_k"),
    (TRACE_EVENT_FIELD_BLOCK_R, "block_r"),
    (TRACE_EVENT_FIELD_FLAGS, "flags"),
];

/// Largest accepted trace-event payload.
pub const TRACE_EVENT_MAX_PAYLOAD: usize = 64;
/// Most events stored or emitted per traced frame.
pub const TRACE_EVENT_MAX_PER_FRAME: usize = 16;
/// `flags` bit 0: a late ACK.
pub const TRACE_EVENT_FLAG_LATE: u8 = 0x01;
/// `flags` bit 1: the ACK completes the frame.
pub const TRACE_EVENT_FLAG_COMPLETE: u8 = 0x02;

/// `LOSS` reason: packet-threshold verdict.
pub const TRACE_LOSS_PACKET: u8 = 0;
/// `LOSS` reason: time-threshold verdict.
pub const TRACE_LOSS_TIME: u8 = 1;
/// `LOSS` reason: PTO/probe verdict.
pub const TRACE_LOSS_PTO: u8 = 2;
/// `RETRANSMIT` cause: loss path.
pub const TRACE_RETX_LOSS: u8 = 0;
/// `RETRANSMIT` cause: probe.
pub const TRACE_RETX_PROBE: u8 = 1;
/// `RETRANSMIT` cause: FEC handoff.
pub const TRACE_RETX_HANDOFF: u8 = 2;
/// `FEC_REPAIR` close reason: `k_max` reached.
pub const TRACE_FEC_KMAX: u8 = 0;
/// `FEC_REPAIR` close reason: time limit.
pub const TRACE_FEC_TIME: u8 = 1;
/// `FEC_REPAIR` close reason: empty block.
pub const TRACE_FEC_EMPTY: u8 = 2;
/// `FEC_REPAIR` close reason: MTU shrink.
pub const TRACE_FEC_MTU: u8 = 3;
/// `FEC_REPAIR` close reason: declined.
pub const TRACE_FEC_DECLINED: u8 = 4;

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
    #[error("trace message has an invalid enum byte")]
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
    pub input_us: Option<u32>,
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
    pub input_us: Option<u32>,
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
            input_us: record.input_us,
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
            input_us: self.input_us,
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
        if let Some(v) = self.input_us {
            put_field(out, TRACE_FIELD_INPUT_US, &v.to_le_bytes());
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
                TRACE_FIELD_INPUT_US => {
                    want(4)?;
                    out.input_us = Some(u32_at(0));
                }
                _ => {}
            }
            rest = next;
        }
        Ok(out)
    }
}

#[cfg(feature = "serde")]
fn is_false(value: &bool) -> bool {
    !*value
}

/// The kind of a `TRACE_EVENT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
pub enum TraceEventKind {
    #[default]
    Ack = 1,
    Loss = 2,
    Retransmit = 3,
    FecRepair = 4,
    FecRecovered = 5,
    FecDeclined = 6,
    ContentRejected = 7,
}

impl TraceEventKind {
    /// The wire byte.
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    /// `None` for a byte that is not a kind.
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Ack),
            2 => Some(Self::Loss),
            3 => Some(Self::Retransmit),
            4 => Some(Self::FecRepair),
            5 => Some(Self::FecRecovered),
            6 => Some(Self::FecDeclined),
            7 => Some(Self::ContentRejected),
            _ => None,
        }
    }
}

/// One trace event attached to a traced frame. All values are small enum
/// codes, timings or wire sequence IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(default))]
pub struct ServerTraceEvent {
    pub kind: TraceEventKind,
    pub offset_us: u32,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub bundle_seq: Option<u32>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub reason: Option<u8>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub block_id: Option<u16>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub block_k: Option<u8>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    pub block_r: Option<u8>,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "is_false"))]
    pub late: bool,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "is_false"))]
    pub complete: bool,
}

/// One `TRACE_EVENT` payload (`frame_seq` plus TLV fields). [`Self::into_event`]
/// returns `None` when the mandatory `kind` field is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct TraceEventWire {
    pub frame_seq: u32,
    pub kind: Option<TraceEventKind>,
    pub offset_us: Option<u32>,
    pub bundle_seq: Option<u32>,
    pub reason: Option<u8>,
    pub block_id: Option<u16>,
    pub block_k: Option<u8>,
    pub block_r: Option<u8>,
    pub flags: Option<u8>,
}

impl TraceEventWire {
    /// Build the wire form of an event, sending every populated field.
    pub fn from_event(frame_seq: u32, event: &ServerTraceEvent) -> Self {
        let mut flags = 0u8;
        if event.late {
            flags |= TRACE_EVENT_FLAG_LATE;
        }
        if event.complete {
            flags |= TRACE_EVENT_FLAG_COMPLETE;
        }
        Self {
            frame_seq,
            kind: Some(event.kind),
            offset_us: Some(event.offset_us),
            bundle_seq: event.bundle_seq,
            reason: event.reason,
            block_id: event.block_id,
            block_k: event.block_k,
            block_r: event.block_r,
            flags: Some(flags),
        }
    }

    /// Convert a decoded payload to the caller-facing event, or `None` when
    /// `kind` is missing.
    pub fn into_event(self) -> Option<ServerTraceEvent> {
        let kind = self.kind?;
        let flags = self.flags.unwrap_or(0);
        Some(ServerTraceEvent {
            kind,
            offset_us: self.offset_us.unwrap_or(0),
            bundle_seq: self.bundle_seq,
            reason: self.reason,
            block_id: self.block_id,
            block_k: self.block_k,
            block_r: self.block_r,
            late: flags & TRACE_EVENT_FLAG_LATE != 0,
            complete: flags & TRACE_EVENT_FLAG_COMPLETE != 0,
        })
    }

    /// Append the payload (`frame_seq` + TLV fields, no frame header).
    pub fn encode_payload(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.frame_seq.to_le_bytes());
        if let Some(v) = self.kind {
            put_field(out, TRACE_EVENT_FIELD_KIND, &[v.as_u8()]);
        }
        if let Some(v) = self.offset_us {
            put_field(out, TRACE_EVENT_FIELD_OFFSET_US, &v.to_le_bytes());
        }
        if let Some(v) = self.bundle_seq {
            put_field(out, TRACE_EVENT_FIELD_BUNDLE_SEQ, &v.to_le_bytes());
        }
        if let Some(v) = self.reason {
            put_field(out, TRACE_EVENT_FIELD_REASON, &[v]);
        }
        if let Some(v) = self.block_id {
            put_field(out, TRACE_EVENT_FIELD_BLOCK_ID, &v.to_le_bytes());
        }
        if let Some(v) = self.block_k {
            put_field(out, TRACE_EVENT_FIELD_BLOCK_K, &[v]);
        }
        if let Some(v) = self.block_r {
            put_field(out, TRACE_EVENT_FIELD_BLOCK_R, &[v]);
        }
        if let Some(v) = self.flags {
            put_field(out, TRACE_EVENT_FIELD_FLAGS, &[v]);
        }
    }

    /// The whole server-frame bytes, `[0x04][len u16 LE][payload]`, or
    /// [`TraceWireError::TooLong`] if a caller built an over-limit wire.
    pub fn try_encode_frame(&self) -> Result<Vec<u8>, TraceWireError> {
        let mut payload = Vec::new();
        self.encode_payload(&mut payload);
        if payload.len() > TRACE_EVENT_MAX_PAYLOAD {
            return Err(TraceWireError::TooLong);
        }
        let mut out = Vec::with_capacity(3 + payload.len());
        out.push(SERVER_MSG_TRACE_EVENT);
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// [`Self::try_encode_frame`] for an event within the limits.
    ///
    /// # Panics
    /// When the payload exceeds [`TRACE_EVENT_MAX_PAYLOAD`].
    pub fn encode_frame(&self) -> Vec<u8> {
        self.try_encode_frame()
            .expect("trace event is within the wire limits")
    }

    /// Decode a payload (bytes after the 3-byte server frame header).
    pub fn decode_payload(payload: &[u8]) -> Result<Self, TraceWireError> {
        if payload.len() > TRACE_EVENT_MAX_PAYLOAD {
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
            let u16_at = |i: usize| u16::from_le_bytes([value[i], value[i + 1]]);
            match *field {
                TRACE_EVENT_FIELD_KIND => {
                    want(1)?;
                    out.kind =
                        Some(TraceEventKind::from_u8(value[0]).ok_or(TraceWireError::BadMessage)?);
                }
                TRACE_EVENT_FIELD_OFFSET_US => {
                    want(4)?;
                    out.offset_us = Some(u32_at(0));
                }
                TRACE_EVENT_FIELD_BUNDLE_SEQ => {
                    want(4)?;
                    out.bundle_seq = Some(u32_at(0));
                }
                TRACE_EVENT_FIELD_REASON => {
                    want(1)?;
                    out.reason = Some(value[0]);
                }
                TRACE_EVENT_FIELD_BLOCK_ID => {
                    want(2)?;
                    out.block_id = Some(u16_at(0));
                }
                TRACE_EVENT_FIELD_BLOCK_K => {
                    want(1)?;
                    out.block_k = Some(value[0]);
                }
                TRACE_EVENT_FIELD_BLOCK_R => {
                    want(1)?;
                    out.block_r = Some(value[0]);
                }
                TRACE_EVENT_FIELD_FLAGS => {
                    want(1)?;
                    out.flags = Some(value[0]);
                }
                _ => {}
            }
            rest = next;
        }
        Ok(out)
    }
}

/// One server trace entry: the frame's `TRACE_RECORD` plus any later transport
/// events. Serializes flat (the record's fields at the top level, an optional
/// `events` array).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ServerTraceEntry {
    #[cfg_attr(feature = "serde", serde(flatten))]
    pub record: ServerTraceRecord,
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub events: Vec<ServerTraceEvent>,
}

impl ServerTraceEntry {
    /// A new entry with no events.
    pub fn new(record: ServerTraceRecord) -> Self {
        Self {
            record,
            events: Vec::new(),
        }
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
        assert_eq!(TRACE_RECORD_FIELDS.len(), 11);
    }

    fn record_default() -> ServerTraceRecord {
        ServerTraceRecord {
            frame_seq: 1,
            input_echo: 2,
            echo_source: 0,
            capture_us: 3,
            stages: [4, 5],
            ..Default::default()
        }
    }

    #[test]
    fn input_us_field_roundtrips_and_golden_bytes() {
        let mut record = record_default();
        record.input_us = Some(0x33);
        let wire = TraceRecordWire::from_record(&record);
        let frame = wire.encode_frame();
        assert!(frame.windows(2).any(|w| w == [TRACE_FIELD_INPUT_US, 4]));
        assert_eq!(
            TraceRecordWire::decode_payload(&frame[3..])
                .unwrap()
                .into_record()
                .input_us,
            Some(0x33)
        );
        let payload = [0x01, 0x02, 0x03, 0x04, TRACE_FIELD_INPUT_US, 4, 5, 6, 7, 8];
        assert_eq!(
            TraceRecordWire::decode_payload(&payload).unwrap().input_us,
            Some(0x0807_0605),
            "little-endian: 05 06 07 08 is 0x08070605"
        );
    }

    #[test]
    fn trace_event_roundtrips_every_kind_and_rejects_bad_bodies() {
        for kind in [
            TraceEventKind::Ack,
            TraceEventKind::Loss,
            TraceEventKind::Retransmit,
            TraceEventKind::FecRepair,
            TraceEventKind::FecRecovered,
            TraceEventKind::FecDeclined,
            TraceEventKind::ContentRejected,
        ] {
            let ev = ServerTraceEvent {
                kind,
                offset_us: 1234,
                bundle_seq: Some(7),
                reason: Some(1),
                block_id: Some(9),
                block_k: Some(4),
                block_r: Some(2),
                late: true,
                complete: kind == TraceEventKind::Ack,
            };
            let wire = TraceEventWire::from_event(42, &ev);
            let frame = wire.try_encode_frame().unwrap();
            assert_eq!(frame[0], SERVER_MSG_TRACE_EVENT);
            assert_eq!(
                TraceEventWire::decode_payload(&frame[3..])
                    .unwrap()
                    .into_event(),
                Some(ev)
            );
        }
        assert!(TraceEventWire::decode_payload(&[]).is_err());
        let unknown_only = TraceEventWire::decode_payload(&[1, 2, 3, 4, 0x7F, 1, 0]).unwrap();
        assert!(
            unknown_only.into_event().is_none(),
            "unknown field skipped, missing kind yields no event"
        );
        assert_eq!(
            TraceEventWire::decode_payload(&[1, 2, 3, 4, TRACE_EVENT_FIELD_KIND, 0]),
            Err(TraceWireError::BadFieldLength {
                field: TRACE_EVENT_FIELD_KIND,
                want: 1,
                got: 0,
            }),
            "short kind field"
        );
        assert_eq!(
            TraceEventWire::decode_payload(&[1, 2, 3, 4, TRACE_EVENT_FIELD_KIND, 2, 1]),
            Err(TraceWireError::Truncated),
            "truncated field value"
        );
        let over = vec![0u8; TRACE_EVENT_MAX_PAYLOAD + 1];
        assert_eq!(
            TraceEventWire::decode_payload(&over),
            Err(TraceWireError::TooLong)
        );
        assert_eq!(
            TraceEventWire::decode_payload(&[1, 2, 3, 4, TRACE_EVENT_FIELD_KIND, 1, 99]),
            Err(TraceWireError::BadMessage),
            "unknown kind byte"
        );
        let unknown_skipped = TraceEventWire::decode_payload(&[
            1,
            2,
            3,
            4,
            0x7F,
            2,
            0xDE,
            0xAD,
            TRACE_EVENT_FIELD_KIND,
            1,
            3,
        ])
        .expect("unknown field skipped");
        assert_eq!(
            unknown_skipped.into_event().unwrap().kind,
            TraceEventKind::Retransmit
        );
    }

    #[test]
    fn trace_event_golden_bytes_and_header() {
        let event = ServerTraceEvent {
            kind: TraceEventKind::Loss,
            offset_us: 0x0807_0605,
            bundle_seq: Some(0x0C0B_0A09),
            reason: Some(TRACE_LOSS_TIME),
            block_id: Some(0x0E0D),
            block_k: Some(4),
            block_r: Some(2),
            late: true,
            complete: false,
        };
        let frame = TraceEventWire::from_event(0x0403_0201, &event).encode_frame();
        assert_eq!(
            frame,
            [
                0x04, 0x23, 0x00, // type, payload len 35
                0x01, 0x02, 0x03, 0x04, // frame_seq
                0x01, 1, 2, // kind = Loss
                0x02, 4, 0x05, 0x06, 0x07, 0x08, // offset_us
                0x03, 4, 0x09, 0x0A, 0x0B, 0x0C, // bundle_seq
                0x04, 1, 1, // reason = Time
                0x05, 2, 0x0D, 0x0E, // block_id
                0x06, 1, 4, // block_k
                0x07, 1, 2, // block_r
                0x08, 1, 1, // flags = late
            ]
        );
        assert_eq!(
            TraceEventWire::decode_payload(&frame[3..])
                .expect("decodes")
                .into_event(),
            Some(event)
        );
    }

    #[test]
    fn trace_event_fields_are_registered_and_dense() {
        let mut seen = std::collections::HashSet::new();
        for (i, (v, name)) in TRACE_EVENT_FIELDS.iter().enumerate() {
            assert_eq!(*v, i as u8 + 1, "{name}: field IDs are dense from 1");
            assert!(seen.insert(*v), "{name}: {v:#04x} defined twice");
        }
        assert_eq!(TRACE_EVENT_FIELDS.len(), 8);
    }

    #[test]
    fn trace_event_kind_bytes_roundtrip() {
        for kind in [
            TraceEventKind::Ack,
            TraceEventKind::Loss,
            TraceEventKind::Retransmit,
            TraceEventKind::FecRepair,
            TraceEventKind::FecRecovered,
            TraceEventKind::FecDeclined,
            TraceEventKind::ContentRejected,
        ] {
            assert_eq!(TraceEventKind::from_u8(kind.as_u8()), Some(kind));
        }
        assert_eq!(TraceEventKind::from_u8(0), None);
        assert_eq!(TraceEventKind::from_u8(8), None);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn server_trace_entry_flattens_record_and_parses_legacy_json() {
        let mut record = full_record();
        record.frame_seq = 1;
        let entry = ServerTraceEntry {
            record,
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 40,
                bundle_seq: Some(7),
                reason: Some(TRACE_LOSS_TIME),
                ..Default::default()
            }],
        };
        let v = serde_json::to_value(&entry).unwrap();
        assert_eq!(v["frame_seq"], 1);
        assert!(v.get("record").is_none());
        assert_eq!(v["events"][0]["kind"], "loss");
        let legacy: ServerTraceEntry = serde_json::from_str(
            r#"{"frame_seq":1,"input_echo":2,"echo_source":0,"capture_us":3,"stages":[4,5]}"#,
        )
        .unwrap();
        assert!(legacy.events.is_empty());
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
            input_us: Some(0x99),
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
        assert_eq!(record.input_us, None);
    }
}
