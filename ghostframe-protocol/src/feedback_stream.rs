// SPDX-License-Identifier: MIT OR Apache-2.0
//! The client -> server feedback stream: its message-type namespace, every
//! message's body layout, and the reader that frames them.
//!
//! The stream opens with the stream-kind byte [`STREAM_KIND_FEEDBACK`] (see
//! [`crate::stream`]); the server consumes it. What follows is a sequence of
//! `[type u8][len u16 LE][body]`, all little-endian, with the types of
//! [`CLIENT_STREAM_TYPES`]. A body is read for the fields this build knows and
//! trailing bytes inside `len` are ignored (append-only growth). An unknown
//! type, and a body of a known type that does not decode, are skipped by
//! `len`; only a `len` over [`CLIENT_STREAM_CAP`] fails the stream.
//!
//! Defining the types here, once, makes a collision a failing test in this
//! file (`tests::client_stream_types_are_registered_and_distinct`). The
//! browser client (`ghostframe-client-wasm`) takes them from here too.
//!
//! ## What is *not* in this namespace
//!
//! Datagram envelopes (NACK, ACK, LOSS_REPORT, ...) travel as QUIC datagrams, a
//! different channel, and are routed by a different dispatcher. Never route a
//! byte from one channel through the other's.

use crate::protocol::ProtocolError;
use crate::stats::StatsSubscribe;
pub use crate::stream::{CLIENT_STREAM_CAP, STREAM_KIND_FEEDBACK, STREAM_KIND_REPAIR_STATUS};
use crate::stream::{TlvError, TlvReader, write_tlv};
#[cfg(not(target_arch = "wasm32"))]
use crate::trace::TraceSubscribe;

/// One-shot capability advertisement, `[caps u8]`.
pub const HELLO_MSG_TYPE: u8 = 0x01;
/// Per-tile decode failure report.
pub const DECODE_ERROR_MSG_TYPE: u8 = 0x02;
/// Input event (pointer, wheel, key). A sub-kind byte leads the body.
pub const INPUT_MSG_TYPE: u8 = 0x03;
/// Client display capability advertisement.
pub const DISPLAY_INFO_MSG_TYPE: u8 = 0x04;
/// Client display mode request.
pub const DISPLAY_MODE_MSG_TYPE: u8 = 0x05;
/// Client request for a fresh IDR; see [`ResetRequest`].
pub const RESET_REQUEST_MSG_TYPE: u8 = 0x06;
/// Client request to start or stop the server's connection-stats stream,
/// `[on u8]` with `on` 1 or 0; see [`crate::stats::StatsSubscribe`].
pub const STATS_SUBSCRIBE_MSG_TYPE: u8 = 0x07;
/// Client request to start or stop the server trace-record stream,
/// `[on u8]` with `on` 1 or 0; see `crate::trace::TraceSubscribe`.
pub const TRACE_SUBSCRIBE_MSG_TYPE: u8 = 0x08;

/// The client -> server feedback-stream namespace: the one registry. Values are
/// dense from 0x01; 0x00 is invalid.
pub const CLIENT_STREAM_TYPES: &[(u8, &str)] = &[
    (HELLO_MSG_TYPE, "HELLO"),
    (DECODE_ERROR_MSG_TYPE, "DECODE_ERROR"),
    (INPUT_MSG_TYPE, "INPUT"),
    (DISPLAY_INFO_MSG_TYPE, "DISPLAY_INFO"),
    (DISPLAY_MODE_MSG_TYPE, "DISPLAY_MODE"),
    (RESET_REQUEST_MSG_TYPE, "RESET_REQUEST"),
    (STATS_SUBSCRIBE_MSG_TYPE, "STATS_SUBSCRIBE"),
    (TRACE_SUBSCRIBE_MSG_TYPE, "TRACE_SUBSCRIBE"),
];

/// Body length of a HELLO.
pub const HELLO_BODY_LEN: usize = 1;
/// Body length of a DECODE_ERROR.
pub const DECODE_ERROR_BODY_LEN: usize = 6;
/// Body length of a RESET_REQUEST.
pub const RESET_REQUEST_BODY_LEN: usize = 5;
/// Body length of a DISPLAY_INFO.
pub const DISPLAY_INFO_BODY_LEN: usize = 10;
/// Body length of a DISPLAY_MODE.
pub const DISPLAY_MODE_BODY_LEN: usize = 4;
/// Body length of a STATS_SUBSCRIBE.
pub const STATS_SUBSCRIBE_BODY_LEN: usize = 1;
/// Body length of a TRACE_SUBSCRIBE.
pub const TRACE_SUBSCRIBE_BODY_LEN: usize = 1;

/// Total encoded length of a HELLO (header and body).
pub const HELLO_SIZE: usize = 3 + HELLO_BODY_LEN;
/// Total encoded length of a DECODE_ERROR.
pub const DECODE_ERROR_SIZE: usize = 3 + DECODE_ERROR_BODY_LEN;
/// Total encoded length of a RESET_REQUEST.
pub const RESET_REQUEST_SIZE: usize = 3 + RESET_REQUEST_BODY_LEN;
/// Total encoded length of a DISPLAY_INFO.
pub const DISPLAY_INFO_SIZE: usize = 3 + DISPLAY_INFO_BODY_LEN;
/// Total encoded length of a DISPLAY_MODE.
pub const DISPLAY_MODE_SIZE: usize = 3 + DISPLAY_MODE_BODY_LEN;
/// Total encoded length of a STATS_SUBSCRIBE.
pub const STATS_SUBSCRIBE_SIZE: usize = 3 + STATS_SUBSCRIBE_BODY_LEN;
/// Total encoded length of a TRACE_SUBSCRIBE.
pub const TRACE_SUBSCRIBE_SIZE: usize = 3 + TRACE_SUBSCRIBE_BODY_LEN;

/// HELLO capability: the client decodes H.264 and sends FRAME_ACK and
/// RESET_REQUEST. Neither alone selects anything. Firefox WebGPU cannot decode
/// H.264 and sends this clear, so the server never emits unplayable H.264.
pub const CAP_H264: u8 = 0x01;
/// Reserved for #518 (COPY records).
pub const CAP_COPY: u8 = 0x02;
/// Reserved for delta tiles.
pub const CAP_TILE_DELTA: u8 = 0x04;
/// Reserved for #523 (H264_TILE_MASK records).
pub const CAP_H264_TILE_MASK: u8 = 0x08;
/// The client wants FRAME_INFO `input_echo` and stage times.
pub const CAP_INPUT_ECHO: u8 = 0x10;
/// HELLO capability bits that must be zero today; the server ignores them.
pub const HELLO_CAPS_RESERVED_MASK: u8 = 0xE0;

