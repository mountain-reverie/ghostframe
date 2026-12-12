// SPDX-License-Identifier: MIT OR Apache-2.0
//! Wire vocabulary shared by the record layouts ([`crate::record`]) and the
//! client-to-server datagrams: the codec numbers, the H.264 frame flags and
//! fragmenting, TILE_NACK, FRAME_ACK and the routing of inbound datagrams.
//!
//! The TILE, H264_FRAGMENT, FRAME_DIMENSIONS and EVICTION layouts are records
//! of their own, in `record.rs`.

use thiserror::Error;

use crate::record::{H264_FRAGMENT_HEADER_LEN, H264Fragment, TILE_RECORD_HEADER_LEN};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Error, PartialEq)]
pub enum ProtocolError {
    #[error("input too short: expected {expected} bytes, got {got}")]
    TooShort { expected: usize, got: usize },

    #[error("unknown codec byte: {0}")]
    UnknownCodec(u8),

    #[error("unknown envelope discriminator byte: {0:#04x}")]
    UnknownEnvelope(u8),

    #[error("invalid length field: count would exceed the protocol maximum")]
    InvalidLength,

    /// A list message (an exact-length datagram) with bytes after its last entry.
    #[error("{0} trailing bytes")]
    TrailingBytes(usize),

    /// A byte that names an enum value this build does not define
    /// (`field` says which enum).
    #[error("undefined value {value} for {field}")]
    UndefinedValue { field: &'static str, value: u8 },

    /// The first byte of a message is another message's type.
    #[error("wrong message type: expected {expected:#04x}, got {got:#04x}")]
    WrongType { expected: u8, got: u8 },

    /// An INPUT message with a sub-kind byte this build does not know, so its
    /// length is unknown too.
    #[error("unknown input sub-kind {0:#04x}")]
    UnknownSubKind(u8),

    /// A payload that would need more fragments than the protocol allows
    /// ([`MAX_FRAME_FRAGMENTS`]); the fragment count is a u16 on the wire.
    #[error("payload needs {needed} fragments, more than the {max} the protocol allows")]
    TooManyFragments { needed: usize, max: u16 },

    /// An H.264 access unit over [`MAX_H264_ACCESS_UNIT_BYTES`]: the client
    /// abandons one that large, so sending it is wasted bandwidth.
    #[error("access unit of {len} bytes exceeds the {max}-byte limit")]
    AccessUnitTooLarge { len: usize, max: usize },

    /// A tile payload longer than [`MAX_TILE_PAYLOAD`]: a tile is one datagram.
    #[error("tile payload of {len} bytes exceeds the {max}-byte limit of one datagram")]
    TilePayloadTooLong { len: usize, max: usize },
}

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

/// A tile payload's codec. 0 is not a codec: an all-zero buffer is never a
/// tile, and 0 decodes as `UnknownCodec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    H264 = 1,
    PalRle = 2,
    Solid = 3,
    // 4 was Raw, removed: nothing was deployed, so there is no compatibility
    // to keep. The value stays unassigned and decodes as `UnknownCodec`.
    Cdf53 = 5,
}

impl Codec {
    pub fn from_u8(v: u8) -> Result<Self, ProtocolError> {
        match v {
            1 => Ok(Codec::H264),
            2 => Ok(Codec::PalRle),
            3 => Ok(Codec::Solid),
            5 => Ok(Codec::Cdf53),
            other => Err(ProtocolError::UnknownCodec(other)),
        }
    }
}

// ---------------------------------------------------------------------------
// Fragmenting an H.264 access unit
// ---------------------------------------------------------------------------

/// Most source fragments one H.264 access unit may claim.
///
/// [`MAX_H264_ACCESS_UNIT_BYTES`] at the smallest fragment worth sending
/// (~1 KiB) is 16384; the largest legitimate access unit (an 8K keyframe at
/// ~1.18 KiB per fragment) needs ~14k. The server refuses to send a frame that
/// needs more ([`fragment_frame_ref`]) and the client refuses to assemble one.
pub const MAX_FRAME_FRAGMENTS: u16 = 16_384;

/// Most payload bytes one H.264 access unit may buffer before it is dropped.
pub const MAX_H264_ACCESS_UNIT_BYTES: usize = 16 * 1024 * 1024;
// ---------------------------------------------------------------------------
// One record per tile pass
// ---------------------------------------------------------------------------

