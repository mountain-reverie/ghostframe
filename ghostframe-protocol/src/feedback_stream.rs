// SPDX-License-Identifier: MIT OR Apache-2.0
//! The client -> server feedback stream's message-type namespace, in one
//! place.
//!
//! Every message on the reliable bidirectional feedback stream starts with a
//! one-byte type. Those bytes used to be defined independently in
//! `ghostframe-lib` (server) and `ghostframe-client-core` (client), so a new
//! type added on one side could collide with an existing one on the other
//! and nothing would notice. Defining them here, once, makes a collision a
//! failing test in this file ([`tests::stream_message_types_are_distinct`]).
//!
//! Both crates re-export these names so existing paths keep working, and the
//! web client reads them through the wasm getters in
//! `ghostframe-client-wasm/src/constants.rs`.
//!
//! ## What is *not* in this namespace
//!
//! Datagram envelopes ([`crate::protocol::TILE_NACK_ENVELOPE`] = 0x05 and
//! [`crate::fec::feedback::FEC_ACK_V4_MSG_TYPE`] = 0x08) travel as QUIC datagrams, a
//! different channel, and are routed by a different dispatcher. NACK already
//! reuses a byte value that means something else here (0x05); that is
//! harmless only because the channels never share a dispatcher. Never route a byte from one channel through the other's.

use crate::protocol::ProtocolError;

/// Receiver loss/suspension report (see [`crate::feedback::ReceiverFeedback`]).
pub const FEEDBACK_MSG_TYPE: u8 = 0x01;

/// One-shot capability advertisement, `[HELLO_MSG_TYPE, caps]`.
pub const HELLO_MSG_TYPE: u8 = 0x03;
/// Encoded length of a HELLO message.
pub const HELLO_SIZE: usize = 2;

/// Per-tile decode failure report.
pub const DECODE_ERROR_MSG_TYPE: u8 = 0x04;

/// Input event (pointer, wheel, key). A sub-kind byte follows.
pub const INPUT_MSG_TYPE: u8 = 0x05;

/// Client request for a fresh IDR, `[RESET_REQUEST_MSG_TYPE, reason,
/// frame_seq u32 LE]`; see [`ResetRequest`].
pub const RESET_REQUEST_MSG_TYPE: u8 = 0x09;
/// Encoded length of a reset request.
pub const RESET_REQUEST_SIZE: usize = 6;

/// Client display capability advertisement.
pub const DISPLAY_INFO_MSG_TYPE: u8 = 0x07;
/// Client display mode request.
pub const DISPLAY_MODE_MSG_TYPE: u8 = 0x08;

/// Client request to start or stop the server's connection-stats stream,
/// `[STATS_SUBSCRIBE_MSG_TYPE, on]` with `on` 1 or 0; see
/// `ghostframe_protocol::stats::StatsSubscribe`. 0x0A is skipped: it is the frame-ack
/// datagram envelope.
pub const STATS_SUBSCRIBE_MSG_TYPE: u8 = 0x0B;
/// Encoded length of a stats subscribe message.
pub const STATS_SUBSCRIBE_SIZE: usize = 2;

/// HELLO capability bit 0: the client can decode `indices_raw` PalRLE
/// payloads (PalRLE flags bit 1).
pub const HELLO_CAP_INDICES_RAW: u8 = 0x01;
/// HELLO capability bit 1: the client can decode H.264 and sample the
/// resulting `GPUExternalTexture` (`texture_external`). Firefox WebGPU
/// cannot, and sends this bit clear so the server never emits unplayable
/// H.264.
pub const HELLO_CAP_SUPPORTS_H264: u8 = 0x02;
/// HELLO capability bit 2: the client speaks the v2 H.264 feedback -- it sends
/// reset requests (stream 0x09) and, in later phases, frame acks (datagram
/// 0x0A). It does not gate whether H.264 is sent: that is
/// [`HELLO_CAP_SUPPORTS_H264`] alone. Every client reads the 22-byte v2 frame
/// header; this bit says only that the client also gives feedback.
pub const HELLO_CAP_H264_ACKED_REF: u8 = 0x04;
/// HELLO capability bits that must be zero today; the server ignores them.
pub const HELLO_CAPS_RESERVED_MASK: u8 = 0xF8;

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

