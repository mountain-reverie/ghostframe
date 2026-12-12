// SPDX-License-Identifier: MIT OR Apache-2.0
//! Wire format for tile datagrams.
//!
//! Each QUIC datagram carries one fragment of one tile:
//! ```text
//! [DatagramHeader: 16 bytes][TileHeader: 8 bytes][payload: variable]
//! ```
//! The receiver reassembles fragments keyed on `(frame_seq, tile_x, tile_y)`.

use thiserror::Error;

// ---------------------------------------------------------------------------
// Header size constants
// ---------------------------------------------------------------------------

pub const DATAGRAM_HEADER_SIZE: usize = 16;
pub const TILE_HEADER_SIZE: usize = 8;

/// Sentinel `wire_seq` value meaning "not yet stamped by the emitter".
/// Used at construction sites (`fragment_tile`)
/// to make the convention named and greppable. The `ReliableTileEmitter`
/// overwrites this with a real per-session monotonic value at submit time.
pub const UNSTAMPED_WIRE_SEQ: u32 = 0;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Codec {
    Skip = 0,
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
            0 => Ok(Codec::Skip),
            1 => Ok(Codec::H264),
            2 => Ok(Codec::PalRle),
            3 => Ok(Codec::Solid),
            5 => Ok(Codec::Cdf53),
            other => Err(ProtocolError::UnknownCodec(other)),
        }
    }
}

// ---------------------------------------------------------------------------
// DatagramHeader (16 bytes)
//   [0..4]   frame_seq:     u32 BE
//   [4..6]   frag_idx:      u16 BE
//   [6..8]   frag_total:    u16 BE
//   [8..12]  wire_seq:      u32 BE
//   [12..16] timestamp_us:  u32 BE
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatagramHeader {
    pub frame_seq: u32,
    pub frag_idx: u16,
    pub frag_total: u16,
    /// Transmission id, used by the client to deduplicate retransmits.
    ///
    /// Scope: per QUIC session lifetime — restarts at 0 (or any value the
    /// emitter chooses to begin with) on every fresh session. Within a
    /// session it is monotonic and identifies a **transmission**: every send
    /// gets its own value, retransmissions included. That is what lets an
    /// acknowledgement say *which send* arrived, which the server's
    /// transmission ledger needs to classify each datagram received or lost
    /// exactly once. The ACK itself (ACK v4, 0x08) names a *bundle*
    /// (`bundle_seq`), not this value; `wire_seq` is the ledger identity of a
    /// tile or H.264 datagram inside it and the sequence number goog_cc sees.
    ///
    /// Retransmissions used to reuse the original value. Duplicate suppression
    /// does not depend on that: tile assembly is idempotent per
    /// `(TileKey, frag_idx)`.
    ///
    /// Convention: `0` means "not yet stamped". All call sites that build
    /// a header before the emitter sees it (`fragment_tile`)
    /// initialize `wire_seq = 0`; the
    /// `ReliableTileEmitter` overwrites the field at submit time before
    /// the datagram hits the wire. A `0` observed on the wire therefore
    /// indicates either a bug in the emitter or a synthetic test datagram.
    ///
    /// Wrap behavior: `u32` wrap is benign because the client dedupe
    /// window is much shorter than 2^32 emissions — by the time
    /// `wire_seq` wraps, the previous occupant of any given value has
    /// long left the in-flight set.
    pub wire_seq: u32,
    /// **For frame (full-image H.264) datagrams:** capture time of the
    /// originating frame in microseconds, propagated from ghostframe-server. Used for
    /// end-to-end latency bench metrics.
    ///
    /// **For tile datagrams (`TILE_DATAGRAM_FLAG` set in `frame_seq`):**
    /// SERVER EMIT TIME in microseconds since the emitter's time base
    /// (`ReliableTileEmitter::time_base`, not the wall clock; u32 wrap window
    /// ≈ 71 min). Stamped at the wire-write site in
    /// `reliable_emitter::ReliableTileEmitter::{submit_one,tick}`. Used by
    /// the client's per-tier latency tracking (`on_datagram_sent_at`). It is
    /// not echoed: ACK v4's `arrival_time_ms_lo16` is the client's own receive
    /// clock, and the server pairs it with its own departure stamps.
    pub timestamp_us: u32,
}

impl DatagramHeader {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.frame_seq.to_be_bytes());
        buf.extend_from_slice(&self.frag_idx.to_be_bytes());
        buf.extend_from_slice(&self.frag_total.to_be_bytes());
        buf.extend_from_slice(&self.wire_seq.to_be_bytes());
        buf.extend_from_slice(&self.timestamp_us.to_be_bytes());
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < DATAGRAM_HEADER_SIZE {
            return Err(ProtocolError::TooShort {
                expected: DATAGRAM_HEADER_SIZE,
                got: data.len(),
            });
        }
        Ok(DatagramHeader {
            frame_seq: u32::from_be_bytes(data[0..4].try_into().unwrap()),
            frag_idx: u16::from_be_bytes(data[4..6].try_into().unwrap()),
            frag_total: u16::from_be_bytes(data[6..8].try_into().unwrap()),
            wire_seq: u32::from_be_bytes(data[8..12].try_into().unwrap()),
            timestamp_us: u32::from_be_bytes(data[12..16].try_into().unwrap()),
        })
    }
}

// ---------------------------------------------------------------------------
// TileHeader (8 bytes)
//   [0]    tile_x
//   [1]    tile_y
//   [2]    repaint << 7 | (codec << 1) | lz4
//   [3]    (generation: u4) << 4 | (pass: u4)
//   [4..8] payload_len: u32 BE
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileHeader {
    pub tile_x: u8,
    pub tile_y: u8,
    pub codec: Codec,
    pub lz4: bool,
    pub generation: u8, // 4 bits effective (0..=15)
    pub pass: u8,       // 4 bits effective (0..=15)
    pub payload_len: u32,
    /// Bit 7 of byte 2: the tile is a repaint of a still screen, sent to
    /// re-deliver content the client already had, not a change of it.
    pub repaint: bool,
}

/// The codec field of a tile header's byte 2, with the repaint bit masked off.
///
/// Every reader of raw header bytes goes through this, so the masking rule
/// lives in one place: byte 2 is `repaint << 7 | codec << 1 | lz4`.
pub fn codec_bits(byte2: u8) -> u8 {
    (byte2 & 0x7F) >> 1
}

impl TileHeader {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.push(self.tile_x);
        buf.push(self.tile_y);
        buf.push(((self.repaint as u8) << 7) | ((self.codec as u8) << 1) | (self.lz4 as u8));
        buf.push(((self.generation & 0x0F) << 4) | (self.pass & 0x0F));
        buf.extend_from_slice(&self.payload_len.to_be_bytes());
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < TILE_HEADER_SIZE {
            return Err(ProtocolError::TooShort {
                expected: TILE_HEADER_SIZE,
                got: data.len(),
            });
        }
        let packed = data[2];
        let repaint = (packed & 0x80) != 0;
        let codec = Codec::from_u8(codec_bits(packed))?;
        let lz4 = (packed & 1) != 0;
        let gen_pass = data[3];
        Ok(TileHeader {
            tile_x: data[0],
            tile_y: data[1],
            codec,
            lz4,
            generation: gen_pass >> 4,
            pass: gen_pass & 0x0F,
            payload_len: u32::from_be_bytes(data[4..8].try_into().unwrap()),
            repaint,
        })
    }
}

// ---------------------------------------------------------------------------
// fragment_tile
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

/// Identifying inputs that get stamped into every fragment of one tile.
///
/// Bundles the per-tile fields that fill in the [`DatagramHeader`] (minus
/// `frag_idx` / `frag_total`, which are computed during fragmentation) and
/// the [`TileHeader`] (minus `payload_len`, also computed).
#[derive(Clone, Copy, Debug)]
pub struct TileFragmentInputs {
    pub frame_seq: u32,
    pub tile_x: u8,
    pub tile_y: u8,
    pub codec: Codec,
    pub generation: u8,
    pub pass: u8,
    pub timestamp_us: u32,
    /// Stamped into every fragment's [`TileHeader::repaint`].
    pub repaint: bool,
}

