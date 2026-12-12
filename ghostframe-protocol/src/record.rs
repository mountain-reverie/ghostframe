// SPDX-License-Identifier: MIT OR Apache-2.0
//! Records: what a SOURCE or PLAIN frame carries.
//!
//! A frame's bytes after its header are a sequence of `[len u16][record]`
//! (`fec::frame::push_record`, `fec::frame::records`), where `len` counts the
//! record from its **kind byte** to its end. This module is the record itself:
//! `[kind u8][kind-specific fields][payload]`, little-endian, the layouts of
//! `docs/wire-protocol.md` section 4. A receiver dispatches on the kind byte
//! and nothing else: a record of a kind it does not know is skipped
//! ([`Record::Unknown`]), and the walk continues, so adding a kind never
//! breaks an older reader.
//!
//! | Kind | Name | Fixed bytes |
//! | --- | --- | --- |
//! | 0x01 | TILE | 14 ([`TILE_RECORD_HEADER_LEN`]), then the payload |
//! | 0x02 | H264_FRAGMENT | 16 ([`H264_FRAGMENT_HEADER_LEN`]), then the payload |
//! | 0x03 | FRAME_INFO | 5, then a TLV list (typed by [`crate::frame_info::FrameInfo`]) |
//! | 0x04 | FRAME_DIMENSIONS | 13 |
//! | 0x05 | EVICTION | 2 |
//! | 0x06-0x08 | reserved (TILE_DELTA, COPY, H264_TILE_MASK) | none: skipped |

use crate::eviction::EvictionReason;
use crate::protocol::Codec;

pub const RECORD_KIND_TILE: u8 = 0x01;
pub const RECORD_KIND_H264_FRAGMENT: u8 = 0x02;
pub const RECORD_KIND_FRAME_INFO: u8 = 0x03;
pub const RECORD_KIND_FRAME_DIMENSIONS: u8 = 0x04;
pub const RECORD_KIND_EVICTION: u8 = 0x05;
/// Reserved (#518 and the delta-tile follow-up): registered, never sent,
/// skipped and counted by a receiver.
pub const RECORD_KIND_TILE_DELTA: u8 = 0x06;
pub const RECORD_KIND_COPY: u8 = 0x07;
pub const RECORD_KIND_H264_TILE_MASK: u8 = 0x08;

/// The server-to-client record namespace: the one registry. Values are dense
/// from 0x01; 0x00 is invalid. A new kind is added here and to
/// [`parse_record`]; a test fails if a kind is routed without being
/// registered, or two share a value.
pub const RECORD_KINDS: &[(u8, &str)] = &[
    (RECORD_KIND_TILE, "TILE"),
    (RECORD_KIND_H264_FRAGMENT, "H264_FRAGMENT"),
    (RECORD_KIND_FRAME_INFO, "FRAME_INFO"),
    (RECORD_KIND_FRAME_DIMENSIONS, "FRAME_DIMENSIONS"),
    (RECORD_KIND_EVICTION, "EVICTION"),
    (RECORD_KIND_TILE_DELTA, "TILE_DELTA"),
    (RECORD_KIND_COPY, "COPY"),
    (RECORD_KIND_H264_TILE_MASK, "H264_TILE_MASK"),
];

/// TILE: kind, codec, flags, pass, `frame_seq` 4, `tile_x` 2, `tile_y` 2,
/// `generation` 2.
pub const TILE_RECORD_HEADER_LEN: usize = 14;
/// H264_FRAGMENT: kind, flags, slots, reserved, `frame_seq` 4, `frag_idx` 2,
/// `frag_total` 2, `ref_frame_seq` 4.
pub const H264_FRAGMENT_HEADER_LEN: usize = 16;
/// FRAME_INFO: kind, `frame_seq` 4; the TLV fields follow.
pub const FRAME_INFO_HEADER_LEN: usize = 5;
/// FRAME_DIMENSIONS: kind, `frame_seq` 4, `width` 4, `height` 4.
pub const FRAME_DIMENSIONS_RECORD_LEN: usize = 13;
/// EVICTION: kind, `reason`.
pub const EVICTION_RECORD_LEN: usize = 2;

/// TILE `flags` bit 0: the tile is a repaint of content the client already
/// had (#478), not a change of it.
pub const TILE_FLAG_REPAINT: u8 = 0x01;
/// The largest `pass` a TILE record may name.
pub const MAX_TILE_PASS: u8 = 15;