/// `Ok` when `body` holds at least `size` bytes. Trailing bytes are the
/// message's own future fields and are ignored.
fn check_body(body: &[u8], size: usize) -> Result<(), ProtocolError> {
    if body.len() < size {
        return Err(ProtocolError::TooShort {
            expected: size,
            got: body.len(),
        });
    }
    Ok(())
}

/// Why a client asks for a new IDR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResetReason {
    /// The decoder returned an error.
    DecoderFailure = 1,
    /// The client's display resolution changed.
    Resolution = 2,
    /// The client has no usable decoder for the stream.
    NoDecoder = 3,
    /// The client's reference gate found no decodable reference.
    GateReset = 4,
}

impl ResetReason {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::DecoderFailure),
            2 => Some(Self::Resolution),
            3 => Some(Self::NoDecoder),
            4 => Some(Self::GateReset),
            _ => None,
        }
    }
}

/// `[0x06][len 5][reason u8][frame_seq u32 LE]`: the client asks for an IDR.
/// `frame_seq` is the frame the client was handling when it gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetRequest {
    pub reason: ResetReason,
    pub frame_seq: u32,
}

impl ResetRequest {
    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut body = [0u8; RESET_REQUEST_BODY_LEN];
        body[0] = self.reason as u8;
        body[1..5].copy_from_slice(&self.frame_seq.to_le_bytes());
        write_tlv(buf, RESET_REQUEST_MSG_TYPE, &body);
    }

    /// [`ProtocolError::TooShort`] for a short body, [`ProtocolError::UndefinedValue`]
    /// for an unknown reason.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, RESET_REQUEST_BODY_LEN)?;
        Ok(Self {
            reason: ResetReason::from_u8(body[0]).ok_or(ProtocolError::UndefinedValue {
                field: "reset reason",
                value: body[0],
            })?,
            frame_seq: u32::from_le_bytes([body[1], body[2], body[3], body[4]]),
        })
    }
}

// ---------------------------------------------------------------------------
// DECODE_ERROR 0x02
// ---------------------------------------------------------------------------
//
// The layouts are shared by the server and the clients: one encoder and one
// decoder, so the server's inbound parsers can be fuzzed without linking the
// AGPL lib. The code comes from AGPL files and is relicensed into this
// MIT OR Apache-2.0 crate with the owner's approval.

/// Why a client could not decode a tile. The wire carries it as a `u8`.
///
/// 1 to 5 are CPU pre-validation failures (the GPU shader checks 5 too), 6 and
/// 7 come from the GPU PalRle shader, 8 to 10 are CDF 5/3 failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DecodeErrorCode {
    /// Payload shorter than its header says (CPU pre-validation).
    PayloadTooShort = 1,
    /// Palette count outside 1..=16 (CPU pre-validation).
    CountOutOfRange = 2,
    /// A thin payload references a `palette_id` the client has not cached.
    ThinUncachedPalette = 3,
    /// A bundled payload ends in the middle of its palette.
    BundledTruncated = 4,
    /// A palette index is `>=` the palette's count.
    IndexOob = 5,
    /// RLE expansion overshot the tile's 1024 pixels (GPU shader).
    RleOvershoot = 6,
    /// RLE expansion undershot the tile's 1024 pixels (GPU shader).
    RleUndershoot = 7,
    /// A CDF 5/3 pass header names a pass the client cannot apply.
    Cdf53BadPass = 8,
    /// A CDF 5/3 pass payload is truncated.
    Cdf53Truncated = 9,
    /// A CDF 5/3 run-length block is inconsistent with its declared length.
    Cdf53RleLength = 10,
}

impl DecodeErrorCode {
    /// Every code, in wire order. The test `all_lists_every_variant` matches
    /// exhaustively, so a new variant breaks compilation until it is here.
    pub const ALL: [DecodeErrorCode; 10] = [
        Self::PayloadTooShort,
        Self::CountOutOfRange,
        Self::ThinUncachedPalette,
        Self::BundledTruncated,
        Self::IndexOob,
        Self::RleOvershoot,
        Self::RleUndershoot,
        Self::Cdf53BadPass,
        Self::Cdf53Truncated,
        Self::Cdf53RleLength,
    ];
}

impl TryFrom<u8> for DecodeErrorCode {
    type Error = ProtocolError;

    fn try_from(v: u8) -> Result<Self, ProtocolError> {
        Ok(match v {
            1 => Self::PayloadTooShort,
            2 => Self::CountOutOfRange,
            3 => Self::ThinUncachedPalette,
            4 => Self::BundledTruncated,
            5 => Self::IndexOob,
            6 => Self::RleOvershoot,
            7 => Self::RleUndershoot,
            8 => Self::Cdf53BadPass,
            9 => Self::Cdf53Truncated,
            10 => Self::Cdf53RleLength,
            value => {
                return Err(ProtocolError::UndefinedValue {
                    field: "DecodeErrorCode",
                    value,
                });
            }
        })
    }
}

/// `[0x02][len 6][codec u8][tile_x u16][tile_y u16][error_code u8]`: a
/// per-tile decode failure report. `error_code` stays a raw byte, so a server
/// accepts (and logs) a code a newer client invented; [`DecodeErrorMsg::code`]
/// maps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeErrorMsg {
    pub codec: u8,
    pub tile_x: u16,
    pub tile_y: u16,
    pub error_code: u8,
}

impl DecodeErrorMsg {
    /// `error_code` as a [`DecodeErrorCode`], `None` for an undefined byte.
    pub fn code(&self) -> Option<DecodeErrorCode> {
        DecodeErrorCode::try_from(self.error_code).ok()
    }