/// Fragments a tile payload into MTU-sized datagrams.
///
/// Each datagram = [DatagramHeader (16 B)][TileHeader (8 B)]\[payload_fragment\].
/// Empty payload (e.g. Skip codec) → single datagram with no payload bytes.
///
/// # Errors
/// [`ProtocolError::TilePayloadTooLong`] for a payload over [`MAX_TILE_PAYLOAD`]
/// (a tile is one datagram, and the client treats more as hostile), and
/// [`ProtocolError::TooManyFragments`] if the chunk count does not fit the
/// header's u16.
pub fn fragment_tile(
    inputs: &TileFragmentInputs,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    assert!(
        max_fragment_payload > 0,
        "max_fragment_payload must be > 0; got 0 (datagram size too small to fit headers)"
    );
    if payload.len() > MAX_TILE_PAYLOAD {
        return Err(ProtocolError::TilePayloadTooLong {
            len: payload.len(),
            max: MAX_TILE_PAYLOAD,
        });
    }

    // Determine fragments: at least one, even for empty payload.
    let chunks: Vec<&[u8]> = if payload.is_empty() {
        vec![&[]]
    } else {
        payload.chunks(max_fragment_payload).collect()
    };

    let frag_total = u16::try_from(chunks.len()).map_err(|_| ProtocolError::TooManyFragments {
        needed: chunks.len(),
        max: u16::MAX,
    })?;

    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(idx, chunk)| {
            let dh = DatagramHeader {
                frame_seq: inputs.frame_seq,
                // idx < frag_total, which fits a u16.
                frag_idx: idx as u16,
                frag_total,
                // Emitter stamps the real value at submit time.
                wire_seq: UNSTAMPED_WIRE_SEQ,
                timestamp_us: inputs.timestamp_us,
            };
            let th = TileHeader {
                tile_x: inputs.tile_x,
                tile_y: inputs.tile_y,
                codec: inputs.codec,
                lz4: false,
                generation: inputs.generation,
                pass: inputs.pass,
                payload_len: payload.len() as u32,
                repaint: inputs.repaint,
            };
            let mut buf = Vec::with_capacity(DATAGRAM_HEADER_SIZE + TILE_HEADER_SIZE + chunk.len());
            dh.encode(&mut buf);
            th.encode(&mut buf);
            buf.extend_from_slice(chunk);
            buf
        })
        .collect())
}

// ---------------------------------------------------------------------------
// decode_tile_datagram
// ---------------------------------------------------------------------------

/// Decodes a datagram into its DatagramHeader, TileHeader, and payload slice.
pub fn decode_tile_datagram(
    data: &[u8],
) -> Result<(DatagramHeader, TileHeader, &[u8]), ProtocolError> {
    let dh = DatagramHeader::decode(data)?;
    let rest = &data[DATAGRAM_HEADER_SIZE..];
    let th = TileHeader::decode(rest)?;
    let payload = &rest[TILE_HEADER_SIZE..];
    Ok((dh, th, payload))
}

// ---------------------------------------------------------------------------
// One datagram per tile pass
// ---------------------------------------------------------------------------

/// The most payload bytes any tile datagram carries: the larger of a CDF 5/3
/// pass and a bundled PalRle tile at its worst (Solid is 4). With Raw gone no
/// tile payload exceeds this, so a tile is always one datagram and the client
/// treats `frag_total > 1` on a tile as hostile.
pub const MAX_TILE_PAYLOAD: usize = {
    let a = crate::codec::cdf53::MAX_PASS_PAYLOAD;
    let b = crate::codec::pal_rle::MAX_PAL_RLE_PAYLOAD;
    if a > b { a } else { b }
};

/// Encode one tile pass as a single datagram (`frag_idx` 0 of 1). The caller
/// has checked `payload.len() <= max_fragment_payload(path datagram size)`;
/// that a payload fits is the caller's invariant, not split here: it must also
/// be at most [`MAX_TILE_PAYLOAD`], or this panics (`fragment_tile` refuses it).
pub fn encode_tile_datagram(inputs: &TileFragmentInputs, payload: &[u8]) -> Vec<u8> {
    fragment_tile(inputs, payload, payload.len().max(1))
        .expect("the caller checked the payload against MAX_TILE_PAYLOAD")
        .remove(0)
}

// ---------------------------------------------------------------------------
// max_fragment_payload
// ---------------------------------------------------------------------------

/// Returns the maximum tile payload bytes that fit in one datagram of `max_datagram_size`.
pub fn max_fragment_payload(max_datagram_size: usize) -> usize {
    max_datagram_size.saturating_sub(DATAGRAM_HEADER_SIZE + TILE_HEADER_SIZE)
}

// ---------------------------------------------------------------------------
// build_frame_dimensions_datagram
// ---------------------------------------------------------------------------

/// Registry of sentinel tile coordinates allocated for control messages.
/// Tile coords are `u8`; each allocation below is structurally impossible
/// as a real tile at any sensible resolution, so the receiver routes on it
/// without a new datagram type or version negotiation. Allocated so far:
///
/// - `(0xFF, 0xFF)` -- `FRAME_DIMENSIONS_SENTINEL_X`/`_Y`, below.
/// - `(0xFE, 0xFE)` -- `eviction::EVICTION_SENTINEL_X`/`_Y`
///   (`ghostframe-protocol/src/eviction.rs`).
///
/// Each sentinel consumed here is a real cost, not a free bit: it lowers
/// the maximum addressable tile column/row by one. Two allocations put the
/// ceiling at 254 tiles (8128 px at the 32px tile size this protocol uses),
/// down from 255 (8160 px) with one. Both are far beyond any resolution
/// this system targets, but the trade is real, so it is recorded here
/// rather than discovered by a future implementer doing the arithmetic.
///
/// Allocate a fourth control message by extending this list -- or by
/// introducing a `ControlKind` predicate that decodes intent from the
/// sentinel pair instead of adding more magic coordinates, if the list
/// grows past a couple more entries.
///
/// Sentinel tile coordinates marking a control message that carries the
/// current frame dimensions rather than pixel data. Tile coords are `u8`;
/// 0xFF (255) is structurally impossible at any sensible resolution
/// (would imply >8000 px width), so the receiver can route on the sentinel.
pub const FRAME_DIMENSIONS_SENTINEL_X: u8 = 0xFF;
pub const FRAME_DIMENSIONS_SENTINEL_Y: u8 = 0xFF;

/// Build a single frame-dimensions datagram.
///
/// Format: standard tile datagram with `(tile_x, tile_y) = (0xFF, 0xFF)`,
/// `codec = Codec::Skip`, and an 8-byte payload `[width: u32 BE][height: u32 BE]`.
///
/// Always fits in a single datagram (8-byte payload, 32-byte total).
pub fn build_frame_dimensions_datagram(
    frame_seq: u32,
    timestamp_us: u32,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(8);
    payload.extend_from_slice(&width.to_be_bytes());
    payload.extend_from_slice(&height.to_be_bytes());

    let inputs = TileFragmentInputs {
        frame_seq: frame_seq | TILE_DATAGRAM_FLAG,
        tile_x: FRAME_DIMENSIONS_SENTINEL_X,
        tile_y: FRAME_DIMENSIONS_SENTINEL_Y,
        codec: Codec::Skip,
        generation: 0,
        pass: 0,
        timestamp_us,
        repaint: false,
    };
    let datagrams = fragment_tile(&inputs, &payload, /* max_fragment_payload */ 8)
        .expect("an 8-byte payload is within MAX_TILE_PAYLOAD");
    debug_assert_eq!(datagrams.len(), 1, "frame dimensions must fit one datagram");
    datagrams.into_iter().next().unwrap()
}

