// SPDX-License-Identifier: MIT OR Apache-2.0
//! FRAME_INFO (record kind 0x03): per-frame metadata, best effort.
//!
//! `[kind 0x03][frame_seq u32][fields...]`, the fields a TLV list
//! `[field u8][len u8][value]`, little-endian. Sent once per frame that has
//! content, inside the first bundle that carries the frame; never
//! retransmitted, never acknowledged as content, so a client that never gets
//! it loses only metadata. A field this build does not know is skipped by its
//! `len` (the sender is newer, not wrong).
//!
//! | Field | Name | Value |
//! | --- | --- | --- |
//! | 0x01 | `capture_us` | u32, server monotonic clock, wrapping |
//! | 0x02 | `input_echo` | u32, the `client_time_us` of the newest INPUT injected before this capture |
//! | 0x03 | `stages` | u32 x 2, µs: input injected to capture start; capture start to this record being built |
//! | 0x04 | `echo_source` | u8: 0 the library's heuristic, 1 the embedder named the frame |

use crate::record::RECORD_KIND_FRAME_INFO;

pub const FRAME_INFO_FIELD_CAPTURE_US: u8 = 0x01;
pub const FRAME_INFO_FIELD_INPUT_ECHO: u8 = 0x02;
pub const FRAME_INFO_FIELD_STAGES: u8 = 0x03;
pub const FRAME_INFO_FIELD_ECHO_SOURCE: u8 = 0x04;

/// `echo_source`: the library's own guess, the first changed frame after the
/// injection (spec 8.2).
pub const ECHO_SOURCE_HEURISTIC: u8 = 0;
/// `echo_source`: the embedder named the frame through the server C API
/// (spec 8.5).
pub const ECHO_SOURCE_EMBEDDER: u8 = 1;

/// The FRAME_INFO field namespace: the one registry. Dense from 0x01, 0x00
/// invalid. A new field is added here and to [`FrameInfo::parse`]; a test
/// fails if a registered field is not understood, or two share a value.
pub const FRAME_INFO_FIELDS: &[(u8, &str)] = &[
    (FRAME_INFO_FIELD_CAPTURE_US, "capture_us"),
    (FRAME_INFO_FIELD_INPUT_ECHO, "input_echo"),
    (FRAME_INFO_FIELD_STAGES, "stages"),
    (FRAME_INFO_FIELD_ECHO_SOURCE, "echo_source"),
];

/// A FRAME_INFO that cannot be read. The receiver drops the metadata; the
/// frame itself is unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameInfoError {
    #[error("FRAME_INFO field header cut short")]
    Truncated,
    #[error("FRAME_INFO field {field:#04x} is {got} bytes, not {want}")]
    BadFieldLength { field: u8, want: u8, got: u8 },
}

/// The fields of one FRAME_INFO. `None` is "not sent".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameInfo {
    pub frame_seq: u32,
    pub capture_us: Option<u32>,
    pub input_echo: Option<u32>,
    pub echo_source: Option<u8>,
    pub stages: Option<[u32; 2]>,
}

fn put_field(out: &mut Vec<u8>, id: u8, value: &[u8]) {
    out.push(id);
    out.push(value.len() as u8);
    out.extend_from_slice(value);
}