/// `[0x09][reason u8][frame_seq u32 LE]`: the client asks for an IDR.
/// `frame_seq` is the frame the client was handling when it gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetRequest {
    pub reason: ResetReason,
    pub frame_seq: u32,
}

impl ResetRequest {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(RESET_REQUEST_MSG_TYPE);
        buf.push(self.reason as u8);
        buf.extend_from_slice(&self.frame_seq.to_le_bytes());
    }

    /// `None` for a short buffer, a wrong type byte or an unknown reason. The
    /// stream is length-framed by message type, so bytes past
    /// [`RESET_REQUEST_SIZE`] belong to the next message and are not examined.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < RESET_REQUEST_SIZE || data[0] != RESET_REQUEST_MSG_TYPE {
            return None;
        }
        Some(Self {
            reason: ResetReason::from_u8(data[1])?,
            frame_seq: u32::from_le_bytes(data[2..6].try_into().ok()?),
        })
    }
}

// ---------------------------------------------------------------------------
// DECODE_ERROR 0x04
// ---------------------------------------------------------------------------
//
// These layouts used to live in `ghostframe-lib` (server) and, as hand-built
// byte arrays, in `ghostframe-client-core`. They moved here so the two sides
// share one encoder and one decoder, and so the server's inbound parsers can
// be fuzzed without linking the AGPL lib (review 2026-11-25, WP-6). The code
// moved from AGPL files into this MIT OR Apache-2.0 crate with the owner's
// approval (decision D1).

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
                })
            }
        })
    }
}

/// Encoded length of a DECODE_ERROR message.
pub const DECODE_ERROR_SIZE: usize = 5;

/// `[0x04][codec u8][tile_x u8][tile_y u8][error_code u8]`: a per-tile decode
/// failure report. `error_code` stays a raw byte, so a server accepts (and
/// logs) a code a newer client invented; [`DecodeErrorMsg::code`] maps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeErrorMsg {
    pub codec: u8,
    pub tile_x: u8,
    pub tile_y: u8,
    pub error_code: u8,
}

impl DecodeErrorMsg {
    /// `error_code` as a [`DecodeErrorCode`], `None` for an undefined byte.
    pub fn code(&self) -> Option<DecodeErrorCode> {
        DecodeErrorCode::try_from(self.error_code).ok()
    }

    /// `None` for a short buffer or a wrong type byte. Bytes past
    /// [`DECODE_ERROR_SIZE`] belong to the next message.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < DECODE_ERROR_SIZE {
            return None;
        }
        if data[0] != DECODE_ERROR_MSG_TYPE {
            return None;
        }
        Some(Self {
            codec: data[1],
            tile_x: data[2],
            tile_y: data[3],
            error_code: data[4],
        })
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(DECODE_ERROR_MSG_TYPE);
        buf.push(self.codec);
        buf.push(self.tile_x);
        buf.push(self.tile_y);
        buf.push(self.error_code);
    }
}

// ---------------------------------------------------------------------------
// HELLO 0x03
// ---------------------------------------------------------------------------

/// What the client says it can do. HELLO capability bits (see the
/// `HELLO_CAP_*` constants); bits 3..7 are reserved and the decoder ignores
/// them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub indices_raw_enabled: bool,
    /// `true` if the client positively asserts it can decode and render
    /// H.264 frames. Default `false` is conservative: until HELLO arrives,
    /// the server stays in TileCodec mode so a Firefox client that connects
    /// without ever sending a HELLO never receives unplayable H.264.
    pub supports_h264: bool,
    /// `true` if the client sends the v2 H.264 feedback (HELLO bit 2): reset
    /// requests now, frame acks later. Recorded for later phases; it does not
    /// gate H.264 -- `supports_h264` does.
    pub h264_acked_ref: bool,
}

/// `[0x03][caps u8]`: the one-shot capability advertisement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloMsg {
    pub caps: ClientCapabilities,
}