    /// [`ProtocolError::TooShort`] for a short body.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, DECODE_ERROR_BODY_LEN)?;
        Ok(Self {
            codec: body[0],
            tile_x: u16::from_le_bytes([body[1], body[2]]),
            tile_y: u16::from_le_bytes([body[3], body[4]]),
            error_code: body[5],
        })
    }

    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut body = [0u8; DECODE_ERROR_BODY_LEN];
        body[0] = self.codec;
        body[1..3].copy_from_slice(&self.tile_x.to_le_bytes());
        body[3..5].copy_from_slice(&self.tile_y.to_le_bytes());
        body[5] = self.error_code;
        write_tlv(buf, DECODE_ERROR_MSG_TYPE, &body);
    }
}

// ---------------------------------------------------------------------------
// HELLO 0x01
// ---------------------------------------------------------------------------

/// What the client says it can do: the HELLO capability bits this build acts
/// on. The reserved bits ([`CAP_COPY`], [`CAP_TILE_DELTA`],
/// [`CAP_H264_TILE_MASK`]) and the undefined ones are neither sent nor read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    /// [`CAP_H264`]: `true` if the client positively asserts it can decode and
    /// render H.264 frames and sends FRAME_ACK and RESET_REQUEST. Default
    /// `false` is conservative: until HELLO arrives, the server stays in
    /// TileCodec mode so a Firefox client that connects without ever sending
    /// a HELLO never receives unplayable H.264.
    pub supports_h264: bool,
    /// [`CAP_INPUT_ECHO`]: the client wants FRAME_INFO `input_echo` and stage
    /// times.
    pub input_echo: bool,
}

/// `[0x01][len 1][caps u8]`: the one-shot capability advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloMsg {
    pub caps: ClientCapabilities,
}

impl HelloMsg {
    /// [`ProtocolError::TooShort`] for a short body. Reserved and undefined
    /// capability bits are ignored.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, HELLO_BODY_LEN)?;
        let caps_byte = body[0];
        Ok(Self {
            caps: ClientCapabilities {
                supports_h264: (caps_byte & CAP_H264) != 0,
                input_echo: (caps_byte & CAP_INPUT_ECHO) != 0,
            },
        })
    }

    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut caps_byte = 0u8;
        if self.caps.supports_h264 {
            caps_byte |= CAP_H264;
        }
        if self.caps.input_echo {
            caps_byte |= CAP_INPUT_ECHO;
        }
        write_tlv(buf, HELLO_MSG_TYPE, &[caps_byte]);
    }
}

// ---------------------------------------------------------------------------
// DISPLAY_INFO 0x04 and DISPLAY_MODE 0x05
// ---------------------------------------------------------------------------
//
// Bodies, all little-endian:
//   DisplayInfo  [max_w:u16][max_h:u16][scale_milli:u16][mm_w:u16][mm_h:u16]  10 bytes
//   DisplayMode  [w:u16][h:u16]                                                4 bytes
//
// Separate from HELLO: HELLO is a one-shot capability advertisement and
// eviction keys on it, while display state changes throughout a session.
//
// `scale_milli` is authoritative; `mm_*` is advisory. A future Wayland
// backend can set mode and scale but NOT physical size (the
// wlr-output-management protocol says physical_size "cannot be changed by
// clients"). Millimetres are carried for logs and for a backend that might
// one day use them; nothing reads them to make a decision. Scale is
// thousandths: 1000 = 1.0, 1500 = 1.5.

/// Client -> server display-capability advertisement.
///
/// `mm_width`/`mm_height` are advisory only: `scale_milli` is the
/// authoritative signal and millimetres must never be read to make a
/// decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfoMsg {
    pub max_width: u16,
    pub max_height: u16,
    /// Thousandths: 1000 = 1.0.
    pub scale_milli: u16,
    pub mm_width: u16,
    pub mm_height: u16,
}

impl DisplayInfoMsg {
    /// [`ProtocolError::TooShort`] for a short body.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, DISPLAY_INFO_BODY_LEN)?;
        Ok(Self {
            max_width: u16::from_le_bytes([body[0], body[1]]),
            max_height: u16::from_le_bytes([body[2], body[3]]),
            scale_milli: u16::from_le_bytes([body[4], body[5]]),
            mm_width: u16::from_le_bytes([body[6], body[7]]),
            mm_height: u16::from_le_bytes([body[8], body[9]]),
        })
    }

    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut body = [0u8; DISPLAY_INFO_BODY_LEN];
        body[0..2].copy_from_slice(&self.max_width.to_le_bytes());
        body[2..4].copy_from_slice(&self.max_height.to_le_bytes());
        body[4..6].copy_from_slice(&self.scale_milli.to_le_bytes());
        body[6..8].copy_from_slice(&self.mm_width.to_le_bytes());
        body[8..10].copy_from_slice(&self.mm_height.to_le_bytes());
        write_tlv(buf, DISPLAY_INFO_MSG_TYPE, &body);
    }
}

/// Client -> server display-mode request. The server clamps and reports what
/// it actually set through the existing frame-dimensions message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayModeMsg {
    pub width: u16,
    pub height: u16,
}

impl DisplayModeMsg {
    /// [`ProtocolError::TooShort`] for a short body.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, DISPLAY_MODE_BODY_LEN)?;
        Ok(Self {
            width: u16::from_le_bytes([body[0], body[1]]),
            height: u16::from_le_bytes([body[2], body[3]]),
        })
    }

    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut body = [0u8; DISPLAY_MODE_BODY_LEN];
        body[0..2].copy_from_slice(&self.width.to_le_bytes());
        body[2..4].copy_from_slice(&self.height.to_le_bytes());
        write_tlv(buf, DISPLAY_MODE_MSG_TYPE, &body);
    }
}

// ---------------------------------------------------------------------------
// INPUT 0x03
// ---------------------------------------------------------------------------
//
// Client -> server input forwarding. The body is `[sub_kind u8]
// [client_time_us u32][event body]`, little-endian. KeySyms (not scan codes)
// travel on the wire so layout mismatches between client and guest desktop do
// not silently corrupt characters. The size comes from `len`, not the
// sub-kind.
//
//   pointer-move    sub 0x01  [x:i16][y:i16]                    len 9
//   pointer-button  sub 0x02  [x:i16][y:i16][button:u8][down:u8] len 11
//   wheel           sub 0x03  [dx:i16][dy:i16]                  len 9
//   key-down        sub 0x04  [keysym:u32]                      len 9
//   key-up          sub 0x05  [keysym:u32]                      len 9

