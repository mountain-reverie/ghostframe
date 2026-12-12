// SPDX-License-Identifier: MIT OR Apache-2.0
//! Records of the reliable client -> server repair-status stream. The stream
//! opens with [`crate::stream::STREAM_KIND_REPAIR_STATUS`] (consumed by the
//! caller); then `[type u8][len u16 LE][body]`, `len` <= 1020, framed by
//! [`TlvReader`]. An unknown type and a body that does not decode are skipped
//! by `len` and counted (`StatusReader::malformed`); only a `len` over the cap
//! fails the stream.

use crate::stream::{CLIENT_STREAM_CAP, TlvError, TlvReader, write_tlv};

pub const FEC_STATUS_RECOVERED: u8 = 0x01;
pub const FEC_STATUS_CONTENT_REJECTED: u8 = 0x02;
pub const FEC_STATUS_DECLINED: u8 = 0x03;
pub const FEC_STATUS_MAX_RECORD_BODY: usize = CLIENT_STREAM_CAP as usize;

/// The repair-status stream's namespace: the one registry. Values are dense
/// from 0x01; 0x00 is invalid.
pub const REPAIR_STATUS_TYPES: &[(u8, &str)] = &[
    (FEC_STATUS_RECOVERED, "RECOVERED"),
    (FEC_STATUS_CONTENT_REJECTED, "CONTENT_REJECTED"),
    (FEC_STATUS_DECLINED, "DECLINED"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclineReason {
    Pruned = 1,
    Evicted = 2,
    InvalidSymbol = 3,
    LengthBound = 4,
    HeaderMismatch = 5,
}

impl DeclineReason {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Pruned),
            2 => Some(Self::Evicted),
            3 => Some(Self::InvalidSymbol),
            4 => Some(Self::LengthBound),
            5 => Some(Self::HeaderMismatch),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusRecord {
    Recovered(Vec<u32>),
    ContentRejected(Vec<(u32, u8)>),
    Declined {
        block_id: u16,
        reason: DeclineReason,
        k: u8,
        missing: Vec<u8>,
    },
}

impl StatusRecord {
    /// Panics if the body would exceed `FEC_STATUS_MAX_RECORD_BODY` or a list is empty.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut body = Vec::new();
        let kind = match self {
            Self::Recovered(v) => {
                assert!(!v.is_empty());
                for s in v {
                    body.extend_from_slice(&s.to_le_bytes());
                }
                FEC_STATUS_RECOVERED
            }
            Self::ContentRejected(v) => {
                assert!(!v.is_empty());
                for (s, idx) in v {
                    body.extend_from_slice(&s.to_le_bytes());
                    body.push(*idx);
                }
                FEC_STATUS_CONTENT_REJECTED
            }
            Self::Declined {
                block_id,
                reason,
                k,
                missing,
            } => {
                debug_assert_eq!(missing.len(), usize::from(*k).div_ceil(8));
                debug_assert!(
                    (usize::from(*k)..missing.len() * 8)
                        .all(|i| missing[i / 8] >> (i % 8) & 1 == 0),
                    "bit set beyond k"
                );
                body.extend_from_slice(&block_id.to_le_bytes());
                body.push(*reason as u8);
                body.push(*k);
                body.extend_from_slice(missing);
                FEC_STATUS_DECLINED
            }
        };
        assert!(body.len() <= FEC_STATUS_MAX_RECORD_BODY);
        write_tlv(out, kind, &body);
    }
}

/// Why a repair-status stream failed for good.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum StatusError {
    #[error("framing: {0}")]
    Framing(#[from] TlvError),
}

/// A failed [`StatusReader::push`]: the error, and the records that decoded
/// in the same call before it (a RECOVERED among them is still a fact the
/// caller must act on). The batch is empty on a call after the reader failed.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
#[error("{error}")]
pub struct StatusFailure {
    pub error: StatusError,
    pub batch: StatusBatch,
}

/// Why one record's body did not decode (the record is skipped).
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
enum BodyError {
    #[error("bad length {len} for record type 0x{kind:02x}")]
    BadLength { kind: u8, len: usize },
    #[error("bad DECLINED record: {0}")]
    BadDecline(&'static str),
}

fn check_len(kind: u8, len: usize) -> Result<(), BodyError> {
    let ok = match kind {
        FEC_STATUS_RECOVERED => len.is_multiple_of(4),
        FEC_STATUS_CONTENT_REJECTED => len.is_multiple_of(5),
        // 4 + ceil(k/8), k in 1..=255
        _ => (5..=36).contains(&len),
    };
    if len == 0 || len > FEC_STATUS_MAX_RECORD_BODY || !ok {
        return Err(BodyError::BadLength { kind, len });
    }
    Ok(())
}

fn decode_body(kind: u8, body: &[u8]) -> Result<StatusRecord, BodyError> {
    check_len(kind, body.len())?;
    match kind {
        FEC_STATUS_RECOVERED => Ok(StatusRecord::Recovered(
            body.chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect(),
        )),
        FEC_STATUS_CONTENT_REJECTED => Ok(StatusRecord::ContentRejected(
            body.chunks_exact(5)
                .map(|c| (u32::from_le_bytes([c[0], c[1], c[2], c[3]]), c[4]))
                .collect(),
        )),
        _ => {
            let block_id = u16::from_le_bytes([body[0], body[1]]);
            let reason = DeclineReason::from_u8(body[2]).ok_or(BodyError::BadDecline("reason"))?;
            let k = body[3];
            if k == 0 {
                return Err(BodyError::BadDecline("k is zero"));
            }
            let k_us = usize::from(k);
            let missing = &body[4..];
            if missing.len() != k_us.div_ceil(8) {
                return Err(BodyError::BadDecline("bitmap length"));
            }
            if (k_us..missing.len() * 8).any(|i| missing[i / 8] >> (i % 8) & 1 != 0) {
                return Err(BodyError::BadDecline("bit set beyond k"));
            }
            Ok(StatusRecord::Declined {
                block_id,
                reason,
                k,
                missing: missing.to_vec(),
            })
        }
    }
}

/// What one [`StatusReader::push`] found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StatusBatch {
    /// The records that decoded, in order.
    pub records: Vec<StatusRecord>,
    /// Records skipped in this push: an unknown type, or a body that did not
    /// decode.
    pub malformed: u64,
}

/// Reads the repair-status stream (the stream-kind byte already consumed).
#[derive(Debug)]
pub struct StatusReader {
    tlv: TlvReader,
    failed: Option<StatusError>,
}

impl Default for StatusReader {
    fn default() -> Self {
        Self {
            tlv: TlvReader::client(),
            failed: None,
        }
    }
}

impl StatusReader {
    /// Append stream bytes; return every complete record, keep a partial tail.
    /// Unknown types and bodies that do not decode are skipped by their `len`
    /// and counted in [`StatusBatch::malformed`].
    ///
    /// A `len` over the cap fails the reader for good: every later call
    /// returns the same error. Records decoded earlier in the failing call come
    /// back in [`StatusFailure::batch`] for the caller to act on; the caller
    /// must then close the stream.
    pub fn push(&mut self, bytes: &[u8]) -> Result<StatusBatch, StatusFailure> {
        if let Some(e) = &self.failed {
            return Err(StatusFailure {
                error: e.clone(),
                batch: StatusBatch::default(),
            });
        }
        self.tlv.push(bytes);
        let mut batch = StatusBatch::default();
        while let Some(item) = self.tlv.next() {
            match item {
                Ok((ty, body)) => {
                    if !REPAIR_STATUS_TYPES.iter().any(|(v, _)| *v == ty) {
                        batch.malformed += 1;
                        continue;
                    }
                    match decode_body(ty, &body) {
                        Ok(r) => batch.records.push(r),
                        Err(_) => batch.malformed += 1,
                    }
                }
                Err(e) => {
                    let e = StatusError::from(e);
                    self.failed = Some(e.clone());
                    return Err(StatusFailure { error: e, batch });
                }
            }
        }
        Ok(batch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(r: &StatusRecord) -> Vec<u8> {
        let mut v = Vec::new();
        r.encode(&mut v);
        v
    }

    fn records(rd: &mut StatusReader, bytes: &[u8]) -> Vec<StatusRecord> {
        rd.push(bytes).expect("no framing error").records
    }

    #[test]
    fn repair_status_types_are_registered_and_distinct() {
        let mut seen = std::collections::HashSet::new();
        for (v, name) in REPAIR_STATUS_TYPES {
            assert_ne!(*v, 0, "{name}: 0x00 is invalid");
            assert!(seen.insert(*v), "{name}: {v:#04x} defined twice");
        }
        for i in 1..=REPAIR_STATUS_TYPES.len() as u8 {
            assert!(seen.contains(&i), "type {i:#04x} skipped");
        }
        // Every record the encoder can write is registered.
        let samples = [
            StatusRecord::Recovered(vec![1]),
            StatusRecord::ContentRejected(vec![(1, 0)]),
            StatusRecord::Declined {
                block_id: 1,
                reason: DeclineReason::Pruned,
                k: 1,
                missing: vec![1],
            },
        ];
        for s in &samples {
            let ty = enc(s)[0];
            assert!(seen.contains(&ty), "{s:?} writes unregistered {ty:#04x}");
        }
        for (v, name) in REPAIR_STATUS_TYPES {
            assert!(
                samples.iter().any(|s| enc(s)[0] == *v),
                "{name} has no record"
            );
        }
    }

    #[test]
    fn records_before_an_over_cap_len_come_back_with_the_error() {
        // A RECOVERED, then a header whose len is over the cap.
        let mut bytes = enc(&StatusRecord::Recovered(vec![7]));
        bytes.extend_from_slice(&[0x01, 0x00, 0x04]); // len 1024
        let mut rd = StatusReader::default();
        let Err(f) = rd.push(&bytes) else {
            panic!("an over-cap len must fail the stream");
        };
        assert_eq!(f.batch.records, vec![StatusRecord::Recovered(vec![7])]);
        // Sticky afterwards, with nothing left to deliver.
        let again = rd.push(&[]).unwrap_err();
        assert_eq!(again.error, f.error);
        assert!(again.batch.records.is_empty());
    }

    #[test]
    fn recovered_golden() {
        assert_eq!(
            enc(&StatusRecord::Recovered(vec![0x0403_0201])),
            [0x01, 4, 0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn content_rejected_golden() {
        assert_eq!(
            enc(&StatusRecord::ContentRejected(vec![(7, 2)])),
            [0x02, 5, 0, 7, 0, 0, 0, 2]
        );
    }

    #[test]
    fn declined_golden() {
        let d = StatusRecord::Declined {
            block_id: 0x0201,
            reason: DeclineReason::Pruned,
            k: 10,
            missing: vec![0b0000_0101, 0b0000_0010],
        };
        assert_eq!(enc(&d), [0x03, 6, 0, 1, 2, 1, 10, 0b101, 0b10]);
    }

    #[test]
    fn reader_handles_any_split() {
        let recs = vec![
            StatusRecord::Recovered(vec![1, 2, 3]),
            StatusRecord::Declined {
                block_id: 9,
                reason: DeclineReason::Evicted,
                k: 3,
                missing: vec![0b100],
            },
            StatusRecord::ContentRejected(vec![(5, 0), (6, 1)]),
        ];
        let mut stream = Vec::new();
        for r in &recs {
            r.encode(&mut stream);
        }
        for cut in 0..=stream.len() {
            let mut rd = StatusReader::default();
            let mut got = records(&mut rd, &stream[..cut]);
            got.extend(records(&mut rd, &stream[cut..]));
            assert_eq!(got, recs, "split at {cut}");
        }
    }

    #[test]
    fn unknown_type_and_bad_bodies_are_skipped_and_counted() {
        let mut ok = Vec::new();
        StatusRecord::Recovered(vec![1]).encode(&mut ok);
        let cases: &[(&str, &[u8])] = &[
            ("unknown type", &[0x13, 4, 0, 0, 0, 0, 0]),
            ("old recovered type 0x10", &[0x10, 4, 0, 0, 0, 0, 0]),
            ("empty recovered", &[0x01, 0, 0]),
            (
                "recovered len not a multiple of 4",
                &[0x01, 5, 0, 0, 0, 0, 0, 0],
            ),
            // k = 3 needs 1 bitmap byte; a set bit 3 is beyond k
            ("bit beyond k", &[0x03, 5, 0, 0, 0, 1, 3, 0b1000]),
            ("reason 9", &[0x03, 5, 0, 0, 0, 9, 3, 0]),
            ("len != 4 + ceil(k/8)", &[0x03, 6, 0, 0, 0, 1, 3, 0, 0]),
            ("k is zero", &[0x03, 5, 0, 0, 0, 1, 0, 0]),
        ];
        for (name, bad) in cases {
            let mut rd = StatusReader::default();
            let mut wire = bad.to_vec();
            wire.extend(&ok);
            let batch = rd.push(&wire).expect("a skip is not a framing error");
            assert_eq!(batch.malformed, 1, "{name}");
            assert_eq!(
                batch.records,
                [StatusRecord::Recovered(vec![1])],
                "{name}: the stream stays in step"
            );
        }
    }

    #[test]
    fn over_cap_len_is_sticky_failed() {
        let mut rd = StatusReader::default();
        let e = rd.push(&[0x01, 0x00, 0x04]).unwrap_err(); // len 1024
        assert!(matches!(
            e.error,
            StatusError::Framing(TlvError::OverCap { len: 1024, .. })
        ));
        let mut ok = Vec::new();
        StatusRecord::Recovered(vec![1]).encode(&mut ok);
        assert_eq!(rd.push(&ok), Err(e));
    }

    #[test]
    fn the_cap_itself_is_legal() {
        let mut rd = StatusReader::default();
        let mut wire = vec![0x01, 0xFC, 0x03]; // len 1020 = 255 ids
        wire.extend(std::iter::repeat_n(7u8, 1020));
        let batch = rd.push(&wire).unwrap();
        assert_eq!(batch.records.len(), 1);
    }

    #[test]
    fn declined_len_bound_is_a_skip_not_a_failure() {
        let mut rd = StatusReader::default();
        let mut wire = vec![0x03, 37, 0];
        wire.extend([0u8; 37]);
        let batch = rd.push(&wire).unwrap();
        assert_eq!(batch.malformed, 1);
        assert!(batch.records.is_empty());
    }
}