impl HelloMsg {
    /// `None` for a short buffer or a wrong type byte.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < HELLO_SIZE {
            return None;
        }
        if data[0] != HELLO_MSG_TYPE {
            return None;
        }
        let caps_byte = data[1];
        Some(Self {
            caps: ClientCapabilities {
                indices_raw_enabled: (caps_byte & HELLO_CAP_INDICES_RAW) != 0,
                supports_h264: (caps_byte & HELLO_CAP_SUPPORTS_H264) != 0,
                h264_acked_ref: (caps_byte & HELLO_CAP_H264_ACKED_REF) != 0,
            },
        })
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(HELLO_MSG_TYPE);
        let mut caps_byte = 0u8;
        if self.caps.indices_raw_enabled {
            caps_byte |= HELLO_CAP_INDICES_RAW;
        }
        if self.caps.supports_h264 {
            caps_byte |= HELLO_CAP_SUPPORTS_H264;
        }
        if self.caps.h264_acked_ref {
            caps_byte |= HELLO_CAP_H264_ACKED_REF;
        }
        buf.push(caps_byte);
    }
}

// ---------------------------------------------------------------------------
// DISPLAY_INFO 0x07 and DISPLAY_MODE 0x08
// ---------------------------------------------------------------------------
//
// Wire formats, all big-endian:
//   DisplayInfo  [0x07][max_w:u16][max_h:u16][scale_milli:u16][mm_w:u16][mm_h:u16]  11 bytes
//   DisplayMode  [0x08][w:u16][h:u16]                                                5 bytes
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

/// Encoded length of a DISPLAY_INFO message.
pub const DISPLAY_INFO_SIZE: usize = 11;
/// Encoded length of a DISPLAY_MODE message.
pub const DISPLAY_MODE_SIZE: usize = 5;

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
    /// `None` for a short buffer or a wrong type byte.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < DISPLAY_INFO_SIZE {
            return None;
        }
        if data[0] != DISPLAY_INFO_MSG_TYPE {
            return None;
        }
        Some(Self {
            max_width: u16::from_be_bytes([data[1], data[2]]),
            max_height: u16::from_be_bytes([data[3], data[4]]),
            scale_milli: u16::from_be_bytes([data[5], data[6]]),
            mm_width: u16::from_be_bytes([data[7], data[8]]),
            mm_height: u16::from_be_bytes([data[9], data[10]]),
        })
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(DISPLAY_INFO_MSG_TYPE);
        buf.extend_from_slice(&self.max_width.to_be_bytes());
        buf.extend_from_slice(&self.max_height.to_be_bytes());
        buf.extend_from_slice(&self.scale_milli.to_be_bytes());
        buf.extend_from_slice(&self.mm_width.to_be_bytes());
        buf.extend_from_slice(&self.mm_height.to_be_bytes());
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
    /// `None` for a short buffer or a wrong type byte.
    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < DISPLAY_MODE_SIZE {
            return None;
        }
        if data[0] != DISPLAY_MODE_MSG_TYPE {
            return None;
        }
        Some(Self {
            width: u16::from_be_bytes([data[1], data[2]]),
            height: u16::from_be_bytes([data[3], data[4]]),
        })
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(DISPLAY_MODE_MSG_TYPE);
        buf.extend_from_slice(&self.width.to_be_bytes());
        buf.extend_from_slice(&self.height.to_be_bytes());
    }
}

// ---------------------------------------------------------------------------
// INPUT 0x05
// ---------------------------------------------------------------------------
//
// Browser -> server input forwarding. The sub-kind byte after the message
// type selects pointer-move / pointer-button / wheel / key-down / key-up.
// KeySyms (not scan codes) travel on the wire so layout mismatches between
// browser host and guest desktop do not silently corrupt characters. All
// multi-byte fields are big-endian, matching FEEDBACK/HELLO/DECODE_ERROR.
//
//   pointer-move    [0x05][0x01][x:i16][y:i16]                    6 bytes
//   pointer-button  [0x05][0x02][x:i16][y:i16][button:u8][down:u8] 8 bytes
//   wheel           [0x05][0x03][dx:i16][dy:i16]                  6 bytes
//   key-down        [0x05][0x04][keysym:u32]                      6 bytes
//   key-up          [0x05][0x05][keysym:u32]                      6 bytes

const SUB_POINTER_MOVE: u8 = 0x01;
const SUB_POINTER_BUTTON: u8 = 0x02;
const SUB_WHEEL: u8 = 0x03;
const SUB_KEY_DOWN: u8 = 0x04;
const SUB_KEY_UP: u8 = 0x05;