/// A record that cannot be read. The receiver drops it (counted); the walk of
/// its frame continues with the next record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    #[error("empty record")]
    Empty,
    #[error("record of kind {kind:#04x} is {got} bytes, shorter than its {need}-byte header")]
    Truncated { kind: u8, need: usize, got: usize },
    #[error("tile record names codec {0}, which this build does not define")]
    UnknownCodec(u8),
    #[error("tile record names pass {0}, above {MAX_TILE_PASS}")]
    BadPass(u8),
}

/// One pass of one tile (kind 0x01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileRecord<'a> {
    pub codec: Codec,
    /// Flags bit 0: see [`TILE_FLAG_REPAINT`].
    pub repaint: bool,
    /// 0 to [`MAX_TILE_PASS`].
    pub pass: u8,
    pub frame_seq: u32,
    pub tile_x: u16,
    pub tile_y: u16,
    /// A counter per tile, wrapping; superseding is by serial order.
    pub generation: u16,
    pub payload: &'a [u8],
}

impl TileRecord<'_> {
    /// The record's bytes, without the frame's `len` prefix.
    pub fn encode(&self) -> Vec<u8> {
        debug_assert!(self.pass <= MAX_TILE_PASS, "pass {}", self.pass);
        let mut v = Vec::with_capacity(TILE_RECORD_HEADER_LEN + self.payload.len());
        v.push(RECORD_KIND_TILE);
        v.push(self.codec as u8);
        v.push(if self.repaint { TILE_FLAG_REPAINT } else { 0 });
        v.push(self.pass);
        v.extend_from_slice(&self.frame_seq.to_le_bytes());
        v.extend_from_slice(&self.tile_x.to_le_bytes());
        v.extend_from_slice(&self.tile_y.to_le_bytes());
        v.extend_from_slice(&self.generation.to_le_bytes());
        v.extend_from_slice(self.payload);
        v
    }
}

/// One slice of an H.264 access unit (kind 0x02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264Fragment<'a> {
    /// `FRAME_FLAG_*` bits.
    pub flags: u8,
    /// Bits 0-1 `mark_lt_idx`, bits 2-3 `target_lt_idx`.
    pub slots: u8,
    pub frame_seq: u32,
    pub frag_idx: u16,
    pub frag_total: u16,
    /// The frame this one predicts from. `0` and meaningless when
    /// `FRAME_FLAG_NO_REF` is set: read it through [`Self::reference`].
    pub ref_frame_seq: u32,
    pub payload: &'a [u8],
}

impl H264Fragment<'_> {
    /// The record's bytes, without the frame's `len` prefix.
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(H264_FRAGMENT_HEADER_LEN + self.payload.len());
        v.push(RECORD_KIND_H264_FRAGMENT);
        v.push(self.flags);
        v.push(self.slots);
        v.push(0);
        v.extend_from_slice(&self.frame_seq.to_le_bytes());
        v.extend_from_slice(&self.frag_idx.to_le_bytes());
        v.extend_from_slice(&self.frag_total.to_le_bytes());
        // NO_REF says the field is ignored: it is always written 0.
        let reference = if self.reference().is_some() {
            self.ref_frame_seq
        } else {
            0
        };
        v.extend_from_slice(&reference.to_le_bytes());
        v.extend_from_slice(self.payload);
        v
    }

    /// The frame this one predicts from; `None` when `FRAME_FLAG_NO_REF` is
    /// set (an IDR, or a reference the sender does not know). 0 and
    /// `0xFFFF_FFFF` are frame numbers like any other.
    pub fn reference(&self) -> Option<u32> {
        (self.flags & crate::protocol::FRAME_FLAG_NO_REF == 0).then_some(self.ref_frame_seq)
    }

    /// Whether the IDR flag is set.
    pub fn is_keyframe(&self) -> bool {
        self.flags & crate::protocol::FRAME_FLAG_IDR != 0
    }
}