const SUB_POINTER_MOVE: u8 = 0x01;
const SUB_POINTER_BUTTON: u8 = 0x02;
const SUB_WHEEL: u8 = 0x03;
const SUB_KEY_DOWN: u8 = 0x04;
const SUB_KEY_UP: u8 = 0x05;

/// Bytes of an INPUT body before the event body: sub-kind and time.
const INPUT_PREFIX_LEN: usize = 5;

/// The longest INPUT message on the wire, header included
/// ([`InputEvent::PointerButton`]: 3 + 11).
pub const INPUT_MAX_SIZE: usize = 14;

/// One input event, without its timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    PointerMove {
        x: i16,
        y: i16,
    },
    PointerButton {
        x: i16,
        y: i16,
        button: u8,
        down: bool,
    },
    /// Scroll, in **notches** (one detent of a wheel is 1). Positive `dy`
    /// scrolls down and positive `dx` right. Never pixels: a backend turns
    /// each notch into one wheel click. The decoder keeps whatever the wire
    /// carried; the server clamps it before injecting.
    Wheel {
        dx: i16,
        dy: i16,
    },
    KeyDown {
        keysym: u32,
    },
    KeyUp {
        keysym: u32,
    },
}

/// One INPUT message: the event and the client's monotonic clock when it was
/// made (microseconds, truncated to `u32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputMsg {
    pub event: InputEvent,
    pub client_time_us: u32,
}

impl InputMsg {
    /// Body length (`len`) of an INPUT with this sub-kind byte, or `None` for a
    /// sub-kind this build does not know.
    pub fn body_len(sub_kind: u8) -> Option<usize> {
        match sub_kind {
            SUB_POINTER_MOVE | SUB_WHEEL | SUB_KEY_DOWN | SUB_KEY_UP => Some(INPUT_PREFIX_LEN + 4),
            SUB_POINTER_BUTTON => Some(INPUT_PREFIX_LEN + 6),
            _ => None,
        }
    }

    /// Decode a body. [`ProtocolError::TooShort`] for fewer bytes than the
    /// sub-kind needs, [`ProtocolError::UnknownSubKind`] for a sub-kind this
    /// build does not know. Bytes past the sub-kind's size are ignored.
    pub fn decode_body(body: &[u8]) -> Result<Self, ProtocolError> {
        check_body(body, 1)?;
        let sub_kind = body[0];
        let required = Self::body_len(sub_kind).ok_or(ProtocolError::UnknownSubKind(sub_kind))?;
        check_body(body, required)?;
        let client_time_us = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
        let d = &body[INPUT_PREFIX_LEN..];
        let event = match sub_kind {
            SUB_POINTER_MOVE => InputEvent::PointerMove {
                x: i16::from_le_bytes([d[0], d[1]]),
                y: i16::from_le_bytes([d[2], d[3]]),
            },
            SUB_POINTER_BUTTON => InputEvent::PointerButton {
                x: i16::from_le_bytes([d[0], d[1]]),
                y: i16::from_le_bytes([d[2], d[3]]),
                button: d[4],
                down: d[5] != 0,
            },
            SUB_WHEEL => InputEvent::Wheel {
                dx: i16::from_le_bytes([d[0], d[1]]),
                dy: i16::from_le_bytes([d[2], d[3]]),
            },
            SUB_KEY_DOWN => InputEvent::KeyDown {
                keysym: u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
            },
            SUB_KEY_UP => InputEvent::KeyUp {
                keysym: u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
            },
            // `body_len` answered `Some` above, so the sub-kind is one of the
            // five; fail like an unknown one rather than panic.
            other => return Err(ProtocolError::UnknownSubKind(other)),
        };
        Ok(Self {
            event,
            client_time_us,
        })
    }

    /// Write the whole message (header included) into `out` and return its
    /// length (`out[..len]` is the wire form). No allocation: pointer moves are
    /// the hottest message a client sends.
    pub fn encode_into(&self, out: &mut [u8; INPUT_MAX_SIZE]) -> usize {
        out[0] = INPUT_MSG_TYPE;
        out[3 + 1..3 + 5].copy_from_slice(&self.client_time_us.to_le_bytes());
        let d = 3 + INPUT_PREFIX_LEN;
        let sub_kind = match self.event {
            InputEvent::PointerMove { x, y } => {
                out[d..d + 2].copy_from_slice(&x.to_le_bytes());
                out[d + 2..d + 4].copy_from_slice(&y.to_le_bytes());
                SUB_POINTER_MOVE
            }
            InputEvent::PointerButton { x, y, button, down } => {
                out[d..d + 2].copy_from_slice(&x.to_le_bytes());
                out[d + 2..d + 4].copy_from_slice(&y.to_le_bytes());
                out[d + 4] = button;
                out[d + 5] = u8::from(down);
                SUB_POINTER_BUTTON
            }
            InputEvent::Wheel { dx, dy } => {
                out[d..d + 2].copy_from_slice(&dx.to_le_bytes());
                out[d + 2..d + 4].copy_from_slice(&dy.to_le_bytes());
                SUB_WHEEL
            }
            InputEvent::KeyDown { keysym } => {
                out[d..d + 4].copy_from_slice(&keysym.to_le_bytes());
                SUB_KEY_DOWN
            }
            InputEvent::KeyUp { keysym } => {
                out[d..d + 4].copy_from_slice(&keysym.to_le_bytes());
                SUB_KEY_UP
            }
        };
        out[3] = sub_kind;
        let body_len = Self::body_len(sub_kind).expect("a sub-kind this build encodes");
        out[1..3].copy_from_slice(&(body_len as u16).to_le_bytes());
        TLV_HEADER + body_len
    }

    /// Append the whole message, header included.
    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut out = [0u8; INPUT_MAX_SIZE];
        let n = self.encode_into(&mut out);
        buf.extend_from_slice(&out[..n]);
    }
}

const TLV_HEADER: usize = crate::stream::TLV_HEADER_LEN;

// ---------------------------------------------------------------------------
// The framing loop
// ---------------------------------------------------------------------------
//
// The server used to walk the feedback stream inside `IoBridge`
// (`dispatch_feedback_bytes`), which made the largest hand-written parser on
// the server impossible to fuzz without linking the AGPL lib. The framing --
// which type byte means how many bytes, what is a partial message, what is
// skipped -- lives here; the lib keeps the policy (the per-message HELLO gate
// and the handlers).