/// The longest INPUT message ([`InputMsg::PointerButton`]), in bytes.
pub const INPUT_MAX_SIZE: usize = 8;

/// One input event, as it travels on the feedback stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputMsg {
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

impl InputMsg {
    /// Wire size in bytes of an INPUT message with this sub-kind byte, or
    /// `None` for a sub-kind this build does not know.
    ///
    /// The feedback-stream dispatcher needs the size *before* it has a
    /// complete message (to decide between "wait for more bytes" and "drop
    /// the buffer"), so the sizes live here, next to the decoder that
    /// consumes them. `required_len_matches_decoder_consumed_length` pins the
    /// two together.
    pub fn required_len(sub_kind: u8) -> Option<usize> {
        match sub_kind {
            SUB_POINTER_MOVE | SUB_WHEEL | SUB_KEY_DOWN | SUB_KEY_UP => Some(6),
            SUB_POINTER_BUTTON => Some(8),
            _ => None,
        }
    }

    /// Returns `Some((msg, consumed_bytes))` on success, `None` on:
    ///   - empty input
    ///   - byte[0] != [`INPUT_MSG_TYPE`]
    ///   - unknown sub-kind (byte[1] not in {0x01..0x05})
    ///   - short buffer (insufficient bytes for the sub-kind)
    pub fn decode(data: &[u8]) -> Option<(Self, usize)> {
        if data.len() < 2 || data[0] != INPUT_MSG_TYPE {
            return None;
        }
        match data[1] {
            SUB_POINTER_MOVE => {
                if data.len() < 6 {
                    return None;
                }
                let x = i16::from_be_bytes([data[2], data[3]]);
                let y = i16::from_be_bytes([data[4], data[5]]);
                Some((InputMsg::PointerMove { x, y }, 6))
            }
            SUB_POINTER_BUTTON => {
                if data.len() < 8 {
                    return None;
                }
                let x = i16::from_be_bytes([data[2], data[3]]);
                let y = i16::from_be_bytes([data[4], data[5]]);
                let button = data[6];
                let down = data[7] != 0;
                Some((InputMsg::PointerButton { x, y, button, down }, 8))
            }
            SUB_WHEEL => {
                if data.len() < 6 {
                    return None;
                }
                let dx = i16::from_be_bytes([data[2], data[3]]);
                let dy = i16::from_be_bytes([data[4], data[5]]);
                Some((InputMsg::Wheel { dx, dy }, 6))
            }
            SUB_KEY_DOWN => {
                if data.len() < 6 {
                    return None;
                }
                let keysym = u32::from_be_bytes([data[2], data[3], data[4], data[5]]);
                Some((InputMsg::KeyDown { keysym }, 6))
            }
            SUB_KEY_UP => {
                if data.len() < 6 {
                    return None;
                }
                let keysym = u32::from_be_bytes([data[2], data[3], data[4], data[5]]);
                Some((InputMsg::KeyUp { keysym }, 6))
            }
            _ => None,
        }
    }

    /// Write the message into `out` and return its length (`out[..len]` is
    /// the wire form). No allocation: pointer moves are the hottest message a
    /// client sends.
    pub fn encode_into(&self, out: &mut [u8; INPUT_MAX_SIZE]) -> usize {
        out[0] = INPUT_MSG_TYPE;
        match *self {
            InputMsg::PointerMove { x, y } => {
                out[1] = SUB_POINTER_MOVE;
                out[2..4].copy_from_slice(&x.to_be_bytes());
                out[4..6].copy_from_slice(&y.to_be_bytes());
                6
            }
            InputMsg::PointerButton { x, y, button, down } => {
                out[1] = SUB_POINTER_BUTTON;
                out[2..4].copy_from_slice(&x.to_be_bytes());
                out[4..6].copy_from_slice(&y.to_be_bytes());
                out[6] = button;
                out[7] = u8::from(down);
                8
            }
            InputMsg::Wheel { dx, dy } => {
                out[1] = SUB_WHEEL;
                out[2..4].copy_from_slice(&dx.to_be_bytes());
                out[4..6].copy_from_slice(&dy.to_be_bytes());
                6
            }
            InputMsg::KeyDown { keysym } => {
                out[1] = SUB_KEY_DOWN;
                out[2..6].copy_from_slice(&keysym.to_be_bytes());
                6
            }
            InputMsg::KeyUp { keysym } => {
                out[1] = SUB_KEY_UP;
                out[2..6].copy_from_slice(&keysym.to_be_bytes());
                6
            }
        }
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        let mut out = [0u8; INPUT_MAX_SIZE];
        let n = self.encode_into(&mut out);
        buf.extend_from_slice(&out[..n]);
    }
}