/// The most payload bytes any tile record carries: the larger of a CDF 5/3
/// pass and a bundled PalRle tile at its worst (Solid is 4). A tile pass is
/// always one record; a larger payload is refused.
pub const MAX_TILE_PAYLOAD: usize = {
    let a = crate::codec::cdf53::MAX_PASS_PAYLOAD;
    let b = crate::codec::pal_rle::MAX_PAL_RLE_PAYLOAD;
    if a > b { a } else { b }
};

/// The most tile payload bytes that fit in a record of `max_record_len` bytes
/// (the packer's record limit): the limit less the 14-byte TILE header.
pub fn tile_payload_room(max_record_len: usize) -> usize {
    max_record_len.saturating_sub(TILE_RECORD_HEADER_LEN)
}

/// The most H.264 payload bytes that fit in a record of `max_record_len`
/// bytes: the limit less the 16-byte H264_FRAGMENT header.
pub fn h264_payload_room(max_record_len: usize) -> usize {
    max_record_len.saturating_sub(H264_FRAGMENT_HEADER_LEN)
}

// ---------------------------------------------------------------------------
// H.264 frame flags and reference description
// ---------------------------------------------------------------------------

/// Frame flag bit 0: the frame is an IDR (self-contained).
pub const FRAME_FLAG_IDR: u8 = 0x01;
/// Frame flag bit 1: nothing may reference this frame.
pub const FRAME_FLAG_NON_REF: u8 = 0x02;
/// Frame flag bit 2: this frame is marked as a long-term reference.
pub const FRAME_FLAG_MARK_LT: u8 = 0x04;
/// Frame flag bit 3: this frame predicts from a long-term reference.
pub const FRAME_FLAG_TARGET_IS_LT: u8 = 0x08;
/// Frame flag bit 4: this datagram is probe padding, a copy of a fragment the
/// receiver already acknowledged, sent to fill a bandwidth-probe cluster. The
/// receiver acknowledges it (that is the measurement) and discards it without
/// touching any frame assembly.
pub const FRAME_FLAG_PAD: u8 = 0x10;
/// Frame flag bit 5: the long-term mark in `slots` bits 0-1 applies to the
/// short-term picture this frame predicts from (`ref_frame_seq`), not to this
/// frame. An encoder that marks with MMCO 3 (openh264) makes the carrier's
/// predecessor the long-term picture, where MMCO 6 (`FRAME_FLAG_MARK_LT`)
/// marks the carrier. Set instead of `FRAME_FLAG_MARK_LT`, never with it (a
/// receiver refuses the frame). A receiver ignores it on a frame that is
/// non-reference or predicts from a long-term picture: neither can carry such
/// a marking.
pub const FRAME_FLAG_MARK_TARGET: u8 = 0x20;
/// Frame flag bit 7: the frame names no reference, or the sender does not know
/// it (an IDR, or a P frame whose reference is unknown). `ref_frame_seq` is
/// written 0 and ignored. Every `u32` is a valid frame number, so no value of
/// `ref_frame_seq` can mean "none".
pub const FRAME_FLAG_NO_REF: u8 = 0x80;

/// The per-frame reference description carried by every fragment of a frame.
///
/// `flags` holds the `FRAME_FLAG_*` bits. A long-term mark is either
/// `FRAME_FLAG_MARK_LT` (this frame becomes the picture in slot
/// `slots & 3`) or `FRAME_FLAG_MARK_TARGET` (the picture this frame predicts
/// from, `ref_frame_seq`, becomes it); the slot index is in `slots` bits 0-1
/// either way.
///
/// cbindgen:ignore
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRefInfo {
    pub flags: u8,
    pub slots: u8,
    pub ref_frame_seq: u32,
}

impl FrameRefInfo {
    /// An IDR: no reference (`FRAME_FLAG_NO_REF`, `ref_frame_seq` 0).
    pub const IDR: FrameRefInfo = FrameRefInfo {
        flags: FRAME_FLAG_IDR | FRAME_FLAG_NO_REF,
        slots: 0,
        ref_frame_seq: 0,
    };

    /// A P frame whose reference the sender does not know
    /// (`FRAME_FLAG_NO_REF`, `ref_frame_seq` 0).
    pub const UNKNOWN: FrameRefInfo = FrameRefInfo {
        flags: FRAME_FLAG_NO_REF,
        slots: 0,
        ref_frame_seq: 0,
    };

    /// A P frame predicting from frame `ref_frame_seq`, any `u32`.
    pub fn predicted(ref_frame_seq: u32) -> Self {
        FrameRefInfo {
            flags: 0,
            slots: 0,
            ref_frame_seq,
        }
    }
}