/// One message read off the feedback stream.
#[derive(Debug, Clone, PartialEq)]
pub enum FeedbackMsg {
    Hello(HelloMsg),
    DecodeError(DecodeErrorMsg),
    ResetRequest(ResetRequest),
    DisplayInfo(DisplayInfoMsg),
    DisplayMode(DisplayModeMsg),
    StatsSubscribe(StatsSubscribe),
    #[cfg(not(target_arch = "wasm32"))]
    TraceSubscribe(TraceSubscribe),
    Input(InputMsg),
    /// A type this build does not know; its `len` bytes were skipped.
    Unknown(u8),
    /// An INPUT whose sub-kind this build does not know; skipped by `len`.
    UnknownInputSubKind(u8),
    /// A known type whose body did not decode (a short body, an undefined
    /// reset reason, a STATS_SUBSCRIBE or TRACE_SUBSCRIBE `on` that is
    /// neither 0 nor 1); skipped by `len`, the stream stays in step.
    Malformed(u8),
}

impl FeedbackMsg {
    /// The message's type byte, `None` for the skips that carry no registered
    /// type of their own.
    pub fn type_byte(&self) -> Option<u8> {
        match self {
            Self::Hello(_) => Some(HELLO_MSG_TYPE),
            Self::DecodeError(_) => Some(DECODE_ERROR_MSG_TYPE),
            Self::ResetRequest(_) => Some(RESET_REQUEST_MSG_TYPE),
            Self::DisplayInfo(_) => Some(DISPLAY_INFO_MSG_TYPE),
            Self::DisplayMode(_) => Some(DISPLAY_MODE_MSG_TYPE),
            Self::StatsSubscribe(_) => Some(STATS_SUBSCRIBE_MSG_TYPE),
            #[cfg(not(target_arch = "wasm32"))]
            Self::TraceSubscribe(_) => Some(TRACE_SUBSCRIBE_MSG_TYPE),
            Self::Input(_) | Self::UnknownInputSubKind(_) => Some(INPUT_MSG_TYPE),
            Self::Unknown(_) | Self::Malformed(_) => None,
        }
    }

    fn from_tlv(ty: u8, body: &[u8]) -> Self {
        match ty {
            HELLO_MSG_TYPE => HelloMsg::decode_body(body).map_or(Self::Malformed(ty), Self::Hello),
            DECODE_ERROR_MSG_TYPE => {
                DecodeErrorMsg::decode_body(body).map_or(Self::Malformed(ty), Self::DecodeError)
            }
            RESET_REQUEST_MSG_TYPE => {
                ResetRequest::decode_body(body).map_or(Self::Malformed(ty), Self::ResetRequest)
            }
            DISPLAY_INFO_MSG_TYPE => {
                DisplayInfoMsg::decode_body(body).map_or(Self::Malformed(ty), Self::DisplayInfo)
            }
            DISPLAY_MODE_MSG_TYPE => {
                DisplayModeMsg::decode_body(body).map_or(Self::Malformed(ty), Self::DisplayMode)
            }
            STATS_SUBSCRIBE_MSG_TYPE => {
                StatsSubscribe::decode_body(body).map_or(Self::Malformed(ty), Self::StatsSubscribe)
            }
            #[cfg(not(target_arch = "wasm32"))]
            TRACE_SUBSCRIBE_MSG_TYPE => {
                TraceSubscribe::decode_body(body).map_or(Self::Malformed(ty), Self::TraceSubscribe)
            }
            INPUT_MSG_TYPE => match InputMsg::decode_body(body) {
                Ok(m) => Self::Input(m),
                Err(ProtocolError::UnknownSubKind(s)) => Self::UnknownInputSubKind(s),
                Err(_) => Self::Malformed(ty),
            },
            other => Self::Unknown(other),
        }
    }
}

/// What [`FeedbackStreamReader::next`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// A complete message (or a skip); the reader moved past it.
    Msg(FeedbackMsg),
    /// The buffer is empty or ends inside a message. Push more bytes.
    NeedMore,
    /// A `len` over the cap: the stream is failed for good and every later
    /// call is [`Next::NeedMore`].
    Failed(TlvError),
}

/// Reassembles feedback-stream messages from the byte chunks a QUIC stream
/// delivers (the stream-kind byte already consumed). A stream read can split
/// one write across several deliveries, so the unread tail of one push is kept
/// for the next. One reader per sender: bytes from one connection must never
/// complete a partial message from another.
///
/// The caller drives it message by message so it can apply policy between
/// them: [`peek_type`](Self::peek_type) is the first unread byte (the HELLO
/// gate reads it before each [`next`](Self::next)), and
/// [`discard`](Self::discard) drops the rest of the buffer.
#[derive(Debug)]
pub struct FeedbackStreamReader {
    tlv: TlvReader,
}

impl Default for FeedbackStreamReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedbackStreamReader {
    pub fn new() -> Self {
        Self {
            tlv: TlvReader::client(),
        }
    }