/// A parsed record. Borrows from the bytes it was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    Tile(TileRecord<'a>),
    H264Fragment(H264Fragment<'a>),
    /// Kind 0x03. `body` is the TLV list after `frame_seq`, raw; read it with
    /// [`crate::frame_info::FrameInfo::parse`].
    FrameInfo {
        frame_seq: u32,
        body: &'a [u8],
    },
    FrameDimensions {
        frame_seq: u32,
        width: u32,
        height: u32,
    },
    Eviction {
        reason: EvictionReason,
    },
    /// A registered kind with no implementation (0x06-0x08): skipped and
    /// counted, like an unknown one. `body` is what follows the kind byte.
    Reserved {
        kind: u8,
        body: &'a [u8],
    },
    /// A kind this build does not know: skipped and counted.
    Unknown {
        kind: u8,
        body: &'a [u8],
    },
}

/// The 4 bytes at `at`, little-endian. The caller has checked the length.
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn need(kind: u8, bytes: &[u8], need: usize) -> Result<(), RecordError> {
    if bytes.len() < need {
        return Err(RecordError::Truncated {
            kind,
            need,
            got: bytes.len(),
        });
    }
    Ok(())
}

/// The codec byte and the payload of a TILE record, read without decoding the
/// rest; `None` for any other kind or a record shorter than its header. For
/// the diagnostics and loss predicates that look at a record's bytes.
pub fn peek_tile(bytes: &[u8]) -> Option<(u8, &[u8])> {
    if bytes.first() != Some(&RECORD_KIND_TILE) || bytes.len() < TILE_RECORD_HEADER_LEN {
        return None;
    }
    Some((bytes[1], &bytes[TILE_RECORD_HEADER_LEN..]))
}

/// OR `flags` (`FRAME_FLAG_*`) into the flags byte of an H264_FRAGMENT record
/// in `buf`. Returns whether `buf` is one; it is left as it was when not.
pub fn set_fragment_flags(buf: &mut [u8], flags: u8) -> bool {
    if buf.len() < H264_FRAGMENT_HEADER_LEN || buf[0] != RECORD_KIND_H264_FRAGMENT {
        return false;
    }
    buf[1] |= flags;
    true
}

/// The `frame_seq` of an H264_FRAGMENT record; `None` for any other kind or a
/// record shorter than its header.
pub fn fragment_frame_seq(bytes: &[u8]) -> Option<u32> {
    match parse_record(bytes) {
        Ok(Record::H264Fragment(f)) => Some(f.frame_seq),
        _ => None,
    }
}

/// Parses one record: the bytes after its `len` prefix, starting at the kind
/// byte. Never panics.
///
/// A record shorter than its kind's fixed header is [`RecordError::Truncated`].
/// Bytes past the fixed fields of FRAME_DIMENSIONS and EVICTION are ignored (a
/// later build may append fields). A TILE with codec 0 or an undefined codec is
/// [`RecordError::UnknownCodec`]; with a pass above 15, [`RecordError::BadPass`].
/// Reserved TILE flag bits are ignored.
pub fn parse_record(bytes: &[u8]) -> Result<Record<'_>, RecordError> {
    let Some(&kind) = bytes.first() else {
        return Err(RecordError::Empty);
    };
    match kind {
        RECORD_KIND_TILE => {
            need(kind, bytes, TILE_RECORD_HEADER_LEN)?;
            let codec =
                Codec::from_u8(bytes[1]).map_err(|_| RecordError::UnknownCodec(bytes[1]))?;
            let pass = bytes[3];
            if pass > MAX_TILE_PASS {
                return Err(RecordError::BadPass(pass));
            }
            Ok(Record::Tile(TileRecord {
                codec,
                repaint: bytes[2] & TILE_FLAG_REPAINT != 0,
                pass,
                frame_seq: u32_at(bytes, 4),
                tile_x: u16_at(bytes, 8),
                tile_y: u16_at(bytes, 10),
                generation: u16_at(bytes, 12),
                payload: &bytes[TILE_RECORD_HEADER_LEN..],
            }))
        }
        RECORD_KIND_H264_FRAGMENT => {
            need(kind, bytes, H264_FRAGMENT_HEADER_LEN)?;
            let flags = bytes[1];
            Ok(Record::H264Fragment(H264Fragment {
                flags,
                slots: bytes[2],
                frame_seq: u32_at(bytes, 4),
                frag_idx: u16_at(bytes, 8),
                frag_total: u16_at(bytes, 10),
                // Ignored under NO_REF: normalised to 0 so nothing can read it.
                ref_frame_seq: if flags & crate::protocol::FRAME_FLAG_NO_REF != 0 {
                    0
                } else {
                    u32_at(bytes, 12)
                },
                payload: &bytes[H264_FRAGMENT_HEADER_LEN..],
            }))
        }
        RECORD_KIND_FRAME_INFO => {
            need(kind, bytes, FRAME_INFO_HEADER_LEN)?;
            Ok(Record::FrameInfo {
                frame_seq: u32_at(bytes, 1),
                body: &bytes[FRAME_INFO_HEADER_LEN..],
            })
        }
        RECORD_KIND_FRAME_DIMENSIONS => {
            need(kind, bytes, FRAME_DIMENSIONS_RECORD_LEN)?;
            Ok(Record::FrameDimensions {
                frame_seq: u32_at(bytes, 1),
                width: u32_at(bytes, 5),
                height: u32_at(bytes, 9),
            })
        }
        RECORD_KIND_EVICTION => {
            need(kind, bytes, EVICTION_RECORD_LEN)?;
            Ok(Record::Eviction {
                reason: EvictionReason::from_byte(bytes[1]),
            })
        }
        RECORD_KIND_TILE_DELTA | RECORD_KIND_COPY | RECORD_KIND_H264_TILE_MASK => {
            Ok(Record::Reserved {
                kind,
                body: &bytes[1..],
            })
        }
        other => Ok(Record::Unknown {
            kind: other,
            body: &bytes[1..],
        }),
    }
}