// ---------------------------------------------------------------------------
// fragment_frame
// ---------------------------------------------------------------------------

/// Fragments a full-frame H.264 payload into H264_FRAGMENT records.
///
/// A keyframe is described as an IDR; a delta frame as a P frame with an
/// unknown reference. Use [`fragment_frame_ref`] to state the reference.
/// `max_fragment_payload` is the payload bytes per record (the record is
/// 16 bytes longer). Empty payload -> a single record with no payload bytes.
/// Errors as [`fragment_frame_ref`] does.
pub fn fragment_frame(
    frame_seq: u32,
    is_keyframe: bool,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let info = if is_keyframe {
        FrameRefInfo::IDR
    } else {
        FrameRefInfo::UNKNOWN
    };
    fragment_frame_ref(frame_seq, info, payload, max_fragment_payload)
}

/// As [`fragment_frame`], with the frame's reference description given.
///
/// `frame_seq` is a full `u32` ([`crate::seq`]).
///
/// # Errors
/// [`ProtocolError::TooManyFragments`] when the payload needs more than
/// [`MAX_FRAME_FRAGMENTS`] fragments: the client refuses such a frame, and the
/// count is a u16 on the wire, so past 65 535 it would wrap.
/// [`ProtocolError::AccessUnitTooLarge`] over [`MAX_H264_ACCESS_UNIT_BYTES`],
/// which the client abandons.
pub fn fragment_frame_ref(
    frame_seq: u32,
    info: FrameRefInfo,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    assert!(
        max_fragment_payload > 0,
        "max_fragment_payload must be > 0; got 0 (datagram size too small to fit headers)"
    );

    // Checked before anything is built: an oversize frame allocates nothing.
    if payload.len() > MAX_H264_ACCESS_UNIT_BYTES {
        return Err(ProtocolError::AccessUnitTooLarge {
            len: payload.len(),
            max: MAX_H264_ACCESS_UNIT_BYTES,
        });
    }
    let needed = payload.len().div_ceil(max_fragment_payload).max(1);
    let frag_total = match u16::try_from(needed) {
        Ok(n) if n <= MAX_FRAME_FRAGMENTS => n,
        Ok(_) | Err(_) => {
            return Err(ProtocolError::TooManyFragments {
                needed,
                max: MAX_FRAME_FRAGMENTS,
            });
        }
    };
    let chunks: Vec<&[u8]> = if payload.is_empty() {
        vec![&[]]
    } else {
        payload.chunks(max_fragment_payload).collect()
    };

    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            H264Fragment {
                flags: info.flags,
                slots: info.slots,
                frame_seq,
                // idx < frag_total, which fits a u16.
                frag_idx: idx as u16,
                frag_total,
                ref_frame_seq: info.ref_frame_seq,
                payload: chunk,
            }
            .encode()
        })
        .collect())
}

// ---------------------------------------------------------------------------
// TILE_NACK (0x04, client -> server datagram)
//
// Wire format:
//   [0]       type:  u8  (= TILE_NACK_ENVELOPE = 0x04)
//   [1]       count: u8  (number of entries, <= TILE_NACK_MAX_ENTRIES)
//   [2..]     count x entry, each 9 bytes:
//             [0..4] frame_seq u32 | [4..6] tile_x u16 | [6..8] tile_y u16 |
//             [8] pass
//   Little-endian. The datagram is exactly 2 + 9 * count bytes.
//
// A tile pass is exactly one datagram, so an entry names a pass and there is
// no fragment to select. (H.264 frames still fragment, but they are never
// NACKed: they travel under their own frame header and recover through FEC.)
// ---------------------------------------------------------------------------

/// Envelope discriminator byte for the per-pass NACK datagram
/// (client → server).
pub const TILE_NACK_ENVELOPE: u8 = 0x04;

/// Size on the wire of a single NACK entry.
pub const TILE_NACK_ENTRY_SIZE: usize = 9;

/// Maximum number of NACK entries per datagram. Mirrors the ACK envelope's
/// cap so a NackBatcher can use the same chunking pattern.
pub const TILE_NACK_MAX_ENTRIES: usize = 64;

/// One missing tile pass reported by the client.
///
/// Integers are little-endian on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileNackEntry {
    pub frame_seq: u32,
    pub tile_x: u16,
    pub tile_y: u16,
    pub pass_idx: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileNackEnvelope {
    pub entries: Vec<TileNackEntry>,
}