// ---------------------------------------------------------------------------
// Discriminator: tile vs frame datagrams
// ---------------------------------------------------------------------------

/// Bit 31 of frame_seq distinguishes tile datagrams from frame datagrams.
/// Frame datagrams: bit 31 = 0. Tile datagrams: bit 31 = 1.
pub const TILE_DATAGRAM_FLAG: u32 = 1 << 31;

/// Returns true if the datagram is a tile-level datagram (bit 31 of frame_seq = 1).
pub fn is_tile_datagram(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let first_u32 = u32::from_be_bytes(data[0..4].try_into().unwrap());
    (first_u32 & TILE_DATAGRAM_FLAG) != 0
}

// ---------------------------------------------------------------------------
// FrameHeader v2 (22 bytes)
//   [0..4]   frame_seq:     u32 BE (bit 31 always 0: `seq::FRAME_SEQ_MASK`)
//   [4..6]   frag_idx:      u16 BE
//   [6..8]   frag_total:    u16 BE
//   [8..12]  wire_seq:      u32 BE (`NO_ACK` = not tracked by the ledger)
//   [12..16] timestamp_us:  u32 BE
//   [16]     flags:         u8  (FRAME_FLAG_* bits)
//   [17]     slots:         u8  (bits 0-1 mark_lt_idx, bits 2-3 target_lt_idx)
//   [18..22] ref_frame_seq: u32 BE (`REF_FRAME_NONE` for an IDR / unknown)
// ---------------------------------------------------------------------------

pub const FRAME_HEADER_SIZE: usize = 22;

/// `wire_seq` value of a datagram the ledger does not track: the receiver
/// never acknowledges it and the sender never judges it lost.
pub const NO_ACK: u32 = 0xFFFF_FFFF;

/// `ref_frame_seq` of a frame that references no earlier frame (an IDR), or
/// whose reference the sender does not know.
pub const REF_FRAME_NONE: u32 = 0xFFFF_FFFF;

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
    /// An IDR: no reference.
    pub const IDR: FrameRefInfo = FrameRefInfo {
        flags: FRAME_FLAG_IDR,
        slots: 0,
        ref_frame_seq: REF_FRAME_NONE,
    };

    /// A P frame predicting from `ref_frame_seq` (`REF_FRAME_NONE` if unknown).
    pub fn predicted(ref_frame_seq: u32) -> Self {
        FrameRefInfo {
            flags: 0,
            slots: 0,
            ref_frame_seq,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub frame_seq: u32,
    pub frag_idx: u16,
    pub frag_total: u16,
    pub wire_seq: u32,
    pub timestamp_us: u32,
    pub flags: u8,
    pub slots: u8,
    pub ref_frame_seq: u32,
}

impl FrameHeader {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.frame_seq.to_be_bytes());
        buf.extend_from_slice(&self.frag_idx.to_be_bytes());
        buf.extend_from_slice(&self.frag_total.to_be_bytes());
        buf.extend_from_slice(&self.wire_seq.to_be_bytes());
        buf.extend_from_slice(&self.timestamp_us.to_be_bytes());
        buf.push(self.flags);
        buf.push(self.slots);
        buf.extend_from_slice(&self.ref_frame_seq.to_be_bytes());
    }

    pub fn decode(data: &[u8]) -> Result<Self, ProtocolError> {
        if data.len() < FRAME_HEADER_SIZE {
            return Err(ProtocolError::TooShort {
                expected: FRAME_HEADER_SIZE,
                got: data.len(),
            });
        }
        Ok(FrameHeader {
            frame_seq: u32::from_be_bytes(data[0..4].try_into().unwrap()),
            frag_idx: u16::from_be_bytes(data[4..6].try_into().unwrap()),
            frag_total: u16::from_be_bytes(data[6..8].try_into().unwrap()),
            wire_seq: u32::from_be_bytes(data[8..12].try_into().unwrap()),
            timestamp_us: u32::from_be_bytes(data[12..16].try_into().unwrap()),
            flags: data[16],
            slots: data[17],
            ref_frame_seq: u32::from_be_bytes(data[18..22].try_into().unwrap()),
        })
    }

    /// Returns `true` if the IDR flag (bit 0) is set.
    pub fn is_keyframe(&self) -> bool {
        (self.flags & FRAME_FLAG_IDR) != 0
    }
}

// ---------------------------------------------------------------------------
// fragment_frame
// ---------------------------------------------------------------------------

/// Fragments a full-frame H.264 payload into MTU-sized datagrams.
///
/// Each datagram = [FrameHeader (22 B)]\[payload_fragment\]. Every fragment
/// carries `wire_seq = NO_ACK`. A keyframe is described as an IDR; a delta
/// frame as a P frame with an unknown reference. Use [`fragment_frame_ref`]
/// to state the reference.
/// Empty payload -> single datagram with no payload bytes. Errors as
/// [`fragment_frame_ref`] does.
pub fn fragment_frame(
    frame_seq: u32,
    timestamp_us: u32,
    is_keyframe: bool,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let info = if is_keyframe {
        FrameRefInfo::IDR
    } else {
        FrameRefInfo::predicted(REF_FRAME_NONE)
    };
    fragment_frame_ref(frame_seq, timestamp_us, info, payload, max_fragment_payload)
}

/// As [`fragment_frame`], with the frame's reference description given.
///
/// `frame_seq` is a 31-bit number ([`crate::seq`]); one with bit 31 set is a
/// caller bug (debug builds assert). The header never carries bit 31 either
/// way, because a frame record with it set would be routed to the tile path
/// by every receiver ([`is_tile_datagram`]).
///
/// # Errors
/// [`ProtocolError::TooManyFragments`] when the payload needs more than
/// [`MAX_FRAME_FRAGMENTS`] fragments: the client refuses such a frame, and the
/// count is a u16 on the wire, so past 65 535 it would wrap.
/// [`ProtocolError::AccessUnitTooLarge`] over [`MAX_H264_ACCESS_UNIT_BYTES`],
/// which the client abandons.
pub fn fragment_frame_ref(
    frame_seq: u32,
    timestamp_us: u32,
    info: FrameRefInfo,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    debug_assert_eq!(
        frame_seq & TILE_DATAGRAM_FLAG,
        0,
        "frame_seq {frame_seq:#x} has the tile flag (bit 31) set"
    );
    fragment_frame_masked(frame_seq, timestamp_us, info, payload, max_fragment_payload)
}

/// [`fragment_frame_ref`] without its debug assertion: writes
/// `frame_seq & FRAME_SEQ_MASK`, so no input can make a frame header
/// classify as a tile.
fn fragment_frame_masked(
    frame_seq: u32,
    timestamp_us: u32,
    info: FrameRefInfo,
    payload: &[u8],
    max_fragment_payload: usize,
) -> Result<Vec<Vec<u8>>, ProtocolError> {
    let frame_seq = frame_seq & crate::seq::FRAME_SEQ_MASK;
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
            let fh = FrameHeader {
                frame_seq,
                // idx < frag_total, which fits a u16.
                frag_idx: idx as u16,
                frag_total,
                wire_seq: NO_ACK,
                timestamp_us,
                flags: info.flags,
                slots: info.slots,
                ref_frame_seq: info.ref_frame_seq,
            };
            let mut buf = Vec::with_capacity(FRAME_HEADER_SIZE + chunk.len());
            fh.encode(&mut buf);
            buf.extend_from_slice(chunk);
            buf
        })
        .collect())
}

// ---------------------------------------------------------------------------
// decode_frame_datagram
// ---------------------------------------------------------------------------

/// Decodes a frame datagram into its FrameHeader and payload slice.
pub fn decode_frame_datagram(data: &[u8]) -> Result<(FrameHeader, &[u8]), ProtocolError> {
    let fh = FrameHeader::decode(data)?;
    let payload = &data[FRAME_HEADER_SIZE..];
    Ok((fh, payload))
}