    /// Append a chunk read from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        self.tlv.push(bytes);
    }

    /// The type byte of the next unread message, if any byte is unread.
    pub fn peek_type(&self) -> Option<u8> {
        self.tlv.peek_type()
    }

    /// Unread bytes. At most one header and one `len` of body after any
    /// [`Next::NeedMore`].
    pub fn pending_len(&self) -> usize {
        self.tlv.pending_len()
    }

    /// Drop every unread byte.
    pub fn discard(&mut self) {
        self.tlv.discard();
    }

    /// `true` after a `len` over the cap: the reader reads nothing more.
    pub fn is_failed(&self) -> bool {
        self.tlv.is_failed()
    }

    /// Read one message. A message is consumed only when it is complete.
    #[allow(
        clippy::should_implement_trait,
        reason = "not an Iterator: it ends with NeedMore, not None, and resumes after a push"
    )]
    pub fn next(&mut self) -> Next {
        match self.tlv.next() {
            None => Next::NeedMore,
            Some(Err(e)) => Next::Failed(e),
            Some(Ok((ty, body))) => Next::Msg(FeedbackMsg::from_tlv(ty, &body)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn enc<F: FnOnce(&mut Vec<u8>)>(f: F) -> Vec<u8> {
        let mut v = Vec::new();
        f(&mut v);
        v
    }

    fn read_all(bytes: &[u8]) -> Vec<FeedbackMsg> {
        let mut r = FeedbackStreamReader::new();
        r.push(bytes);
        let mut out = Vec::new();
        loop {
            match r.next() {
                Next::Msg(m) => out.push(m),
                Next::NeedMore => return out,
                Next::Failed(e) => panic!("stream failed: {e}"),
            }
        }
    }

    fn hello_bytes() -> Vec<u8> {
        enc(|b| {
            HelloMsg {
                caps: ClientCapabilities {
                    supports_h264: true,
                    input_echo: false,
                },
            }
            .encode(b)
        })
    }

    #[test]
    fn client_stream_types_are_registered_and_distinct() {
        // One sample of every variant that carries a registered type; the
        // exhaustive match makes a new variant a compile error here.
        let samples = [
            FeedbackMsg::Hello(HelloMsg {
                caps: ClientCapabilities::default(),
            }),
            FeedbackMsg::DecodeError(DecodeErrorMsg {
                codec: 0,
                tile_x: 0,
                tile_y: 0,
                error_code: 0,
            }),
            FeedbackMsg::ResetRequest(ResetRequest {
                reason: ResetReason::GateReset,
                frame_seq: 0,
            }),
            FeedbackMsg::DisplayInfo(DisplayInfoMsg {
                max_width: 0,
                max_height: 0,
                scale_milli: 0,
                mm_width: 0,
                mm_height: 0,
            }),
            FeedbackMsg::DisplayMode(DisplayModeMsg {
                width: 0,
                height: 0,
            }),
            FeedbackMsg::StatsSubscribe(StatsSubscribe { on: true }),
            FeedbackMsg::TraceSubscribe(TraceSubscribe { on: true }),
            FeedbackMsg::Input(InputMsg {
                event: InputEvent::KeyUp { keysym: 0 },
                client_time_us: 0,
            }),
        ];
        for s in &samples {
            match s {
                FeedbackMsg::Hello(_)
                | FeedbackMsg::DecodeError(_)
                | FeedbackMsg::ResetRequest(_)
                | FeedbackMsg::DisplayInfo(_)
                | FeedbackMsg::DisplayMode(_)
                | FeedbackMsg::StatsSubscribe(_)
                | FeedbackMsg::TraceSubscribe(_)
                | FeedbackMsg::Input(_)
                | FeedbackMsg::Unknown(_)
                | FeedbackMsg::UnknownInputSubKind(_)
                | FeedbackMsg::Malformed(_) => {}
            }
            let t = s.type_byte().expect("a registered type");
            assert!(
                CLIENT_STREAM_TYPES.iter().any(|(v, _)| *v == t),
                "{s:?}: type {t:#04x} is not in CLIENT_STREAM_TYPES"
            );
        }
        // Every registered type is covered by a sample, so a type added to the
        // table without a message fails here.
        for (v, name) in CLIENT_STREAM_TYPES {
            assert!(
                samples.iter().any(|s| s.type_byte() == Some(*v)),
                "{name} ({v:#04x}) has no message"
            );
        }
        let mut seen = std::collections::HashSet::new();
        for (v, name) in CLIENT_STREAM_TYPES {
            assert_ne!(*v, 0, "{name}: 0x00 is invalid in every namespace");
            assert!(seen.insert(*v), "{name}: type {v:#04x} defined twice");
        }
        // Dense from 0x01.
        for i in 1..=CLIENT_STREAM_TYPES.len() as u8 {
            assert!(seen.contains(&i), "type {i:#04x} skipped");
        }
    }

    #[test]
    fn unknown_stream_type_is_skipped() {
        let mut wire = vec![0x7E, 3, 0, 0xAA, 0xBB, 0xCC];
        wire.extend(hello_bytes());
        let got = read_all(&wire);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], FeedbackMsg::Unknown(0x7E));
        assert!(matches!(got[1], FeedbackMsg::Hello(_)));
    }

    #[test]
    fn unknown_input_sub_kind_is_skipped() {
        let mut wire = vec![INPUT_MSG_TYPE, 9, 0, 0x7F, 1, 2, 3, 4, 5, 6, 7, 8];
        wire.extend(hello_bytes());
        let got = read_all(&wire);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], FeedbackMsg::UnknownInputSubKind(0x7F));
        assert!(matches!(got[1], FeedbackMsg::Hello(_)));
    }

    #[test]
    fn a_malformed_body_is_skipped_and_the_stream_stays_in_step() {
        let mut wire = Vec::new();
        // Undefined reset reason, STATS_SUBSCRIBE on = 7, TRACE_SUBSCRIBE
        // on = 9, short HELLO (len 0).
        wire.extend([RESET_REQUEST_MSG_TYPE, 5, 0, 9, 0, 0, 0, 0]);
        wire.extend([STATS_SUBSCRIBE_MSG_TYPE, 1, 0, 7]);
        wire.extend([TRACE_SUBSCRIBE_MSG_TYPE, 1, 0, 9]);
        wire.extend([HELLO_MSG_TYPE, 0, 0]);
        wire.extend(hello_bytes());
        let got = read_all(&wire);
        assert_eq!(
            got[..4],
            [
                FeedbackMsg::Malformed(RESET_REQUEST_MSG_TYPE),
                FeedbackMsg::Malformed(STATS_SUBSCRIBE_MSG_TYPE),
                FeedbackMsg::Malformed(TRACE_SUBSCRIBE_MSG_TYPE),
                FeedbackMsg::Malformed(HELLO_MSG_TYPE),
            ]
        );
        assert!(matches!(got[4], FeedbackMsg::Hello(_)));
    }

    #[test]
    fn a_longer_body_than_known_is_read_for_the_known_fields() {
        // Append-only growth: trailing bytes inside `len` are ignored.
        let got = read_all(&[HELLO_MSG_TYPE, 3, 0, CAP_H264, 0xEE, 0xFF]);
        assert_eq!(
            got,
            [FeedbackMsg::Hello(HelloMsg {
                caps: ClientCapabilities {
                    supports_h264: true,
                    input_echo: false
                }
            })]
        );
    }

    #[test]
    fn over_cap_len_fails_the_feedback_stream_for_good() {
        let mut r = FeedbackStreamReader::new();
        r.push(&[INPUT_MSG_TYPE, 0xFD, 0x03]); // 1021
        assert!(matches!(r.next(), Next::Failed(_)));
        r.push(&hello_bytes());
        assert_eq!(r.next(), Next::NeedMore);
    }

    #[test]
    fn hello_cap_bits_are_disjoint_single_bits() {
        let all = [
            CAP_H264,
            CAP_COPY,
            CAP_TILE_DELTA,
            CAP_H264_TILE_MASK,
            CAP_INPUT_ECHO,
        ];
        let mut union = 0u8;
        for bit in all {
            assert_eq!(bit.count_ones(), 1);
            assert_eq!(union & bit, 0, "{bit:#04x} overlaps an earlier cap");
            union |= bit;
        }
        assert_eq!(HELLO_CAPS_RESERVED_MASK & union, 0);
        assert_eq!(HELLO_CAPS_RESERVED_MASK | union, 0xFF);
    }

    // --- golden bytes: one test per message ----------------------------

    #[test]
    fn hello_golden() {
        let h = |h264, echo| {
            enc(|b| {
                HelloMsg {
                    caps: ClientCapabilities {
                        supports_h264: h264,
                        input_echo: echo,
                    },
                }
                .encode(b)
            })
        };
        assert_eq!(h(false, false), [0x01, 0x01, 0x00, 0x00]);
        assert_eq!(h(true, false), [0x01, 0x01, 0x00, 0x01]);
        assert_eq!(h(true, true), [0x01, 0x01, 0x00, 0x11]);
        assert_eq!(h(true, false).len(), HELLO_SIZE);
        // The server ignores reserved bits and does not read the reserved caps.
        let got = read_all(&[0x01, 0x01, 0x00, 0xF0]);
        assert_eq!(
            got,
            [FeedbackMsg::Hello(HelloMsg {
                caps: ClientCapabilities {
                    supports_h264: false,
                    input_echo: true
                }
            })]
        );
    }

    #[test]
    fn input_golden_all_five_sub_kinds() {
        let t = 0x0A0B_0C0Du32;
        let e = |event| {
            enc(|b| {
                InputMsg {
                    event,
                    client_time_us: t,
                }
                .encode(b)
            })
        };
        assert_eq!(
            e(InputEvent::PointerMove { x: 0x0102, y: -2 }),
            [
                0x03, 0x09, 0x00, 0x01, 0x0D, 0x0C, 0x0B, 0x0A, 0x02, 0x01, 0xFE, 0xFF
            ]
        );
        assert_eq!(
            e(InputEvent::PointerButton {
                x: 0x0102,
                y: 0x0304,
                button: 3,
                down: true
            }),
            [
                0x03, 0x0B, 0x00, 0x02, 0x0D, 0x0C, 0x0B, 0x0A, 0x02, 0x01, 0x04, 0x03, 3, 1
            ]
        );
        assert_eq!(
            e(InputEvent::Wheel { dx: -1, dy: 2 }),
            [
                0x03, 0x09, 0x00, 0x03, 0x0D, 0x0C, 0x0B, 0x0A, 0xFF, 0xFF, 0x02, 0x00
            ]
        );
        assert_eq!(
            e(InputEvent::KeyDown { keysym: 0xFF0D }),
            [
                0x03, 0x09, 0x00, 0x04, 0x0D, 0x0C, 0x0B, 0x0A, 0x0D, 0xFF, 0x00, 0x00
            ]
        );
        assert_eq!(
            e(InputEvent::KeyUp {
                keysym: 0x0100_0041
            }),
            [
                0x03, 0x09, 0x00, 0x05, 0x0D, 0x0C, 0x0B, 0x0A, 0x41, 0x00, 0x00, 0x01
            ]
        );
        // The longest message is the declared maximum.
        let mut max = 0;
        for ev in [
            InputEvent::PointerMove { x: 0, y: 0 },
            InputEvent::PointerButton {
                x: 0,
                y: 0,
                button: 0,
                down: false,
            },
            InputEvent::Wheel { dx: 0, dy: 0 },
            InputEvent::KeyDown { keysym: 0 },
            InputEvent::KeyUp { keysym: 0 },
        ] {
            max = max.max(e(ev).len());
        }
        assert_eq!(max, INPUT_MAX_SIZE);
    }

    #[test]
    fn display_info_golden() {
        let b = enc(|b| {
            DisplayInfoMsg {
                max_width: 0x0102,
                max_height: 0x0304,
                scale_milli: 0x0506,
                mm_width: 0x0708,
                mm_height: 0x090A,
            }
            .encode(b)
        });
        assert_eq!(
            b,
            [
                0x04, 0x0A, 0x00, 0x02, 0x01, 0x04, 0x03, 0x06, 0x05, 0x08, 0x07, 0x0A, 0x09
            ]
        );
        assert_eq!(b.len(), DISPLAY_INFO_SIZE);
    }

    #[test]
    fn display_mode_golden() {
        let b = enc(|b| {
            DisplayModeMsg {
                width: 0x0780,
                height: 0x0438,
            }
            .encode(b)
        });
        assert_eq!(b, [0x05, 0x04, 0x00, 0x80, 0x07, 0x38, 0x04]);
        assert_eq!(b.len(), DISPLAY_MODE_SIZE);
    }

    #[test]
    fn reset_request_golden() {
        let b = enc(|b| {
            ResetRequest {
                reason: ResetReason::GateReset,
                frame_seq: 0x0102_0304,
            }
            .encode(b)
        });
        assert_eq!(b, [0x06, 0x05, 0x00, 0x04, 0x04, 0x03, 0x02, 0x01]);
        assert_eq!(b.len(), RESET_REQUEST_SIZE);
    }

    #[test]
    fn stats_subscribe_golden() {
        assert_eq!(
            enc(|b| StatsSubscribe { on: true }.encode(b)),
            [0x07, 0x01, 0x00, 0x01]
        );
        assert_eq!(
            enc(|b| StatsSubscribe { on: false }.encode(b)),
            [0x07, 0x01, 0x00, 0x00]
        );
    }

    #[test]
    fn trace_subscribe_golden() {
        assert_eq!(
            enc(|b| TraceSubscribe { on: true }.encode(b)),
            [0x08, 0x01, 0x00, 0x01]
        );
        assert_eq!(
            enc(|b| TraceSubscribe { on: false }.encode(b)),
            [0x08, 0x01, 0x00, 0x00]
        );
        let got = read_all(&[0x08, 0x01, 0x00, 0x01, 0xAA]);
        assert_eq!(
            got,
            [FeedbackMsg::TraceSubscribe(TraceSubscribe { on: true })]
        );
    }

    #[test]
    fn decode_error_golden() {
        let b = enc(|b| {
            DecodeErrorMsg {
                codec: 2,
                tile_x: 0x0102,
                tile_y: 0x0304,
                error_code: DecodeErrorCode::IndexOob as u8,
            }
            .encode(b)
        });
        assert_eq!(b, [0x02, 0x06, 0x00, 0x02, 0x02, 0x01, 0x04, 0x03, 0x05]);
        assert_eq!(b.len(), DECODE_ERROR_SIZE);
        // Coordinates past 255 survive.
        let got = read_all(&b);
        assert_eq!(
            got,
            [FeedbackMsg::DecodeError(DecodeErrorMsg {
                codec: 2,
                tile_x: 0x0102,
                tile_y: 0x0304,
                error_code: 5
            })]
        );
    }

    #[test]
    fn reset_request_hostile_body() {
        for len in 0..RESET_REQUEST_BODY_LEN {
            assert_eq!(
                ResetRequest::decode_body(&[1, 1, 2, 3, 4][..len]),
                Err(ProtocolError::TooShort {
                    expected: RESET_REQUEST_BODY_LEN,
                    got: len
                })
            );
        }
        for reason in [0u8, 5, 0x7F, 0xFF] {
            assert_eq!(
                ResetRequest::decode_body(&[reason, 0, 0, 0, 0]),
                Err(ProtocolError::UndefinedValue {
                    field: "reset reason",
                    value: reason
                })
            );
        }
    }

    // --- The moved codecs ------------------------------------------

    /// Exhaustive on purpose: adding a `DecodeErrorCode` variant fails to
    /// compile here until `ALL` (and so the tests below) know about it.
    fn all_is_complete(c: DecodeErrorCode) -> usize {
        match c {
            DecodeErrorCode::PayloadTooShort => 0,
            DecodeErrorCode::CountOutOfRange => 1,
            DecodeErrorCode::ThinUncachedPalette => 2,
            DecodeErrorCode::BundledTruncated => 3,
            DecodeErrorCode::IndexOob => 4,
            DecodeErrorCode::RleOvershoot => 5,
            DecodeErrorCode::RleUndershoot => 6,
            DecodeErrorCode::Cdf53BadPass => 7,
            DecodeErrorCode::Cdf53Truncated => 8,
            DecodeErrorCode::Cdf53RleLength => 9,
        }
    }

    #[test]
    fn all_lists_every_variant() {
        for (i, c) in DecodeErrorCode::ALL.iter().enumerate() {
            assert_eq!(all_is_complete(*c), i, "ALL is out of order at {i}");
            assert_eq!(*c as u8 as usize, i + 1, "codes are 1-based and dense");
        }
    }

    #[test]
    fn decode_error_code_try_from_accepts_exactly_the_defined_codes() {
        for v in 0..=u8::MAX {
            let got = DecodeErrorCode::try_from(v);
            match DecodeErrorCode::ALL.iter().find(|c| **c as u8 == v) {
                Some(c) => assert_eq!(got, Ok(*c), "code {v}"),
                None => assert_eq!(
                    got,
                    Err(ProtocolError::UndefinedValue {
                        field: "DecodeErrorCode",
                        value: v
                    }),
                    "code {v}"
                ),
            }
        }
        // The bounds of the defined range, against the table's own size.
        assert!(DecodeErrorCode::try_from(0).is_err());
        assert!(DecodeErrorCode::try_from(DecodeErrorCode::ALL.len() as u8).is_ok());
        assert!(DecodeErrorCode::try_from(DecodeErrorCode::ALL.len() as u8 + 1).is_err());
    }

    proptest! {
        #[test]
        fn input_roundtrip(
            sub in 0u8..5, a: i16, b: i16, c: u8, d: bool, k: u32, t: u32,
        ) {
            let event = match sub {
                0 => InputEvent::PointerMove { x: a, y: b },
                1 => InputEvent::PointerButton { x: a, y: b, button: c, down: d },
                2 => InputEvent::Wheel { dx: a, dy: b },
                3 => InputEvent::KeyDown { keysym: k },
                _ => InputEvent::KeyUp { keysym: k },
            };
            let m = InputMsg { event, client_time_us: t };
            let wire = enc(|v| m.encode(v));
            prop_assert_eq!(read_all(&wire), vec![FeedbackMsg::Input(m)]);
        }

        #[test]
        fn decoders_never_panic(data in proptest::collection::vec(any::<u8>(), 0..64)) {
            let mut r = FeedbackStreamReader::new();
            r.push(&data);
            while let Next::Msg(_) = r.next() {}
        }

        #[test]
        fn chunking_does_not_change_the_messages(
            cuts in proptest::collection::vec(0usize..80, 0..6),
        ) {
            let mut wire = hello_bytes();
            wire.extend(enc(|b| InputMsg {
                event: InputEvent::PointerButton { x: 1, y: 2, button: 1, down: true },
                client_time_us: 77,
            }.encode(b)));
            wire.extend([0x55, 2, 0, 9, 9]);
            wire.extend(enc(|b| StatsSubscribe { on: true }.encode(b)));
            wire.extend(enc(|b| TraceSubscribe { on: false }.encode(b)));
            let whole = read_all(&wire);
            let mut points: Vec<usize> = cuts.into_iter().map(|c| c % (wire.len() + 1)).collect();
            points.push(0);
            points.push(wire.len());
            points.sort_unstable();
            let mut r = FeedbackStreamReader::new();
            let mut got = Vec::new();
            for w in points.windows(2) {
                r.push(&wire[w[0]..w[1]]);
                while let Next::Msg(m) = r.next() {
                    got.push(m);
                }
            }
            prop_assert_eq!(got, whole);
        }
    }
}