impl TileNackEnvelope {
    /// Encode all entries (panics in debug if `entries.len() > 64`; use
    /// `encode_clamped` when the source list may be longer).
    pub fn encode(&self, buf: &mut Vec<u8>) {
        debug_assert!(self.entries.len() <= TILE_NACK_MAX_ENTRIES);
        Self::write(buf, &self.entries);
    }

    /// Encode at most `TILE_NACK_MAX_ENTRIES` entries; returns the number
    /// actually written.
    pub fn encode_clamped(&self, buf: &mut Vec<u8>) -> usize {
        let n = self.entries.len().min(TILE_NACK_MAX_ENTRIES);
        Self::write(buf, &self.entries[..n]);
        n
    }

    fn write(buf: &mut Vec<u8>, entries: &[TileNackEntry]) {
        buf.push(TILE_NACK_ENVELOPE);
        buf.push(entries.len() as u8);
        for e in entries {
            buf.extend_from_slice(&e.frame_seq.to_le_bytes());
            buf.extend_from_slice(&e.tile_x.to_le_bytes());
            buf.extend_from_slice(&e.tile_y.to_le_bytes());
            buf.push(e.pass_idx);
        }
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < 2 {
            return Err(ProtocolError::TooShort {
                expected: 2,
                got: data.len(),
            });
        }
        if data[0] != TILE_NACK_ENVELOPE {
            return Err(ProtocolError::UnknownEnvelope(data[0]));
        }
        let count = data[1] as usize;
        if count > TILE_NACK_MAX_ENTRIES {
            return Err(ProtocolError::InvalidLength);
        }
        let expected = 2 + count * TILE_NACK_ENTRY_SIZE;
        if data.len() < expected {
            return Err(ProtocolError::TooShort {
                expected,
                got: data.len(),
            });
        }
        if data.len() > expected {
            return Err(ProtocolError::TrailingBytes(data.len() - expected));
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = 2 + i * TILE_NACK_ENTRY_SIZE;
            entries.push(TileNackEntry {
                frame_seq: u32::from_le_bytes(data[off..off + 4].try_into().unwrap()),
                tile_x: u16::from_le_bytes([data[off + 4], data[off + 5]]),
                tile_y: u16::from_le_bytes([data[off + 6], data[off + 7]]),
                pass_idx: data[off + 8],
            });
        }
        Ok(Self { entries })
    }
}

// ---------------------------------------------------------------------------
// FRAME_ACK (0x05, client -> server datagram)
//   [0]      type:           u8  (= FRAME_ACK_ENVELOPE = 0x05)
//   [1..5]   newest_seq:     u32 LE  newest *handled* frame (decoded or refused)
//   [5..13]  decoded_mask:   u64 LE  bit i = frame `newest_seq - i` was decoded
//   [13..21] refused_mask:   u64 LE  bit i = frame `newest_seq - i` was refused
// Little-endian by design (H.264 rework section 6.2). Cumulative: each ack
// restates the last 64 frames, so a lost ack costs nothing.
// ---------------------------------------------------------------------------

/// Datagram discriminator of the H.264 frame acknowledgement.
pub const FRAME_ACK_ENVELOPE: u8 = 0x05;

/// Encoded length of a [`FrameAck`].
pub const FRAME_ACK_SIZE: usize = 1 + 4 + 8 + 8;

/// Cumulative acknowledgement of H.264 frames, 64 frames wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameAck {
    pub newest_seq: u32,
    pub decoded_mask: u64,
    pub refused_mask: u64,
}

impl FrameAck {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(FRAME_ACK_ENVELOPE);
        buf.extend_from_slice(&self.newest_seq.to_le_bytes());
        buf.extend_from_slice(&self.decoded_mask.to_le_bytes());
        buf.extend_from_slice(&self.refused_mask.to_le_bytes());
    }

    /// Decodes one ack. The layout is fixed, so a later build may append
    /// fields: bytes after the known 21 are ignored.
    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < FRAME_ACK_SIZE {
            return Err(ProtocolError::TooShort {
                expected: FRAME_ACK_SIZE,
                got: data.len(),
            });
        }
        if data[0] != FRAME_ACK_ENVELOPE {
            return Err(ProtocolError::UnknownEnvelope(data[0]));
        }
        Ok(FrameAck {
            newest_seq: u32::from_le_bytes(data[1..5].try_into().unwrap()),
            decoded_mask: u64::from_le_bytes(data[5..13].try_into().unwrap()),
            refused_mask: u64::from_le_bytes(data[13..21].try_into().unwrap()),
        })
    }

    /// Whether frame `seq` is inside the window and marked decoded.
    pub fn is_decoded(&self, seq: u32) -> bool {
        self.bit(self.decoded_mask, seq)
    }

    /// Whether frame `seq` is inside the window and marked refused.
    pub fn is_refused(&self, seq: u32) -> bool {
        self.bit(self.refused_mask, seq)
    }

    fn bit(&self, mask: u64, seq: u32) -> bool {
        // Serial order, as frame_seq is everywhere else.
        let back = crate::seq::forward(self.newest_seq, seq);
        back < 64 && (mask >> back) & 1 == 1
    }
}