// ---------------------------------------------------------------------------
// max_frame_fragment_payload
// ---------------------------------------------------------------------------

/// Returns the maximum frame payload bytes that fit in one datagram of `max_datagram_size`.
pub fn max_frame_fragment_payload(max_datagram_size: usize) -> usize {
    max_datagram_size.saturating_sub(FRAME_HEADER_SIZE)
}

// ---------------------------------------------------------------------------
// TILE_NACK envelope (0x05)
//
// Wire format:
//   [0]       discriminator: u8  (= TILE_NACK_ENVELOPE = 0x05)
//   [1]       count:         u8  (number of entries, ≤ TILE_NACK_MAX_ENTRIES)
//   [2..]     count × NackEntry, each 7 bytes:
//             [0..4] frame_seq u32 LE | [4] tile_x | [5] tile_y |
//             [6] pass_idx
//
// A tile pass is exactly one datagram, so an entry names a pass and there is
// no fragment to select. (H.264 frames still fragment, but they are never
// NACKed: they travel under their own frame header and recover through FEC.)
//
// `frame_seq` is LE on the wire to match the ACK envelope's existing
// convention.
// ---------------------------------------------------------------------------

/// Envelope discriminator byte for the per-pass NACK datagram
/// (client → server).
pub const TILE_NACK_ENVELOPE: u8 = 0x05;

/// Size on the wire of a single NACK entry.
pub const TILE_NACK_ENTRY_SIZE: usize = 7;

/// Maximum number of NACK entries per datagram. Mirrors the ACK envelope's
/// cap so a NackBatcher can use the same chunking pattern.
pub const TILE_NACK_MAX_ENTRIES: usize = 64;

/// One missing tile pass reported by the client.
///
/// `frame_seq` is encoded LE on the wire to match the ACK envelope's
/// existing convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileNackEntry {
    pub frame_seq: u32,
    pub tile_x: u8,
    pub tile_y: u8,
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
            buf.push(e.tile_x);
            buf.push(e.tile_y);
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
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let off = 2 + i * TILE_NACK_ENTRY_SIZE;
            entries.push(TileNackEntry {
                frame_seq: u32::from_le_bytes(data[off..off + 4].try_into().unwrap()),
                tile_x: data[off + 4],
                tile_y: data[off + 5],
                pass_idx: data[off + 6],
            });
        }
        Ok(Self { entries })
    }
}

// ---------------------------------------------------------------------------
// FRAME_ACK (0x0A, client -> server datagram)
//   [0]      discriminator:  u8  (= FRAME_ACK_ENVELOPE = 0x0A)
//   [1..5]   newest_seq:     u32 LE  newest *handled* frame (decoded or refused)
//   [5..13]  decoded_mask:   u64 LE  bit i = frame `newest_seq - i` was decoded
//   [13..21] refused_mask:   u64 LE  bit i = frame `newest_seq - i` was refused
// Little-endian by design (H.264 rework section 6.2). Cumulative: each ack
// restates the last 64 frames, so a lost ack costs nothing.
// ---------------------------------------------------------------------------

/// Datagram discriminator of the H.264 frame acknowledgement.
pub const FRAME_ACK_ENVELOPE: u8 = 0x0A;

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

    /// Decodes exactly one ack. Trailing bytes are rejected: the message has
    /// a fixed length, so extra bytes mean the sender is not speaking this
    /// format.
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
        if data.len() != FRAME_ACK_SIZE {
            return Err(ProtocolError::InvalidLength);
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
        // 31-bit serial order, as frame_seq is everywhere else.
        let back = crate::seq::forward(self.newest_seq, seq);
        back < 64 && (mask >> back) & 1 == 1
    }
}

// ---------------------------------------------------------------------------
// Inbound classification
// ---------------------------------------------------------------------------

/// The byte the datagram classifier still maps to `InboundKind::Hello`, until
/// the datagram namespace is rebuilt. No datagram carries it: HELLO is a
/// feedback-stream message (type 0x01) and the FEEDBACK datagram is gone.
const LEGACY_HELLO_DATAGRAM_TYPE: u8 = 0x01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboundKind {
    Empty,
    Unknown,
    Hello,         // LEGACY_HELLO_DATAGRAM_TYPE (0x01); deleted with the datagram cleanup
    AckBatchV1,    // superseded ACK revisions (0x02..=0x04 and 0x06): dropped
    TileNack,      // TILE_NACK_ENVELOPE (0x05)
    FrameAck,      // FRAME_ACK_ENVELOPE (0x0A)
    LossReport,    // fec::feedback::FEC_LOSS_REPORT_MSG_TYPE (0x07)
    AckBatchV4,    // fec::feedback::FEC_ACK_V4_MSG_TYPE (0x08)
    RepairRequest, // fec::feedback::FEC_REPAIR_REQUEST_MSG_TYPE (0x0B)
    FrameFragment, // first byte 0x10..=0x7F
    TileFragment,  // first byte 0x80..=0xFF (TILE_DATAGRAM_FLAG bit set)
}

/// Every discriminator that can lead the first byte of a **client -> server**
/// datagram, paired with the kind `classify_inbound` must return for it.
///
/// This is the single place to register an inbound message type. Two tests
/// hold it to that: one checks no two entries share a value, and the other
/// walks every envelope byte and fails if `classify_inbound` routes one that
/// is missing here. The second direction is the load-bearing one — it means
/// a new type cannot be wired into the classifier without being registered,
/// and therefore cannot collide with an existing type unnoticed.
///
/// Superseded revisions (0x02..=0x04 and 0x06) are deliberately absent: they
/// classify as `AckBatchV1`, which the tests treat as "not routed anywhere
/// that matters" — the server counts and drops them.
#[cfg(test)]
const INBOUND_DISCRIMINATORS: &[(&str, u8, InboundKind)] = &[
    (
        "feedback/hello",
        LEGACY_HELLO_DATAGRAM_TYPE,
        InboundKind::Hello,
    ),
    ("tile nack", TILE_NACK_ENVELOPE, InboundKind::TileNack),
    ("frame ack", FRAME_ACK_ENVELOPE, InboundKind::FrameAck),
    (
        "loss report",
        crate::fec::feedback::FEC_LOSS_REPORT_MSG_TYPE,
        InboundKind::LossReport,
    ),
    (
        "ack batch v4",
        crate::fec::feedback::FEC_ACK_V4_MSG_TYPE,
        InboundKind::AckBatchV4,
    ),
    (
        "repair request",
        crate::fec::feedback::FEC_REPAIR_REQUEST_MSG_TYPE,
        InboundKind::RepairRequest,
    ),
];