impl FrameInfo {
    /// The record's bytes (kind, `frame_seq`, fields), without the frame's
    /// `len` prefix, appended to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.push(RECORD_KIND_FRAME_INFO);
        out.extend_from_slice(&self.frame_seq.to_le_bytes());
        if let Some(v) = self.capture_us {
            put_field(out, FRAME_INFO_FIELD_CAPTURE_US, &v.to_le_bytes());
        }
        if let Some(v) = self.input_echo {
            put_field(out, FRAME_INFO_FIELD_INPUT_ECHO, &v.to_le_bytes());
        }
        if let Some([a, b]) = self.stages {
            let mut v = [0u8; 8];
            v[..4].copy_from_slice(&a.to_le_bytes());
            v[4..].copy_from_slice(&b.to_le_bytes());
            put_field(out, FRAME_INFO_FIELD_STAGES, &v);
        }
        if let Some(v) = self.echo_source {
            put_field(out, FRAME_INFO_FIELD_ECHO_SOURCE, &[v]);
        }
    }

    /// Reads the TLV `body` of the record whose `frame_seq` is given
    /// (`Record::FrameInfo { frame_seq, body }`). Unknown fields are skipped
    /// by their `len`; a known field shorter than its registered width is an error, a longer one (a later revision appended to it) is read for its known prefix and the rest skipped, and a
    /// field repeated keeps its last value.
    pub fn parse(frame_seq: u32, body: &[u8]) -> Result<FrameInfo, FrameInfoError> {
        let mut info = FrameInfo {
            frame_seq,
            ..FrameInfo::default()
        };
        let mut rest = body;
        while !rest.is_empty() {
            let [field, len, tail @ ..] = rest else {
                return Err(FrameInfoError::Truncated);
            };
            let len_us = usize::from(*len);
            if tail.len() < len_us {
                return Err(FrameInfoError::Truncated);
            }
            let (value, next) = tail.split_at(len_us);
            let want = |want: u8| {
                if *len >= want {
                    Ok(())
                } else {
                    Err(FrameInfoError::BadFieldLength {
                        field: *field,
                        want,
                        got: *len,
                    })
                }
            };
            let u32_at =
                |i: usize| u32::from_le_bytes([value[i], value[i + 1], value[i + 2], value[i + 3]]);
            match *field {
                FRAME_INFO_FIELD_CAPTURE_US => {
                    want(4)?;
                    info.capture_us = Some(u32_at(0));
                }
                FRAME_INFO_FIELD_INPUT_ECHO => {
                    want(4)?;
                    info.input_echo = Some(u32_at(0));
                }
                FRAME_INFO_FIELD_STAGES => {
                    want(8)?;
                    info.stages = Some([u32_at(0), u32_at(4)]);
                }
                FRAME_INFO_FIELD_ECHO_SOURCE => {
                    want(1)?;
                    info.echo_source = Some(value[0]);
                }
                _ => {}
            }
            rest = next;
        }
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Record, parse_record};

    fn all() -> FrameInfo {
        FrameInfo {
            frame_seq: 0x0403_0201,
            capture_us: Some(0x0807_0605),
            input_echo: Some(0x0C0B_0A09),
            echo_source: Some(1),
            stages: Some([0x11, 0x22]),
        }
    }

    #[test]
    fn golden_frame_info_with_every_field() {
        let mut b = Vec::new();
        all().encode(&mut b);
        let want = vec![
            0x03, 1, 2, 3, 4, // kind, frame_seq
            0x01, 4, 5, 6, 7, 8, // capture_us
            0x02, 4, 9, 10, 11, 12, // input_echo
            0x03, 8, 0x11, 0, 0, 0, 0x22, 0, 0, 0, // stages
            0x04, 1, 1, // echo_source
        ];
        assert_eq!(b, want);
        let Ok(Record::FrameInfo { frame_seq, body }) = parse_record(&b) else {
            panic!("kind 0x03 parses as FrameInfo");
        };
        assert_eq!(FrameInfo::parse(frame_seq, body), Ok(all()));
    }

    #[test]
    fn capture_only_is_thirteen_bytes_in_a_bundle() {
        // What the server sends every frame: header 5 + one 6-byte field,
        // 2 more for the bundle's `len` prefix.
        let mut b = Vec::new();
        FrameInfo {
            frame_seq: 9,
            capture_us: Some(1),
            ..FrameInfo::default()
        }
        .encode(&mut b);
        assert_eq!(b.len() + 2, 13);
    }

    #[test]
    fn unknown_frame_info_field_is_skipped() {
        // Unknown 0x7F (3 bytes) between two known fields: both still read.
        let body = [
            0x01, 4, 1, 0, 0, 0, // capture_us
            0x7F, 3, 0xDE, 0xAD, 0xBE, // unknown
            0x04, 1, 1, // echo_source
        ];
        let info = FrameInfo::parse(5, &body).unwrap();
        assert_eq!(info.capture_us, Some(1));
        assert_eq!(info.echo_source, Some(1));
        assert_eq!(info.frame_seq, 5);
    }

    #[test]
    fn a_cut_or_mis_sized_field_is_an_error() {
        assert_eq!(FrameInfo::parse(1, &[0x01]), Err(FrameInfoError::Truncated));
        assert_eq!(
            FrameInfo::parse(1, &[0x01, 4, 1, 2]),
            Err(FrameInfoError::Truncated)
        );
        assert_eq!(
            FrameInfo::parse(1, &[0x01, 3, 1, 2, 3]),
            Err(FrameInfoError::BadFieldLength {
                field: 1,
                want: 4,
                got: 3
            })
        );
        assert_eq!(
            FrameInfo::parse(1, &[]),
            Ok(FrameInfo {
                frame_seq: 1,
                ..FrameInfo::default()
            })
        );
    }

    #[test]
    fn a_grown_known_field_reads_its_prefix_and_the_next_field_still_parses() {
        // capture_us grown by two appended bytes, then echo_source.
        let body = [
            0x01, 6, 1, 0, 0, 0, 0xAA, 0xBB, // capture_us, 2 bytes grown
            0x03, 10, 0x11, 0, 0, 0, 0x22, 0, 0, 0, 9, 9, // stages grown
            0x04, 1, 1, // echo_source
        ];
        let info = FrameInfo::parse(5, &body).unwrap();
        assert_eq!(info.capture_us, Some(1));
        assert_eq!(info.stages, Some([0x11, 0x22]));
        assert_eq!(info.echo_source, Some(1));
    }

    #[test]
    fn a_short_known_field_is_an_error() {
        for (field, len) in [(1u8, 3u8), (2, 3), (3, 7), (4, 0)] {
            let mut body = vec![field, len];
            body.extend(std::iter::repeat_n(0u8, usize::from(len)));
            assert!(
                matches!(
                    FrameInfo::parse(1, &body),
                    Err(FrameInfoError::BadFieldLength { .. })
                ),
                "field {field:#04x} of {len} bytes"
            );
        }
    }

    #[test]
    fn frame_info_fields_are_registered_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        for (id, name) in FRAME_INFO_FIELDS {
            assert_ne!(*id, 0, "{name}: 0x00 is invalid in every namespace");
            assert!(seen.insert(*id), "{name}: field {id:#04x} defined twice");
        }
        for i in 1..=FRAME_INFO_FIELDS.len() as u8 {
            assert!(seen.contains(&i), "field {i:#04x} skipped: not dense");
        }
        // Every registered field is understood: a body carrying only it
        // changes the parse result from the empty one (a field registered
        // but not parsed would read as unknown and change nothing).
        let empty = FrameInfo::parse(0, &[]).unwrap();
        for (id, name) in FRAME_INFO_FIELDS {
            let len = match *id {
                FRAME_INFO_FIELD_STAGES => 8,
                FRAME_INFO_FIELD_ECHO_SOURCE => 1,
                _ => 4,
            };
            let mut body = vec![*id, len];
            body.extend(std::iter::repeat_n(7u8, usize::from(len)));
            let got = FrameInfo::parse(0, &body)
                .unwrap_or_else(|e| panic!("{name}: registered but not parsed: {e}"));
            assert_ne!(got, empty, "{name}: registered but skipped as unknown");
        }
        // And nothing outside the registry is understood.
        let outside = FRAME_INFO_FIELDS.len() as u8 + 1;
        assert_eq!(
            FrameInfo::parse(0, &[outside, 1, 7]).unwrap(),
            empty,
            "field {outside:#04x} is not registered, so it must read as unknown"
        );
    }
}