// ---------------------------------------------------------------------------
// Inbound classification
// ---------------------------------------------------------------------------

/// The client -> server datagram namespace: the one registry. Values are dense
/// from 0x01; 0x00 is invalid. A new type is added here and to
/// [`classify_inbound`]; two tests fail if a type is routed without being
/// registered, or two share a value.
pub const INBOUND_DATAGRAM_TYPES: &[(u8, &str)] = &[
    (crate::fec::feedback::FEC_ACK_MSG_TYPE, "ACK"),
    (
        crate::fec::feedback::FEC_LOSS_REPORT_MSG_TYPE,
        "LOSS_REPORT",
    ),
    (
        crate::fec::feedback::FEC_REPAIR_REQUEST_MSG_TYPE,
        "REPAIR_REQUEST",
    ),
    (TILE_NACK_ENVELOPE, "TILE_NACK"),
    (FRAME_ACK_ENVELOPE, "FRAME_ACK"),
];

/// Where a client -> server datagram goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundKind {
    Empty,
    /// A first byte not in [`INBOUND_DATAGRAM_TYPES`]: counted and dropped.
    Unknown,
    Ack,
    LossReport,
    RepairRequest,
    TileNack,
    FrameAck,
}

/// Routes a client -> server datagram by its first byte.
pub fn classify_inbound(data: &[u8]) -> InboundKind {
    use crate::fec::feedback::{
        FEC_ACK_MSG_TYPE, FEC_LOSS_REPORT_MSG_TYPE, FEC_REPAIR_REQUEST_MSG_TYPE,
    };
    let Some(&first) = data.first() else {
        return InboundKind::Empty;
    };
    match first {
        FEC_ACK_MSG_TYPE => InboundKind::Ack,
        FEC_LOSS_REPORT_MSG_TYPE => InboundKind::LossReport,
        FEC_REPAIR_REQUEST_MSG_TYPE => InboundKind::RepairRequest,
        TILE_NACK_ENVELOPE => InboundKind::TileNack,
        FRAME_ACK_ENVELOPE => InboundKind::FrameAck,
        _ => InboundKind::Unknown,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Record, parse_record};

    fn parse_fragment(rec: &[u8]) -> H264Fragment<'_> {
        match parse_record(rec).unwrap() {
            Record::H264Fragment(f) => f,
            other => panic!("not an H.264 fragment: {other:?}"),
        }
    }

    #[test]
    fn the_removed_raw_codec_value_is_a_decode_error() {
        assert_eq!(Codec::from_u8(4), Err(ProtocolError::UnknownCodec(4)));
    }

    #[test]
    fn codec_zero_is_not_a_codec() {
        assert_eq!(Codec::from_u8(0), Err(ProtocolError::UnknownCodec(0)));
    }

    #[test]
    fn fragment_frame_single() {
        let payload = vec![0xCDu8; 500];
        let records = fragment_frame(10, true, &payload, 1200).unwrap();
        assert_eq!(records.len(), 1);
        let f = parse_fragment(&records[0]);
        assert_eq!(f.frame_seq, 10);
        assert_eq!((f.frag_idx, f.frag_total), (0, 1));
        assert_eq!(f.flags & FRAME_FLAG_IDR, FRAME_FLAG_IDR);
        assert_eq!(f.payload, payload.as_slice());
    }

    #[test]
    fn fragment_frame_multiple() {
        let payload: Vec<u8> = (0u8..=255).cycle().take(5000).collect();
        let records = fragment_frame(99, false, &payload, 1200).unwrap();
        // ceil(5000 / 1200) = 5
        assert_eq!(records.len(), 5);
        let mut reassembled = Vec::new();
        for (i, r) in records.iter().enumerate() {
            let f = parse_fragment(r);
            assert_eq!(f.frame_seq, 99);
            assert_eq!(f.frag_idx, i as u16);
            assert_eq!(f.frag_total, 5);
            assert_eq!(f.flags & FRAME_FLAG_IDR, 0);
            assert_ne!(
                f.flags & FRAME_FLAG_NO_REF,
                0,
                "an unknown reference is a flag"
            );
            assert_eq!((f.ref_frame_seq, f.reference()), (0, None));
            reassembled.extend_from_slice(f.payload);
        }
        assert_eq!(reassembled, payload);
    }

    /// A frame number is a full `u32`: nothing masks it on the way out.
    #[test]
    fn fragment_frame_writes_a_full_width_frame_seq() {
        for seq in [0, 1, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, u32::MAX] {
            let records = fragment_frame_ref(seq, FrameRefInfo::IDR, &[7u8; 50], 20).unwrap();
            assert!(records.len() > 1, "the case must cover every fragment");
            for r in &records {
                assert_eq!(parse_fragment(r).frame_seq, seq);
            }
        }
    }

    /// `NO_REF` is a flag, so 0 and `0xFFFF_FFFF` are references like any
    /// other, and under the flag the field is written 0 whatever it held.
    #[test]
    fn no_ref_is_a_flag_not_a_value() {
        for r in [0, 1, 0x7FFF_FFFF, u32::MAX] {
            let d = fragment_frame_ref(5, FrameRefInfo::predicted(r), &[1], 20).unwrap();
            let f = parse_fragment(&d[0]);
            assert_eq!((f.ref_frame_seq, f.reference()), (r, Some(r)));
        }
        let junk = FrameRefInfo {
            flags: FRAME_FLAG_NO_REF,
            slots: 0,
            ref_frame_seq: 0xDEAD_BEEF,
        };
        let d = fragment_frame_ref(5, junk, &[1], 20).unwrap();
        let f = parse_fragment(&d[0]);
        assert_eq!((f.ref_frame_seq, f.reference()), (0, None));
        assert_eq!(&d[0][12..16], &[0; 4], "written 0");
        // A hostile sender that sets NO_REF over a non-zero field is ignored.
        let mut raw = fragment_frame_ref(5, FrameRefInfo::predicted(9), &[1], 20).unwrap();
        raw[0][1] |= FRAME_FLAG_NO_REF;
        assert_eq!(parse_fragment(&raw[0]).reference(), None);
        assert_eq!(parse_fragment(&raw[0]).ref_frame_seq, 0);
    }

    #[test]
    fn a_record_fits_its_room() {
        let limit = 1181;
        let room = h264_payload_room(limit);
        let records = fragment_frame(1, false, &vec![0u8; room], room).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].len(), limit);
        assert_eq!(tile_payload_room(limit) + TILE_RECORD_HEADER_LEN, limit);
    }

    #[test]
    fn frame_ack_roundtrip_and_layout() {
        let ack = FrameAck {
            newest_seq: 0x0102_0304,
            decoded_mask: 0x1112_1314_1516_1718,
            refused_mask: 0x2122_2324_2526_2728,
        };
        let mut buf = Vec::new();
        ack.encode(&mut buf);
        assert_eq!(buf.len(), FRAME_ACK_SIZE);
        assert_eq!(
            buf,
            vec![
                0x05, // type
                0x04, 0x03, 0x02, 0x01, // newest_seq
                0x18, 0x17, 0x16, 0x15, 0x14, 0x13, 0x12, 0x11, // decoded_mask
                0x28, 0x27, 0x26, 0x25, 0x24, 0x23, 0x22, 0x21, // refused_mask
            ]
        );
        assert_eq!(FrameAck::decode(&buf), Ok(ack));
    }

    #[test]
    fn frame_ack_hostile_input() {
        let mut good = Vec::new();
        FrameAck {
            newest_seq: u32::MAX,
            decoded_mask: u64::MAX,
            refused_mask: u64::MAX,
        }
        .encode(&mut good);
        // Every truncation is rejected, none panics.
        for len in 0..FRAME_ACK_SIZE {
            assert!(FrameAck::decode(&good[..len]).is_err(), "len {len}");
        }
        // Trailing bytes are ignored: a fixed layout grows by appending.
        let mut long = good.clone();
        long.extend_from_slice(&[0xEE; 4]);
        assert_eq!(FrameAck::decode(&long), FrameAck::decode(&good));
        assert!(FrameAck::decode(&long).is_ok());
        // Wrong discriminator.
        let mut wrong = good.clone();
        wrong[0] = TILE_NACK_ENVELOPE;
        assert_eq!(
            FrameAck::decode(&wrong),
            Err(ProtocolError::UnknownEnvelope(TILE_NACK_ENVELOPE))
        );
        // All-ones decodes (no value is invalid) and the window helpers do not
        // overflow at the u32 boundary.
        let ack = FrameAck::decode(&good).unwrap();
        assert!(ack.is_decoded(u32::MAX));
        assert!(ack.is_decoded(u32::MAX - 63));
        assert!(!ack.is_decoded(u32::MAX - 64));
        assert!(!ack.is_refused(0), "outside the window");
        let wrap = FrameAck {
            newest_seq: 3,
            decoded_mask: 1 << 5,
            refused_mask: 0,
        };
        assert!(wrap.is_decoded(3u32.wrapping_sub(5)), "window wraps u32");
        assert!(!wrap.is_decoded(4), "future frames are not decoded");
    }

    #[test]
    fn frame_ack_classifies() {
        assert_eq!(classify_inbound(&[0x05]), InboundKind::FrameAck);
    }

    #[test]
    fn fec_feedback_types_classify() {
        assert_eq!(classify_inbound(&[0x01]), InboundKind::Ack);
        assert_eq!(classify_inbound(&[0x02]), InboundKind::LossReport);
        assert_eq!(classify_inbound(&[0x03]), InboundKind::RepairRequest);
        assert_eq!(classify_inbound(&[0x04]), InboundKind::TileNack);
    }

    #[test]
    fn former_ack_revisions_are_unknown() {
        for b in [0x06u8, 0x08] {
            assert_eq!(classify_inbound(&[b, 1, 0, 0, 0, 0]), InboundKind::Unknown);
        }
    }

    #[test]
    fn inbound_types_are_registered_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        for (v, name) in INBOUND_DATAGRAM_TYPES {
            assert_ne!(*v, 0, "{name}: 0x00 is invalid in every namespace");
            assert!(seen.insert(*v), "{name}: type {v:#04x} defined twice");
            assert_ne!(
                classify_inbound(&[*v]),
                InboundKind::Unknown,
                "{name} ({v:#04x}) is registered but not routed"
            );
        }
        for i in 1..=INBOUND_DATAGRAM_TYPES.len() as u8 {
            assert!(seen.contains(&i), "type {i:#04x} skipped: not dense");
        }
        // The other direction: nothing is routed that is not registered.
        for byte in 0x00u8..=0xFF {
            match classify_inbound(&[byte]) {
                InboundKind::Unknown | InboundKind::Empty => {}
                kind => assert!(
                    seen.contains(&byte),
                    "classify_inbound routes {byte:#04x} to {kind:?}, but it is not in \
                     INBOUND_DATAGRAM_TYPES"
                ),
            }
        }
        assert_eq!(classify_inbound(&[]), InboundKind::Empty);
    }

    #[test]
    fn tile_nack_envelope_roundtrip() {
        let entries = vec![
            TileNackEntry {
                frame_seq: 100,
                tile_x: 5,
                tile_y: 7,
                pass_idx: 3,
            },
            TileNackEntry {
                frame_seq: 100,
                tile_x: 5,
                tile_y: 7,
                pass_idx: 4,
            },
        ];
        let env = TileNackEnvelope {
            entries: entries.clone(),
        };
        let mut buf = Vec::new();
        env.encode(&mut buf);
        assert_eq!(buf[0], TILE_NACK_ENVELOPE);
        assert_eq!(buf[1], 2);
        // Pinned, not derived: the entry is frame_seq(4) + tile_x + tile_y +
        // pass_idx, and a pass is one datagram so there is no fragment byte.
        assert_eq!(TILE_NACK_ENTRY_SIZE, 9);
        assert_eq!(buf.len(), 2 + 2 * 9);
        assert_eq!(&buf[2..11], &[100, 0, 0, 0, 5, 0, 7, 0, 3]);
        // A buffer one byte short of its declared count is refused.
        assert!(TileNackEnvelope::decode(&buf[..buf.len() - 1]).is_err());
        let parsed = TileNackEnvelope::decode(&buf).expect("decode");
        assert_eq!(parsed.entries, entries);
    }

    #[test]
    fn tile_nack_envelope_caps_at_64_entries() {
        let entries: Vec<_> = (0..70)
            .map(|i| TileNackEntry {
                frame_seq: i,
                tile_x: 0,
                tile_y: 0,
                pass_idx: 0,
            })
            .collect();
        let env = TileNackEnvelope { entries };
        let mut buf = Vec::new();
        let written = env.encode_clamped(&mut buf);
        assert_eq!(written, 64, "encode_clamped writes at most 64 entries");
        let parsed = TileNackEnvelope::decode(&buf).unwrap();
        assert_eq!(parsed.entries.len(), 64);
    }

    #[test]
    fn tile_nack_golden_with_wide_coordinates() {
        let env = TileNackEnvelope {
            entries: vec![TileNackEntry {
                frame_seq: 0x0403_0201,
                tile_x: 0x0605,
                tile_y: 0x0807,
                pass_idx: 9,
            }],
        };
        let mut buf = Vec::new();
        env.encode(&mut buf);
        assert_eq!(buf, vec![0x04, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert_eq!(TileNackEnvelope::decode(&buf), Ok(env));
    }

    #[test]
    fn list_datagrams_reject_trailing_bytes() {
        let mut buf = Vec::new();
        TileNackEnvelope {
            entries: vec![TileNackEntry {
                frame_seq: 1,
                tile_x: 2,
                tile_y: 3,
                pass_idx: 4,
            }],
        }
        .encode(&mut buf);
        buf.push(0);
        assert_eq!(
            TileNackEnvelope::decode(&buf),
            Err(ProtocolError::TrailingBytes(1))
        );
    }

    #[test]
    fn classify_routes_by_first_byte() {
        assert_eq!(classify_inbound(&[]), InboundKind::Empty);
        assert_eq!(classify_inbound(&[0x00]), InboundKind::Unknown);
        assert_eq!(classify_inbound(&[0x06]), InboundKind::Unknown);
        // A frame or tile datagram is not a client datagram.
        assert_eq!(classify_inbound(&[0x10]), InboundKind::Unknown);
        assert_eq!(classify_inbound(&[0x80]), InboundKind::Unknown);
    }

    // ── Checked fragment counts ───────────────────────────────────

    fn frame_info() -> FrameRefInfo {
        FrameRefInfo::UNKNOWN
    }

    #[test]
    #[cfg_attr(miri, ignore = "over two minutes under Miri")]
    fn a_frame_of_exactly_the_most_fragments_is_fragmented() {
        const FRAG: usize = 4;
        let payload = vec![0xA5u8; usize::from(MAX_FRAME_FRAGMENTS) * FRAG];
        let dgs = fragment_frame_ref(1, frame_info(), &payload, FRAG).unwrap();
        assert_eq!(dgs.len(), usize::from(MAX_FRAME_FRAGMENTS));
        let f = parse_fragment(dgs.last().unwrap());
        assert_eq!(f.frag_total, MAX_FRAME_FRAGMENTS);
        assert_eq!(f.frag_idx, MAX_FRAME_FRAGMENTS - 1);
    }

    #[test]
    fn a_frame_of_one_fragment_too_many_is_refused() {
        const FRAG: usize = 4;
        let payload = vec![0u8; (usize::from(MAX_FRAME_FRAGMENTS) + 1) * FRAG];
        assert_eq!(
            fragment_frame_ref(1, frame_info(), &payload, FRAG),
            Err(ProtocolError::TooManyFragments {
                needed: usize::from(MAX_FRAME_FRAGMENTS) + 1,
                max: MAX_FRAME_FRAGMENTS
            })
        );
    }

    #[test]
    fn a_frame_past_the_u16_wrap_is_refused_not_wrapped() {
        // 65 537 fragments would have wrapped to a frag_total of 1.
        const FRAG: usize = 1;
        let payload = vec![0u8; usize::from(u16::MAX) + 2];
        assert!(matches!(
            fragment_frame_ref(1, frame_info(), &payload, FRAG),
            Err(ProtocolError::TooManyFragments { needed: 65_537, .. })
        ));
        assert!(matches!(
            fragment_frame(1, true, &payload, FRAG),
            Err(ProtocolError::TooManyFragments { .. })
        ));
    }

    #[test]
    fn an_access_unit_over_the_clients_byte_limit_is_refused() {
        // Few enough fragments (large ones), but more bytes than the client
        // would ever assemble.
        let payload = vec![0u8; MAX_H264_ACCESS_UNIT_BYTES + 1];
        assert_eq!(
            fragment_frame_ref(1, frame_info(), &payload, 1 << 20),
            Err(ProtocolError::AccessUnitTooLarge {
                len: MAX_H264_ACCESS_UNIT_BYTES + 1,
                max: MAX_H264_ACCESS_UNIT_BYTES
            })
        );
        let at_limit = vec![0u8; MAX_H264_ACCESS_UNIT_BYTES];
        assert!(fragment_frame_ref(1, frame_info(), &at_limit, 1 << 20).is_ok());
    }
}