pub fn classify_inbound(data: &[u8]) -> InboundKind {
    let Some(&first) = data.first() else {
        return InboundKind::Empty;
    };
    match first {
        LEGACY_HELLO_DATAGRAM_TYPE => InboundKind::Hello,
        // Superseded ACK envelope revisions, named only so an old client shows
        // up as an old client rather than as `Unknown`. 0x04 was the rev2
        // tile-pass format; 0x06 the per-transmission batch, replaced by ACK
        // v4 (0x08, per bundle) when the rev 6 framing became unconditional.
        0x02..=0x04 | 0x06 => InboundKind::AckBatchV1,
        TILE_NACK_ENVELOPE => InboundKind::TileNack,
        FRAME_ACK_ENVELOPE => InboundKind::FrameAck,
        crate::fec::feedback::FEC_LOSS_REPORT_MSG_TYPE => InboundKind::LossReport,
        crate::fec::feedback::FEC_ACK_V4_MSG_TYPE => InboundKind::AckBatchV4,
        crate::fec::feedback::FEC_REPAIR_REQUEST_MSG_TYPE => InboundKind::RepairRequest,
        b if b < 0x10 => InboundKind::Unknown,
        b if b < 0x80 => InboundKind::FrameFragment,
        _ => InboundKind::TileFragment,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagram_header_roundtrip() {
        let original = DatagramHeader {
            frame_seq: 0xDEAD_BEEF,
            frag_idx: 3,
            frag_total: 7,
            wire_seq: 0xCAFE_F00D,
            timestamp_us: 123_456_789,
        };
        let mut buf = Vec::new();
        original.encode(&mut buf);
        assert_eq!(buf.len(), DATAGRAM_HEADER_SIZE);
        let decoded = DatagramHeader::decode(&buf).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn datagram_header_decode_short_input() {
        let short = vec![0u8; 15];
        let result = DatagramHeader::decode(&short);
        assert_eq!(
            result,
            Err(ProtocolError::TooShort {
                expected: DATAGRAM_HEADER_SIZE,
                got: 15
            })
        );
    }

    #[test]
    fn tile_header_roundtrip() {
        let original = TileHeader {
            tile_x: 5,
            tile_y: 3,
            codec: Codec::H264,
            lz4: false,
            generation: 10,
            pass: 0,
            payload_len: 99_999,
            repaint: false,
        };
        let mut buf = Vec::new();
        original.encode(&mut buf);
        assert_eq!(buf.len(), TILE_HEADER_SIZE);
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn tile_header_round_trips_the_repaint_bit() {
        for codec in [
            Codec::Skip,
            Codec::H264,
            Codec::PalRle,
            Codec::Solid,
            Codec::Cdf53,
        ] {
            for repaint in [false, true] {
                for lz4 in [false, true] {
                    let original = TileHeader {
                        tile_x: 7,
                        tile_y: 9,
                        codec,
                        lz4,
                        generation: 3,
                        pass: 4,
                        payload_len: 12,
                        repaint,
                    };
                    let mut buf = Vec::new();
                    original.encode(&mut buf);
                    let decoded = TileHeader::decode(&buf).unwrap();
                    assert_eq!(decoded, original, "codec {codec:?} repaint {repaint}");
                }
            }
        }
    }

    #[test]
    fn codec_bits_masks_the_repaint_bit() {
        assert_eq!(codec_bits(0x80 | (5 << 1) | 1), 5);
        assert_eq!(codec_bits(5 << 1 | 1), 5);
        assert_eq!(codec_bits(0xFF), 0x3F);
    }

    #[test]
    fn the_repaint_bit_does_not_change_the_codec() {
        // Bit 7 is repaint; bits 6..1 are the codec; bit 0 is lz4.
        let buf = vec![0, 0, 0x80 | (5 << 1), 0, 0, 0, 0, 0];
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.codec, Codec::Cdf53);
        assert!(decoded.repaint);
        assert!(!decoded.lz4);
    }

    #[test]
    fn tile_header_codec_lz4_packing() {
        // Cdf53=5, lz4=true → packed byte = (5 << 1) | 1 = 11
        let th = TileHeader {
            tile_x: 0,
            tile_y: 0,
            codec: Codec::Cdf53,
            lz4: true,
            generation: 0,
            pass: 0,
            payload_len: 0,
            repaint: false,
        };
        let mut buf = Vec::new();
        th.encode(&mut buf);
        assert_eq!(buf[2], 11u8);

        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.codec, Codec::Cdf53);
        assert!(decoded.lz4);
    }

    /// Raw was removed. A tile header naming the old value must not decode.
    #[test]
    fn the_removed_raw_codec_value_is_a_decode_error() {
        assert!(matches!(
            Codec::from_u8(4),
            Err(ProtocolError::UnknownCodec(4))
        ));
        // (4 << 1) | 0 in the packed byte of a tile header.
        let buf = vec![0, 0, 8, 0, 0, 0, 0, 0];
        assert!(TileHeader::decode(&buf).is_err());
    }

    #[test]
    fn tile_header_gen_pass_packing_roundtrip() {
        let original = TileHeader {
            tile_x: 1,
            tile_y: 2,
            codec: Codec::Solid,
            lz4: false,
            generation: 5,
            pass: 9,
            payload_len: 4,
            repaint: false,
        };
        let mut buf = Vec::new();
        original.encode(&mut buf);
        // Byte [3] must be (5 << 4) | 9 = 0x59
        assert_eq!(buf[3], 0x59);
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.generation, 5);
        assert_eq!(decoded.pass, 9);
        assert_eq!(decoded, original);
    }

    #[test]
    fn tile_header_decode_max_nibble_values() {
        // Decoding a byte with gen=15, pass=15 yields the max values.
        let buf = vec![0, 0, 0, 0xFF, 0, 0, 0, 4];
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.generation, 15);
        assert_eq!(decoded.pass, 15);
    }

    #[test]
    fn tile_header_encode_clips_generation_and_pass_to_4_bits() {
        // generation=0x1F and pass=0x1F should both clip to 0x0F on the wire.
        let h = TileHeader {
            tile_x: 0,
            tile_y: 0,
            codec: Codec::Solid,
            lz4: false,
            generation: 0x1F,
            pass: 0x1F,
            payload_len: 0,
            repaint: false,
        };
        let mut buf = Vec::new();
        h.encode(&mut buf);
        assert_eq!(buf[3], 0xFF, "both nibbles must clip to 0x0F");
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.generation, 15);
        assert_eq!(decoded.pass, 15);
    }

    #[test]
    fn tile_header_generation_zero_decodes_as_pass_zero() {
        // A header byte of 0x00 for generation and pass decodes as gen=0, pass=0.
        let buf = vec![3, 4, 0, 0x00, 0, 0, 0, 0];
        let decoded = TileHeader::decode(&buf).unwrap();
        assert_eq!(decoded.generation, 0);
        assert_eq!(decoded.pass, 0);
    }

    #[test]
    fn encode_tile_datagram_single_fragment() {
        let payload = vec![0xABu8; 100];
        let datagrams = fragment_tile(
            &TileFragmentInputs {
                frame_seq: 1,
                tile_x: 2,
                tile_y: 3,
                codec: Codec::Solid,
                generation: 0,
                pass: 0,
                timestamp_us: 5000,
                repaint: false,
            },
            &payload,
            1200,
        )
        .unwrap();
        assert_eq!(datagrams.len(), 1);

        let dg = &datagrams[0];
        let (dh, th, frag_payload) = decode_tile_datagram(dg).unwrap();

        assert_eq!(dh.frame_seq, 1);
        assert_eq!(dh.frag_idx, 0);
        assert_eq!(dh.frag_total, 1);
        assert_eq!(dh.timestamp_us, 5000);

        assert_eq!(th.tile_x, 2);
        assert_eq!(th.tile_y, 3);
        assert_eq!(th.codec, Codec::Solid);
        assert_eq!(th.payload_len, 100);

        assert_eq!(frag_payload, payload.as_slice());
    }

    #[test]
    fn fragment_tile_multiple_fragments() {
        // A tile is at most MAX_TILE_PAYLOAD bytes; a small fragment size
        // still splits it.
        let payload: Vec<u8> = (0u8..=255).cycle().take(MAX_TILE_PAYLOAD).collect();
        let max_frag = MAX_TILE_PAYLOAD / 3 + 1;
        let frags = MAX_TILE_PAYLOAD.div_ceil(max_frag);
        assert_eq!(frags, 3, "premise");
        let datagrams = fragment_tile(
            &TileFragmentInputs {
                frame_seq: 7,
                tile_x: 0,
                tile_y: 0,
                codec: Codec::H264,
                generation: 0,
                pass: 0,
                timestamp_us: 999,
                repaint: false,
            },
            &payload,
            max_frag,
        )
        .unwrap();

        assert_eq!(datagrams.len(), frags);

        // Verify each datagram has the right frag_idx and frag_total.
        for (i, dg) in datagrams.iter().enumerate() {
            let (dh, th, _) = decode_tile_datagram(dg).unwrap();
            assert_eq!(dh.frame_seq, 7);
            assert_eq!(dh.frag_idx, i as u16);
            assert_eq!(dh.frag_total, frags as u16);
            assert_eq!(th.payload_len as usize, MAX_TILE_PAYLOAD);
        }

        // Reassemble and verify matches original.
        let mut reassembled = Vec::new();
        for dg in &datagrams {
            let (_, _, frag) = decode_tile_datagram(dg).unwrap();
            reassembled.extend_from_slice(frag);
        }
        assert_eq!(reassembled, payload);
    }

    #[test]
    fn fragment_tile_empty_payload_skip_codec() {
        let datagrams = fragment_tile(
            &TileFragmentInputs {
                frame_seq: 0,
                tile_x: 0,
                tile_y: 0,
                codec: Codec::Skip,
                generation: 0,
                pass: 0,
                timestamp_us: 0,
                repaint: false,
            },
            &[],
            1200,
        )
        .unwrap();
        assert_eq!(datagrams.len(), 1);

        let (dh, th, frag_payload) = decode_tile_datagram(&datagrams[0]).unwrap();
        assert_eq!(dh.frag_total, 1);
        assert_eq!(th.codec, Codec::Skip);
        assert_eq!(th.payload_len, 0);
        assert!(frag_payload.is_empty());
    }

    #[test]
    fn frame_header_roundtrip() {
        let original = FrameHeader {
            frame_seq: 0x0000_1234,
            frag_idx: 2,
            frag_total: 5,
            wire_seq: 0xCAFE_F00D,
            timestamp_us: 987_654_321,
            flags: FRAME_FLAG_IDR | FRAME_FLAG_MARK_LT,
            slots: 0b0110,
            ref_frame_seq: 0x0000_1233,
        };
        let mut buf = Vec::new();
        original.encode(&mut buf);
        assert_eq!(buf.len(), FRAME_HEADER_SIZE);
        let decoded = FrameHeader::decode(&buf).unwrap();
        assert_eq!(decoded, original);
        assert!(decoded.is_keyframe());
    }

    #[test]
    fn frame_header_v2_layout_is_byte_exact() {
        let fh = FrameHeader {
            frame_seq: 0x0102_0304,
            frag_idx: 0x0506,
            frag_total: 0x0708,
            wire_seq: 0x090A_0B0C,
            timestamp_us: 0x0D0E_0F10,
            flags: 0x11,
            slots: 0x12,
            ref_frame_seq: 0x1314_1516,
        };
        let mut buf = Vec::new();
        fh.encode(&mut buf);
        assert_eq!(FRAME_HEADER_SIZE, 22);
        assert_eq!(
            buf,
            [
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 0x11, 0x12, 0x13, 0x14,
                0x15, 0x16
            ]
        );
    }

    #[test]
    fn frame_header_decode_rejects_every_short_length() {
        let mut buf = Vec::new();
        FrameHeader::decode(&[0u8; FRAME_HEADER_SIZE])
            .unwrap()
            .encode(&mut buf);
        for len in 0..FRAME_HEADER_SIZE {
            assert_eq!(
                FrameHeader::decode(&buf[..len]),
                Err(ProtocolError::TooShort {
                    expected: FRAME_HEADER_SIZE,
                    got: len
                })
            );
        }
        // The old 14-byte header must not decode as a v2 header.
        assert!(FrameHeader::decode(&[0u8; 14]).is_err());
    }

    #[test]
    fn fragment_frame_stamps_no_ack_and_reference_info() {
        let dgs = fragment_frame(5, 1, true, &[7u8; 300], 100).unwrap();
        assert_eq!(dgs.len(), 3);
        for dg in &dgs {
            let (fh, _) = decode_frame_datagram(dg).unwrap();
            assert_eq!(fh.wire_seq, NO_ACK);
            assert_eq!(fh.flags, FRAME_FLAG_IDR);
            assert_eq!(fh.ref_frame_seq, REF_FRAME_NONE);
        }
        let dgs = fragment_frame_ref(6, 1, FrameRefInfo::predicted(5), &[7u8; 10], 100).unwrap();
        let (fh, _) = decode_frame_datagram(&dgs[0]).unwrap();
        assert!(!fh.is_keyframe());
        assert_eq!(fh.ref_frame_seq, 5);
        assert_eq!(fh.slots, 0);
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
        assert_eq!(buf[0], 0x0A);
        assert_eq!(&buf[1..5], &[4, 3, 2, 1], "little-endian");
        assert_eq!(&buf[5..7], &[0x18, 0x17]);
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
        // Trailing bytes are rejected.
        let mut long = good.clone();
        long.push(0);
        assert_eq!(FrameAck::decode(&long), Err(ProtocolError::InvalidLength));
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
    fn frame_ack_classifies_and_is_not_a_frame_fragment() {
        assert_eq!(classify_inbound(&[0x0A]), InboundKind::FrameAck);
        assert_ne!(
            FRAME_ACK_ENVELOPE,
            crate::fec::feedback::FEC_ACK_V4_MSG_TYPE
        );
        assert_ne!(FRAME_ACK_ENVELOPE, TILE_NACK_ENVELOPE);
    }

    #[test]
    fn fec_v2_feedback_discriminators_classify() {
        assert_eq!(classify_inbound(&[0x07]), InboundKind::LossReport);
        assert_eq!(classify_inbound(&[0x08]), InboundKind::AckBatchV4);
        assert_eq!(classify_inbound(&[0x0B]), InboundKind::RepairRequest);
        assert_eq!(
            classify_inbound(&[0x09]),
            InboundKind::Unknown,
            "0x09 stays free"
        );
    }

    /// The producer of frame numbers is 31-bit, and so is what it writes:
    /// whatever `frame_seq` a caller hands in, no frame header is classified
    /// as a tile by the receiver's discriminator.
    #[test]
    fn fragment_frame_never_sets_tile_flag() {
        for seq in [0, 1, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, u32::MAX] {
            let dgs = fragment_frame_masked(seq, 0, FrameRefInfo::IDR, &[7u8; 50], 20).unwrap();
            assert!(dgs.len() > 1, "the case must cover every fragment");
            for dg in &dgs {
                assert!(!is_tile_datagram(dg), "seq {seq:#x} classified as a tile");
                let (fh, _) = decode_frame_datagram(dg).unwrap();
                assert_eq!(fh.frame_seq, seq & crate::seq::FRAME_SEQ_MASK);
            }
        }
    }

    /// The public entry refuses a flagged number in a debug build, so a
    /// producer that forgot to mask is found by its own tests.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "tile flag")]
    fn fragment_frame_ref_asserts_on_a_flagged_seq() {
        fragment_frame_ref(TILE_DATAGRAM_FLAG | 5, 0, FrameRefInfo::IDR, &[1], 8).unwrap();
    }

    #[test]
    fn frame_header_discriminator() {
        // Frame datagram: bit 31 of frame_seq = 0
        let fh = FrameHeader {
            frame_seq: 42,
            frag_idx: 0,
            frag_total: 1,
            wire_seq: NO_ACK,
            timestamp_us: 0,
            flags: 0,
            slots: 0,
            ref_frame_seq: REF_FRAME_NONE,
        };
        let mut frame_buf = Vec::new();
        fh.encode(&mut frame_buf);
        assert!(
            !is_tile_datagram(&frame_buf),
            "frame datagram must have bit 31 = 0"
        );

        // Tile datagram: bit 31 of frame_seq = 1 (TILE_DATAGRAM_FLAG set)
        let dh = DatagramHeader {
            frame_seq: TILE_DATAGRAM_FLAG | 42,
            frag_idx: 0,
            frag_total: 1,
            wire_seq: 0,
            timestamp_us: 0,
        };
        let mut tile_buf = Vec::new();
        dh.encode(&mut tile_buf);
        // Pad with a tile header's worth of zeros so is_tile_datagram only checks first 4 bytes
        tile_buf.extend_from_slice(&[0u8; TILE_HEADER_SIZE]);
        assert!(
            is_tile_datagram(&tile_buf),
            "tile datagram must have bit 31 = 1"
        );
    }

    #[test]
    fn fragment_frame_single() {
        let payload = vec![0xCDu8; 500];
        let datagrams = fragment_frame(10, 8000, true, &payload, 1200).unwrap();
        assert_eq!(datagrams.len(), 1);

        let (fh, frag_payload) = decode_frame_datagram(&datagrams[0]).unwrap();
        assert_eq!(fh.frame_seq, 10);
        assert_eq!(fh.frag_idx, 0);
        assert_eq!(fh.frag_total, 1);
        assert_eq!(fh.timestamp_us, 8000);
        assert!(fh.is_keyframe());
        assert_eq!(frag_payload, payload.as_slice());
    }

    #[test]
    fn fragment_frame_multiple() {
        let payload: Vec<u8> = (0u8..=255).cycle().take(5000).collect();
        let max_frag = 1200;
        let datagrams = fragment_frame(99, 12345, false, &payload, max_frag).unwrap();

        // ceil(5000 / 1200) = 5
        assert_eq!(datagrams.len(), 5);

        for (i, dg) in datagrams.iter().enumerate() {
            let (fh, _) = decode_frame_datagram(dg).unwrap();
            assert_eq!(fh.frame_seq, 99);
            assert_eq!(fh.frag_idx, i as u16);
            assert_eq!(fh.frag_total, 5);
            assert_eq!(fh.timestamp_us, 12345);
            assert!(!fh.is_keyframe());
        }

        // Reassemble and verify matches original.
        let mut reassembled = Vec::new();
        for dg in &datagrams {
            let (_, frag) = decode_frame_datagram(dg).unwrap();
            reassembled.extend_from_slice(frag);
        }
        assert_eq!(reassembled, payload);
    }

    #[test]
    fn datagram_header_includes_wire_seq() {
        // Header must be 16 bytes (was 12 before wire_seq was added). This
        // assert catches accidental shrinkage just as well as growth.
        assert_eq!(DATAGRAM_HEADER_SIZE, 16, "header changed size");

        // Mid-range value: catches the obvious encode/decode mistakes.
        let h = DatagramHeader {
            frame_seq: TILE_DATAGRAM_FLAG | 42,
            frag_idx: 1,
            frag_total: 3,
            wire_seq: 0xDEADBEEF,
            timestamp_us: 1_000_000,
        };
        let mut buf = Vec::new();
        h.encode(&mut buf);
        assert_eq!(buf.len(), DATAGRAM_HEADER_SIZE);
        let parsed = DatagramHeader::decode(&buf).expect("decode");
        assert_eq!(parsed.wire_seq, 0xDEADBEEF);
        assert_eq!(parsed.timestamp_us, 1_000_000);
        assert_eq!(parsed.frame_seq, TILE_DATAGRAM_FLAG | 42);

        // wire_seq = 0 (the "not yet stamped" sentinel) round-trips exactly.
        // If `wire_seq` and `timestamp_us` were swapped at offset 8/12 this
        // would still pass — so the next case nails the offsets down.
        let h_zero = DatagramHeader {
            frame_seq: 0,
            frag_idx: 0,
            frag_total: 1,
            wire_seq: 0,
            timestamp_us: 7,
        };
        let mut buf_zero = Vec::new();
        h_zero.encode(&mut buf_zero);
        let parsed_zero = DatagramHeader::decode(&buf_zero).expect("decode");
        assert_eq!(parsed_zero.wire_seq, 0);
        assert_eq!(parsed_zero.timestamp_us, 7);
        // Verify offsets: wire_seq lives at bytes 8..12, timestamp_us at 12..16.
        // With wire_seq=0 and timestamp_us=7 these slices must differ; an
        // off-by-two encode would smear the 7 into the wire_seq slot.
        assert_eq!(&buf_zero[8..12], &[0, 0, 0, 0]);
        assert_eq!(&buf_zero[12..16], &[0, 0, 0, 7]);

        // wire_seq = u32::MAX (the wrap-edge value) round-trips exactly.
        let h_max = DatagramHeader {
            frame_seq: 1,
            frag_idx: 0,
            frag_total: 1,
            wire_seq: u32::MAX,
            timestamp_us: u32::MAX,
        };
        let mut buf_max = Vec::new();
        h_max.encode(&mut buf_max);
        let parsed_max = DatagramHeader::decode(&buf_max).expect("decode");
        assert_eq!(parsed_max.wire_seq, u32::MAX);
        assert_eq!(parsed_max.timestamp_us, u32::MAX);
    }

    #[test]
    fn frame_dimensions_datagram_roundtrip() {
        let dg = build_frame_dimensions_datagram(
            /*frame_seq*/ 42, /*ts*/ 1000, /*width*/ 1920, /*height*/ 1080,
        );
        // Total: 16 (DatagramHeader) + 8 (TileHeader) + 8 (payload) = 32 bytes.
        assert_eq!(dg.len(), 32);

        let (dh, th, payload) = decode_tile_datagram(&dg).expect("decode failed");
        // Tile-datagram flag must be set in frame_seq.
        assert_ne!(
            dh.frame_seq & TILE_DATAGRAM_FLAG,
            0,
            "TILE_DATAGRAM_FLAG must be set"
        );
        assert_eq!(dh.frame_seq & !TILE_DATAGRAM_FLAG, 42);
        assert_eq!(dh.frag_idx, 0);
        assert_eq!(dh.frag_total, 1);
        assert_eq!(dh.timestamp_us, 1000);

        assert_eq!(th.tile_x, FRAME_DIMENSIONS_SENTINEL_X);
        assert_eq!(th.tile_y, FRAME_DIMENSIONS_SENTINEL_Y);
        assert_eq!(th.codec, Codec::Skip);
        assert_eq!(th.payload_len, 8);

        assert_eq!(payload.len(), 8);
        let w = u32::from_be_bytes(payload[0..4].try_into().unwrap());
        let h = u32::from_be_bytes(payload[4..8].try_into().unwrap());
        assert_eq!(w, 1920);
        assert_eq!(h, 1080);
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
        assert_eq!(TILE_NACK_ENTRY_SIZE, 7);
        assert_eq!(buf.len(), 2 + 2 * 7);
        assert_eq!(&buf[2..9], &[100, 0, 0, 0, 5, 7, 3]);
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
    fn classify_envelope_routes_by_first_byte() {
        // Tile fragment: bit 31 of frame_seq set
        let mut tile_dg = vec![0u8; DATAGRAM_HEADER_SIZE + TILE_HEADER_SIZE];
        tile_dg[0] = 0x80; // TILE_DATAGRAM_FLAG high byte
        assert_eq!(classify_inbound(&tile_dg), InboundKind::TileFragment);

        // Frame fragment: bit 31 clear
        let mut frame_dg = vec![0u8; FRAME_HEADER_SIZE];
        frame_dg[0] = 0x10;
        assert_eq!(classify_inbound(&frame_dg), InboundKind::FrameFragment);

        // Envelopes
        assert_eq!(classify_inbound(&[0x03]), InboundKind::AckBatchV1);
        // 0x04 is the superseded rev2 ACK format: inbound it means an old client.
        assert_eq!(classify_inbound(&[0x04]), InboundKind::AckBatchV1);
        assert_eq!(
            classify_inbound(&[0x06]),
            InboundKind::AckBatchV1,
            "the per-transmission ACK of the unframed protocol is superseded"
        );
        assert_eq!(
            classify_inbound(&[crate::fec::feedback::FEC_ACK_V4_MSG_TYPE]),
            InboundKind::AckBatchV4,
            "the current ACK revision routes to the ACK v4 handler"
        );
        assert_eq!(
            classify_inbound(&[TILE_NACK_ENVELOPE]),
            InboundKind::TileNack
        );
        assert_eq!(classify_inbound(&[0x09]), InboundKind::Unknown);
        assert_eq!(classify_inbound(&[]), InboundKind::Empty);
    }

    #[test]
    fn ack_v4_is_not_misrouted_to_another_handler() {
        assert_ne!(
            classify_inbound(&[crate::fec::feedback::FEC_ACK_V4_MSG_TYPE]),
            InboundKind::TileNack
        );
    }

    #[test]
    fn inbound_message_discriminators_do_not_collide() {
        // A collision does not fail loudly -- it silently routes one message
        // type into another's handler, which drops it.
        for (i, (name_a, a, _)) in INBOUND_DISCRIMINATORS.iter().enumerate() {
            for (name_b, b, _) in &INBOUND_DISCRIMINATORS[i + 1..] {
                assert_ne!(a, b, "{name_a} and {name_b} share discriminator 0x{a:02x}");
            }
            assert_eq!(
                classify_inbound(&[*a]),
                INBOUND_DISCRIMINATORS[i].2,
                "{name_a} (0x{a:02x}) does not classify as its registered kind"
            );
        }
    }

    #[test]
    fn every_routed_envelope_byte_is_registered() {
        // The direction that actually protects us. The collision test above
        // can only compare types someone remembered to list; this one walks
        // the whole envelope range and fails if `classify_inbound` routes a
        // byte that is not registered. A new message type therefore cannot
        // be wired into the classifier without landing in
        // `INBOUND_DISCRIMINATORS`, where the collision check will see it.
        //
        // Verified against the real gap: adding a second constant with an
        // existing value passed all 110 tests before this existed.
        for byte in 0x00u8..0x10 {
            let kind = classify_inbound(&[byte]);
            match kind {
                // Not routed to a handler of its own.
                InboundKind::Unknown | InboundKind::AckBatchV1 => continue,
                _ => {}
            }
            assert!(
                INBOUND_DISCRIMINATORS
                    .iter()
                    .any(|(_, v, k)| *v == byte && *k == kind),
                "classify_inbound routes 0x{byte:02x} to {kind:?}, but it is not in \
                 INBOUND_DISCRIMINATORS -- register it there so the collision check \
                 covers it"
            );
        }
    }

    /// A tile is one datagram on any QUIC path: the largest tile payload fits
    /// the payload room measured at the 1200-byte QUIC floor (1136 bytes), and
    /// the encoder yields exactly one datagram for it.
    #[test]
    fn the_largest_tile_payload_is_one_datagram_at_the_quic_floor() {
        const FLOOR_PAYLOAD: usize = 1136;
        assert_eq!(MAX_TILE_PAYLOAD, crate::codec::pal_rle::MAX_PAL_RLE_PAYLOAD);
        const { assert!(MAX_TILE_PAYLOAD <= FLOOR_PAYLOAD) };
        let payload = vec![0xA5u8; MAX_TILE_PAYLOAD];
        let inputs = TileFragmentInputs {
            frame_seq: 1,
            tile_x: 0,
            tile_y: 0,
            codec: Codec::PalRle,
            generation: 0,
            pass: 0,
            timestamp_us: 0,
            repaint: false,
        };
        let dg = encode_tile_datagram(&inputs, &payload);
        let (dh, _th, body) = decode_tile_datagram(&dg).unwrap();
        assert_eq!((dh.frag_idx, dh.frag_total), (0, 1));
        assert_eq!(body, payload.as_slice());
        assert_eq!(
            fragment_tile(&inputs, &payload, FLOOR_PAYLOAD)
                .unwrap()
                .len(),
            1
        );
    }

    // ── Checked fragment counts ───────────────────────────────────

    fn frame_info() -> FrameRefInfo {
        FrameRefInfo::predicted(REF_FRAME_NONE)
    }

    #[test]
    #[cfg_attr(miri, ignore = "over two minutes under Miri")]
    fn a_frame_of_exactly_the_most_fragments_is_fragmented() {
        const FRAG: usize = 4;
        let payload = vec![0xA5u8; usize::from(MAX_FRAME_FRAGMENTS) * FRAG];
        let dgs = fragment_frame_ref(1, 0, frame_info(), &payload, FRAG).unwrap();
        assert_eq!(dgs.len(), usize::from(MAX_FRAME_FRAGMENTS));
        let (fh, _) = decode_frame_datagram(dgs.last().unwrap()).unwrap();
        assert_eq!(fh.frag_total, MAX_FRAME_FRAGMENTS);
        assert_eq!(fh.frag_idx, MAX_FRAME_FRAGMENTS - 1);
    }

    #[test]
    fn a_frame_of_one_fragment_too_many_is_refused() {
        const FRAG: usize = 4;
        let payload = vec![0u8; (usize::from(MAX_FRAME_FRAGMENTS) + 1) * FRAG];
        assert_eq!(
            fragment_frame_ref(1, 0, frame_info(), &payload, FRAG),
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
            fragment_frame_ref(1, 0, frame_info(), &payload, FRAG),
            Err(ProtocolError::TooManyFragments { needed: 65_537, .. })
        ));
        assert!(matches!(
            fragment_frame(1, 0, true, &payload, FRAG),
            Err(ProtocolError::TooManyFragments { .. })
        ));
    }

    #[test]
    fn an_access_unit_over_the_clients_byte_limit_is_refused() {
        // Few enough fragments (large ones), but more bytes than the client
        // would ever assemble.
        let payload = vec![0u8; MAX_H264_ACCESS_UNIT_BYTES + 1];
        assert_eq!(
            fragment_frame_ref(1, 0, frame_info(), &payload, 1 << 20),
            Err(ProtocolError::AccessUnitTooLarge {
                len: MAX_H264_ACCESS_UNIT_BYTES + 1,
                max: MAX_H264_ACCESS_UNIT_BYTES
            })
        );
        let at_limit = vec![0u8; MAX_H264_ACCESS_UNIT_BYTES];
        assert!(fragment_frame_ref(1, 0, frame_info(), &at_limit, 1 << 20).is_ok());
    }

    fn tile_inputs() -> TileFragmentInputs {
        TileFragmentInputs {
            frame_seq: 1,
            tile_x: 0,
            tile_y: 0,
            codec: Codec::Cdf53,
            generation: 0,
            pass: 0,
            timestamp_us: 0,
            repaint: false,
        }
    }

    #[test]
    fn fragment_tile_stamps_the_repaint_bit_into_every_fragment() {
        for repaint in [false, true] {
            let inputs = TileFragmentInputs {
                repaint,
                ..tile_inputs()
            };
            // Three fragments, so every one of them is checked.
            let dgs = fragment_tile(&inputs, &[7u8; 25], 10).unwrap();
            assert_eq!(dgs.len(), 3);
            for dg in &dgs {
                let th = TileHeader::decode(&dg[DATAGRAM_HEADER_SIZE..]).unwrap();
                assert_eq!(th.repaint, repaint);
                assert_eq!(th.codec, Codec::Cdf53);
            }
        }
    }

    #[test]
    fn a_tile_is_one_datagram_at_most_max_tile_payload() {
        let at_limit = vec![0u8; MAX_TILE_PAYLOAD];
        assert!(fragment_tile(&tile_inputs(), &at_limit, MAX_TILE_PAYLOAD).is_ok());
        let over = vec![0u8; MAX_TILE_PAYLOAD + 1];
        assert_eq!(
            fragment_tile(&tile_inputs(), &over, MAX_TILE_PAYLOAD + 1),
            Err(ProtocolError::TilePayloadTooLong {
                len: MAX_TILE_PAYLOAD + 1,
                max: MAX_TILE_PAYLOAD
            })
        );
    }
}