/// Every feedback-stream message type, for exhaustiveness checks.
pub const FEEDBACK_STREAM_MSG_TYPES: [u8; 8] = [
    FEEDBACK_MSG_TYPE,
    HELLO_MSG_TYPE,
    DECODE_ERROR_MSG_TYPE,
    INPUT_MSG_TYPE,
    DISPLAY_INFO_MSG_TYPE,
    DISPLAY_MODE_MSG_TYPE,
    RESET_REQUEST_MSG_TYPE,
    STATS_SUBSCRIBE_MSG_TYPE,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_message_types_are_distinct() {
        let mut seen = std::collections::HashSet::new();
        for t in FEEDBACK_STREAM_MSG_TYPES {
            assert!(
                seen.insert(t),
                "feedback-stream type {t:#04x} defined twice"
            );
        }
        assert_eq!(seen.len(), FEEDBACK_STREAM_MSG_TYPES.len());
    }

    #[test]
    fn hello_cap_bits_are_disjoint_single_bits() {
        let all = [
            HELLO_CAP_INDICES_RAW,
            HELLO_CAP_SUPPORTS_H264,
            HELLO_CAP_H264_ACKED_REF,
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

    #[test]
    fn reset_request_roundtrip_and_layout() {
        for reason in [
            ResetReason::DecoderFailure,
            ResetReason::Resolution,
            ResetReason::NoDecoder,
            ResetReason::GateReset,
        ] {
            let r = ResetRequest {
                reason,
                frame_seq: 0x0102_0304,
            };
            let mut buf = Vec::new();
            r.encode(&mut buf);
            assert_eq!(buf.len(), RESET_REQUEST_SIZE);
            assert_eq!(buf[0], 0x09);
            assert_eq!(&buf[2..], &[4, 3, 2, 1], "little-endian");
            assert_eq!(ResetRequest::decode(&buf), Some(r));
        }
    }

    #[test]
    fn reset_request_hostile_input() {
        let mut good = Vec::new();
        ResetRequest {
            reason: ResetReason::DecoderFailure,
            frame_seq: u32::MAX,
        }
        .encode(&mut good);
        for len in 0..RESET_REQUEST_SIZE {
            assert_eq!(ResetRequest::decode(&good[..len]), None, "len {len}");
        }
        // Reason 0 and every undefined reason are refused.
        for reason in [0u8, 5, 0x7F, 0xFF] {
            let mut bad = good.clone();
            bad[1] = reason;
            assert_eq!(ResetRequest::decode(&bad), None, "reason {reason}");
        }
        let mut wrong = good.clone();
        wrong[0] = DISPLAY_MODE_MSG_TYPE;
        assert_eq!(ResetRequest::decode(&wrong), None);
        // Bytes after the message are the next message's, not an error.
        let mut longer = good.clone();
        longer.extend_from_slice(&[0xAA; 32]);
        assert!(ResetRequest::decode(&longer).is_some());
    }

    #[test]
    fn stats_subscribe_is_registered_and_clear_of_the_ack_envelope() {
        assert_eq!(STATS_SUBSCRIBE_MSG_TYPE, 0x0B);
        assert_eq!(STATS_SUBSCRIBE_SIZE, 2);
        assert!(
            FEEDBACK_STREAM_MSG_TYPES.contains(&STATS_SUBSCRIBE_MSG_TYPE),
            "a type missing from the table escapes the collision test"
        );
        // 0x0A is the frame-ack datagram envelope; keep it off the stream
        // namespace so a dump of either channel stays unambiguous.
        assert_ne!(STATS_SUBSCRIBE_MSG_TYPE, 0x0A);
    }

    // --- WP-6: the moved codecs ------------------------------------------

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

    #[test]
    fn size_constants_equal_the_encoded_length() {
        let mut b = Vec::new();
        HelloMsg {
            caps: ClientCapabilities::default(),
        }
        .encode(&mut b);
        assert_eq!(b.len(), HELLO_SIZE);
        b.clear();
        DecodeErrorMsg {
            codec: 0,
            tile_x: 0,
            tile_y: 0,
            error_code: 0,
        }
        .encode(&mut b);
        assert_eq!(b.len(), DECODE_ERROR_SIZE);
        b.clear();
        DisplayInfoMsg {
            max_width: 0,
            max_height: 0,
            scale_milli: 0,
            mm_width: 0,
            mm_height: 0,
        }
        .encode(&mut b);
        assert_eq!(b.len(), DISPLAY_INFO_SIZE);
        b.clear();
        DisplayModeMsg {
            width: 0,
            height: 0,
        }
        .encode(&mut b);
        assert_eq!(b.len(), DISPLAY_MODE_SIZE);
        let mut max = 0;
        for sub in 0..=u8::MAX {
            if let Some(n) = InputMsg::required_len(sub) {
                max = max.max(n);
            }
        }
        assert_eq!(max, INPUT_MAX_SIZE);
    }

    // Wire pins: one literal-bytes test per message, so a field swap that
    // both sides of a round trip share still fails (the round trip alone
    // cannot see it).

    #[test]
    fn decode_error_wire_pin() {
        let m = DecodeErrorMsg {
            codec: 2,
            tile_x: 30,
            tile_y: 60,
            error_code: DecodeErrorCode::IndexOob as u8,
        };
        let mut buf = Vec::new();
        m.encode(&mut buf);
        assert_eq!(buf, [0x04, 2, 30, 60, 5]);
        assert_eq!(DecodeErrorMsg::decode(&buf), Some(m));
        assert_eq!(m.code(), Some(DecodeErrorCode::IndexOob));
        assert_eq!(DecodeErrorMsg::decode(&buf[..4]), None);
        assert_eq!(DecodeErrorMsg::decode(&[0x05, 2, 7, 13, 3]), None);
        let odd = DecodeErrorMsg {
            error_code: 200,
            ..m
        };
        assert_eq!(odd.code(), None, "an undefined code is carried, not lost");
    }

    #[test]
    fn hello_wire_pin() {
        for (caps, byte) in [
            (
                ClientCapabilities {
                    indices_raw_enabled: true,
                    supports_h264: false,
                    h264_acked_ref: false,
                },
                0x01u8,
            ),
            (
                ClientCapabilities {
                    indices_raw_enabled: false,
                    supports_h264: true,
                    h264_acked_ref: false,
                },
                0x02,
            ),
            (
                ClientCapabilities {
                    indices_raw_enabled: true,
                    supports_h264: true,
                    h264_acked_ref: true,
                },
                0x07,
            ),
        ] {
            let msg = HelloMsg { caps };
            let mut buf = Vec::new();
            msg.encode(&mut buf);
            assert_eq!(buf, [0x03, byte]);
            assert_eq!(HelloMsg::decode(&buf), Some(msg));
        }
        // Reserved bits are ignored; a short or mistyped message is refused.
        let m = HelloMsg::decode(&[HELLO_MSG_TYPE, HELLO_CAPS_RESERVED_MASK]).unwrap();
        assert_eq!(m.caps, ClientCapabilities::default());
        assert_eq!(HelloMsg::decode(&[HELLO_MSG_TYPE]), None);
        assert_eq!(HelloMsg::decode(&[0x01, 0x01]), None);
    }

    #[test]
    fn hello_h264_is_gated_by_bit_1_alone() {
        for (byte, expect_h264, expect_feedback) in [
            (0x00u8, false, false),
            (0x01, false, false),
            (0x02, true, false), // a decoder is all it takes
            (0x04, false, true), // feedback without a decoder: no H.264
            (0x06, true, true),
            (0x07, true, true),
        ] {
            let msg = HelloMsg::decode(&[HELLO_MSG_TYPE, byte]).unwrap();
            assert_eq!(msg.caps.supports_h264, expect_h264, "caps byte {byte:#04x}");
            assert_eq!(
                msg.caps.h264_acked_ref, expect_feedback,
                "caps byte {byte:#04x}"
            );
        }
    }

    #[test]
    fn display_wire_pin() {
        let info = DisplayInfoMsg {
            max_width: 0x0A00,
            max_height: 0x05A0,
            scale_milli: 1500,
            mm_width: 597,
            mm_height: 336,
        };
        let mut buf = Vec::new();
        info.encode(&mut buf);
        assert_eq!(
            buf,
            [0x07, 0x0A, 0x00, 0x05, 0xA0, 0x05, 0xDC, 0x02, 0x55, 0x01, 0x50]
        );
        assert_eq!(DisplayInfoMsg::decode(&buf), Some(info));
        for n in 0..buf.len() {
            assert_eq!(DisplayInfoMsg::decode(&buf[..n]), None, "prefix {n}");
        }
        let mode = DisplayModeMsg {
            width: 1280,
            height: 800,
        };
        buf.clear();
        mode.encode(&mut buf);
        assert_eq!(buf, [0x08, 0x05, 0x00, 0x03, 0x20]);
        assert_eq!(DisplayModeMsg::decode(&buf), Some(mode));
        for n in 0..buf.len() {
            assert_eq!(DisplayModeMsg::decode(&buf[..n]), None, "prefix {n}");
        }
        assert_eq!(DisplayModeMsg::decode(&[0x07, 0, 0, 0, 0]), None);
    }

    #[test]
    fn input_wire_pin() {
        for (msg, bytes) in [
            (
                InputMsg::PointerMove { x: 400, y: -2 },
                &[0x05u8, 0x01, 0x01, 0x90, 0xff, 0xfe][..],
            ),
            (
                InputMsg::PointerButton {
                    x: 5,
                    y: 10,
                    button: 3,
                    down: true,
                },
                &[0x05, 0x02, 0x00, 0x05, 0x00, 0x0a, 0x03, 0x01],
            ),
            (
                InputMsg::PointerButton {
                    x: 5,
                    y: 10,
                    button: 3,
                    down: false,
                },
                &[0x05, 0x02, 0x00, 0x05, 0x00, 0x0a, 0x03, 0x00],
            ),
            (
                InputMsg::Wheel { dx: 0, dy: 1 },
                &[0x05, 0x03, 0x00, 0x00, 0x00, 0x01],
            ),
            (
                InputMsg::KeyDown { keysym: 0x61 },
                &[0x05, 0x04, 0x00, 0x00, 0x00, 0x61],
            ),
            (
                InputMsg::KeyUp { keysym: 0xff0d },
                &[0x05, 0x05, 0x00, 0x00, 0xff, 0x0d],
            ),
        ] {
            let mut buf = Vec::new();
            msg.encode(&mut buf);
            assert_eq!(buf, bytes, "{msg:?}");
            assert_eq!(InputMsg::decode(bytes), Some((msg, bytes.len())));
            assert!(InputMsg::decode(&bytes[..bytes.len() - 1]).is_none());
        }
        assert_eq!(InputMsg::decode(&[0x04, 0x01, 0, 0, 0, 0]), None);
        assert_eq!(InputMsg::decode(&[0x05, 0xfe, 0, 0, 0, 0]), None);
        assert_eq!(InputMsg::decode(&[]), None);
        assert_eq!(InputMsg::decode(&[0x05]), None);
    }

    /// For every sub-kind the dispatcher pre-sizes with `required_len`, a
    /// buffer of exactly that length must decode and consume exactly that
    /// many bytes; one byte fewer must not decode. An unknown sub-kind has no
    /// length and does not decode.
    #[test]
    fn required_len_matches_decoder_consumed_length() {
        let mut known = 0;
        for sub_kind in 0u8..=255 {
            match InputMsg::required_len(sub_kind) {
                Some(n) => {
                    known += 1;
                    let mut buf = vec![0u8; n];
                    buf[0] = INPUT_MSG_TYPE;
                    buf[1] = sub_kind;
                    let (_, consumed) = InputMsg::decode(&buf)
                        .unwrap_or_else(|| panic!("sub-kind {sub_kind:#04x} must decode"));
                    assert_eq!(consumed, n, "sub-kind {sub_kind:#04x}");
                    assert!(
                        InputMsg::decode(&buf[..n - 1]).is_none(),
                        "sub-kind {sub_kind:#04x}: one byte short must not decode"
                    );
                }
                None => {
                    let buf = [INPUT_MSG_TYPE, sub_kind, 0, 0, 0, 0, 0, 0, 0, 0];
                    assert!(
                        InputMsg::decode(&buf).is_none(),
                        "sub-kind {sub_kind:#04x} has no length so must not decode"
                    );
                }
            }
        }
        assert_eq!(known, 5, "the five INPUT sub-kinds");
    }

    #[test]
    fn display_types_do_not_collide_with_existing_messages() {
        for taken in [0x01u8, 0x03, 0x04, 0x05, 0x06] {
            assert_ne!(DISPLAY_INFO_MSG_TYPE, taken);
            assert_ne!(DISPLAY_MODE_MSG_TYPE, taken);
        }
        assert_ne!(DISPLAY_INFO_MSG_TYPE, DISPLAY_MODE_MSG_TYPE);
    }

    mod prop {
        use super::*;
        use proptest::prelude::*;

        fn input_msg() -> impl Strategy<Value = InputMsg> {
            prop_oneof![
                (any::<i16>(), any::<i16>()).prop_map(|(x, y)| InputMsg::PointerMove { x, y }),
                (any::<i16>(), any::<i16>(), any::<u8>(), any::<bool>()).prop_map(
                    |(x, y, button, down)| InputMsg::PointerButton { x, y, button, down }
                ),
                (any::<i16>(), any::<i16>()).prop_map(|(dx, dy)| InputMsg::Wheel { dx, dy }),
                any::<u32>().prop_map(|keysym| InputMsg::KeyDown { keysym }),
                any::<u32>().prop_map(|keysym| InputMsg::KeyUp { keysym }),
            ]
        }

        proptest! {
            #[test]
            fn input_roundtrip(m in input_msg(), tail in proptest::collection::vec(any::<u8>(), 0..16)) {
                let mut buf = Vec::new();
                m.encode(&mut buf);
                prop_assert_eq!(buf.len(), InputMsg::required_len(buf[1]).unwrap());
                let len = buf.len();
                // Bytes after the message are the next message's.
                buf.extend_from_slice(&tail);
                prop_assert_eq!(InputMsg::decode(&buf), Some((m, len)));
            }

            #[test]
            fn decode_error_roundtrip(codec: u8, tile_x: u8, tile_y: u8, error_code: u8) {
                let m = DecodeErrorMsg { codec, tile_x, tile_y, error_code };
                let mut buf = Vec::new();
                m.encode(&mut buf);
                prop_assert_eq!(buf.len(), DECODE_ERROR_SIZE);
                prop_assert_eq!(DecodeErrorMsg::decode(&buf), Some(m));
            }

            #[test]
            fn hello_roundtrip(a: bool, b: bool, c: bool) {
                let m = HelloMsg { caps: ClientCapabilities {
                    indices_raw_enabled: a, supports_h264: b, h264_acked_ref: c } };
                let mut buf = Vec::new();
                m.encode(&mut buf);
                prop_assert_eq!(HelloMsg::decode(&buf), Some(m));
            }

            #[test]
            fn display_roundtrip(a: u16, b: u16, c: u16, d: u16, e: u16) {
                let i = DisplayInfoMsg { max_width: a, max_height: b, scale_milli: c, mm_width: d, mm_height: e };
                let mut buf = Vec::new();
                i.encode(&mut buf);
                prop_assert_eq!(DisplayInfoMsg::decode(&buf), Some(i));
                let m = DisplayModeMsg { width: a, height: b };
                buf.clear();
                m.encode(&mut buf);
                prop_assert_eq!(DisplayModeMsg::decode(&buf), Some(m));
            }

            /// No byte string panics any decoder.
            #[test]
            fn decoders_never_panic(data in proptest::collection::vec(any::<u8>(), 0..32)) {
                let _ = HelloMsg::decode(&data);
                let _ = DecodeErrorMsg::decode(&data);
                let _ = DisplayInfoMsg::decode(&data);
                let _ = DisplayModeMsg::decode(&data);
                let _ = InputMsg::decode(&data);
            }
        }
    }
}