/// A FRAME_DIMENSIONS record (13 bytes), without the `len` prefix.
pub fn build_frame_dimensions_record(frame_seq: u32, width: u32, height: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(FRAME_DIMENSIONS_RECORD_LEN);
    v.push(RECORD_KIND_FRAME_DIMENSIONS);
    v.extend_from_slice(&frame_seq.to_le_bytes());
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&height.to_le_bytes());
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fec::frame::{push_record, records};
    use crate::protocol::{FRAME_FLAG_IDR, FRAME_FLAG_MARK_LT};

    #[test]
    fn golden_tile() {
        let t = TileRecord {
            codec: Codec::Cdf53,
            repaint: false,
            pass: 7,
            frame_seq: 0x0403_0201,
            tile_x: 0x0605,
            tile_y: 0x0807,
            generation: 0x0A09,
            payload: &[0xEE, 0xFF],
        };
        let want = vec![
            0x01, 0x05, 0x00, 0x07, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0xEE, 0xFF,
        ];
        assert_eq!(t.encode(), want);
        assert_eq!(parse_record(&want), Ok(Record::Tile(t)));
        assert_eq!(want.len(), TILE_RECORD_HEADER_LEN + 2);
    }

    #[test]
    fn golden_tile_with_repaint() {
        let t = TileRecord {
            codec: Codec::Solid,
            repaint: true,
            pass: 0,
            frame_seq: 9,
            tile_x: 1,
            tile_y: 2,
            generation: 3,
            payload: &[1, 2, 3, 4],
        };
        let want = vec![
            0x01, 0x03, 0x01, 0x00, 9, 0, 0, 0, 1, 0, 2, 0, 3, 0, 1, 2, 3, 4,
        ];
        assert_eq!(t.encode(), want);
        assert_eq!(parse_record(&want), Ok(Record::Tile(t)));
    }

    #[test]
    fn golden_h264_fragment() {
        let f = H264Fragment {
            flags: FRAME_FLAG_IDR | FRAME_FLAG_MARK_LT,
            slots: 0x05,
            frame_seq: 0x0403_0201,
            frag_idx: 0x0605,
            frag_total: 0x0807,
            ref_frame_seq: 0x0C0B_0A09,
            payload: &[0xAA],
        };
        let want = vec![
            0x02, 0x05, 0x05, 0x00, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0xAA,
        ];
        assert_eq!(f.encode(), want);
        assert_eq!(parse_record(&want), Ok(Record::H264Fragment(f)));
        assert_eq!(want.len(), H264_FRAGMENT_HEADER_LEN + 1);
        assert!(f.is_keyframe());
    }

    #[test]
    fn the_last_fragment_may_carry_no_payload() {
        let f = H264Fragment {
            flags: 0,
            slots: 0,
            frame_seq: 1,
            frag_idx: 1,
            frag_total: 2,
            ref_frame_seq: 0,
            payload: &[],
        };
        let b = f.encode();
        assert_eq!(b.len(), H264_FRAGMENT_HEADER_LEN);
        assert_eq!(parse_record(&b), Ok(Record::H264Fragment(f)));
    }

    #[test]
    fn golden_frame_dimensions() {
        let want = vec![0x04, 1, 2, 3, 4, 0x80, 0x07, 0, 0, 0x38, 0x04, 0, 0];
        assert_eq!(build_frame_dimensions_record(0x0403_0201, 1920, 1080), want);
        assert_eq!(
            parse_record(&want),
            Ok(Record::FrameDimensions {
                frame_seq: 0x0403_0201,
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(want.len(), FRAME_DIMENSIONS_RECORD_LEN);
    }

    #[test]
    fn golden_eviction() {
        let want = vec![0x05, 0x01];
        assert_eq!(
            crate::eviction::build_eviction_record(EvictionReason::DisplacedByNewSession),
            want
        );
        assert_eq!(
            parse_record(&want),
            Ok(Record::Eviction {
                reason: EvictionReason::DisplacedByNewSession
            })
        );
        assert_eq!(
            parse_record(&[0x05, 0xEE]),
            Ok(Record::Eviction {
                reason: EvictionReason::Unknown(0xEE)
            })
        );
    }

    #[test]
    fn frame_info_parses_to_its_raw_body() {
        assert_eq!(
            parse_record(&[0x03, 9, 0, 0, 0, 0x01, 0x04, 1, 2, 3, 4]),
            Ok(Record::FrameInfo {
                frame_seq: 9,
                body: &[0x01, 0x04, 1, 2, 3, 4]
            })
        );
        assert_eq!(
            parse_record(&[0x03, 9, 0, 0, 0]),
            Ok(Record::FrameInfo {
                frame_seq: 9,
                body: &[]
            })
        );
    }

    #[test]
    fn reserved_kinds_parse_as_reserved() {
        for kind in [
            RECORD_KIND_TILE_DELTA,
            RECORD_KIND_COPY,
            RECORD_KIND_H264_TILE_MASK,
        ] {
            assert_eq!(
                parse_record(&[kind, 1, 2, 3]),
                Ok(Record::Reserved {
                    kind,
                    body: &[1, 2, 3]
                }),
                "kind {kind:#04x}"
            );
            assert_eq!(
                parse_record(&[kind]),
                Ok(Record::Reserved { kind, body: &[] })
            );
        }
    }

    /// An unknown kind is skipped by its length and the next record still
    /// parses: the property that lets a kind be added without breaking an
    /// older reader.
    #[test]
    fn unknown_record_kind_is_skipped() {
        let tile = TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass: 0,
            frame_seq: 5,
            tile_x: 1,
            tile_y: 1,
            generation: 0,
            payload: &[9, 9, 9, 9],
        };
        let mut bundle = Vec::new();
        push_record(&mut bundle, &[0x7E, 0xDE, 0xAD, 0xBE, 0xEF]);
        push_record(&mut bundle, &tile.encode());
        let parsed: Vec<Record<'_>> = records(&bundle)
            .map(|r| parse_record(r.unwrap()).unwrap())
            .collect();
        assert_eq!(
            parsed,
            vec![
                Record::Unknown {
                    kind: 0x7E,
                    body: &[0xDE, 0xAD, 0xBE, 0xEF]
                },
                Record::Tile(tile)
            ]
        );
    }

    #[test]
    fn a_record_shorter_than_its_header_is_truncated() {
        for (kind, need) in [
            (RECORD_KIND_TILE, TILE_RECORD_HEADER_LEN),
            (RECORD_KIND_H264_FRAGMENT, H264_FRAGMENT_HEADER_LEN),
            (RECORD_KIND_FRAME_INFO, FRAME_INFO_HEADER_LEN),
            (RECORD_KIND_FRAME_DIMENSIONS, FRAME_DIMENSIONS_RECORD_LEN),
            (RECORD_KIND_EVICTION, EVICTION_RECORD_LEN),
        ] {
            for got in 1..need {
                let mut b = vec![0u8; got];
                b[0] = kind;
                // Codec 3 so a tile is not refused for its codec first.
                if kind == RECORD_KIND_TILE && got > 1 {
                    b[1] = 3;
                }
                assert_eq!(
                    parse_record(&b),
                    Err(RecordError::Truncated { kind, need, got }),
                    "kind {kind:#04x}, {got} bytes"
                );
            }
        }
        assert_eq!(parse_record(&[]), Err(RecordError::Empty));
    }

    #[test]
    fn a_tile_with_codec_zero_or_a_bad_pass_is_refused() {
        let mut b = TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass: 0,
            frame_seq: 1,
            tile_x: 0,
            tile_y: 0,
            generation: 0,
            payload: &[0; 4],
        }
        .encode();
        b[1] = 0;
        assert_eq!(parse_record(&b), Err(RecordError::UnknownCodec(0)));
        b[1] = 4;
        assert_eq!(parse_record(&b), Err(RecordError::UnknownCodec(4)));
        b[1] = 3;
        b[3] = 16;
        assert_eq!(parse_record(&b), Err(RecordError::BadPass(16)));
        b[3] = 15;
        assert!(parse_record(&b).is_ok());
    }

    #[test]
    fn tile_coordinates_above_254_round_trip() {
        for (x, y) in [(300u16, 255u16), (254, 255), (256, 1), (8191, 8191)] {
            let t = TileRecord {
                codec: Codec::Solid,
                repaint: false,
                pass: 0,
                frame_seq: 1,
                tile_x: x,
                tile_y: y,
                generation: 0,
                payload: &[0; 4],
            };
            assert_eq!(parse_record(&t.encode()), Ok(Record::Tile(t)));
        }
    }

    #[test]
    fn frame_seq_is_full_width_both_ways() {
        for seq in [0x8000_0007u32, u32::MAX, 0x7FFF_FFFF] {
            let t = TileRecord {
                codec: Codec::Solid,
                repaint: false,
                pass: 0,
                frame_seq: seq,
                tile_x: 0,
                tile_y: 0,
                generation: 0,
                payload: &[0; 4],
            };
            let b = t.encode();
            assert_eq!(&b[4..8], &seq.to_le_bytes(), "written whole");
            assert_eq!(parse_record(&b), Ok(Record::Tile(t)), "read whole");
        }
        let d = build_frame_dimensions_record(u32::MAX, 1, 2);
        assert_eq!(
            parse_record(&d),
            Ok(Record::FrameDimensions {
                frame_seq: u32::MAX,
                width: 1,
                height: 2
            })
        );
    }

    #[test]
    fn record_kinds_are_registered_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        for (kind, name) in RECORD_KINDS {
            assert_ne!(*kind, 0, "{name}: 0x00 is invalid in every namespace");
            assert!(seen.insert(*kind), "{name}: kind {kind:#04x} defined twice");
        }
        for i in 1..=RECORD_KINDS.len() as u8 {
            assert!(seen.contains(&i), "kind {i:#04x} skipped: not dense");
        }
        // Nothing is routed that is not registered, and everything registered
        // is routed (not `Unknown`).
        for kind in 0x00u8..=0xFF {
            let mut b = vec![0u8; 32];
            b[0] = kind;
            b[1] = 3; // a defined codec for TILE
            let routed = !matches!(
                parse_record(&b),
                Ok(Record::Unknown { .. }) | Err(RecordError::Empty)
            );
            assert_eq!(routed, seen.contains(&kind), "kind {kind:#04x}");
        }
    }

    #[test]
    fn peeks_and_flag_setter_follow_the_kind() {
        let t = TileRecord {
            codec: Codec::PalRle,
            repaint: false,
            pass: 0,
            frame_seq: 9,
            tile_x: 1,
            tile_y: 2,
            generation: 3,
            payload: &[7, 8],
        }
        .encode();
        assert_eq!(peek_tile(&t), Some((Codec::PalRle as u8, &[7u8, 8][..])));
        assert_eq!(fragment_frame_seq(&t), None);
        let mut tc = t.clone();
        assert!(!set_fragment_flags(&mut tc, 0x10));
        assert_eq!(tc, t);
        let mut h = H264Fragment {
            flags: 0x01,
            slots: 0,
            frame_seq: 0x7FFF_FFFF,
            frag_idx: 0,
            frag_total: 1,
            ref_frame_seq: 0,
            payload: &[1],
        }
        .encode();
        assert_eq!(peek_tile(&h), None);
        assert_eq!(fragment_frame_seq(&h), Some(0x7FFF_FFFF));
        assert!(set_fragment_flags(&mut h, 0x10));
        assert_eq!(h[1], 0x11);
        assert_eq!(peek_tile(&h[..3]), None);
    }
}
