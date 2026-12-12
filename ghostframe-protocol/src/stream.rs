// SPDX-License-Identifier: MIT OR Apache-2.0
//! The framing every client-to-server stream shares.
//!
//! A client opens a bidirectional stream and writes one **stream kind** byte
//! ([`STREAM_KIND_FEEDBACK`] or [`STREAM_KIND_REPAIR_STATUS`]). What follows is
//! a sequence of `[type u8][len u16 LE][body]`, read by [`TlvReader`] and
//! written by [`write_tlv`]. The reader skips nothing itself: it hands back
//! every `(type, body)` and leaves "unknown type" and "malformed body" to the
//! caller, which skips them by `len` and counts them. The one thing it fails on
//! is a `len` over its cap, because from there the next header cannot be found.
//!
//! The server's return half of the feedback stream (stats frames) has its own
//! reader, [`crate::stats::ServerFrameReader`], with a larger cap and no
//! stream-kind byte.

/// First byte of the feedback stream.
pub const STREAM_KIND_FEEDBACK: u8 = 0x01;
/// First byte of the repair-status stream.
pub const STREAM_KIND_REPAIR_STATUS: u8 = 0x02;

/// What a client-opened stream carries, named by its first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    /// HELLO, INPUT, DECODE_ERROR, ... ([`crate::feedback_stream`]).
    Feedback,
    /// RECOVERED, CONTENT_REJECTED, DECLINED ([`crate::fec::repair_status`]).
    RepairStatus,
}

impl StreamKind {
    /// The kind a first byte names, `None` for a byte this build does not
    /// know (the stream is then closed and counted, never parsed).
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            STREAM_KIND_FEEDBACK => Some(Self::Feedback),
            STREAM_KIND_REPAIR_STATUS => Some(Self::RepairStatus),
            _ => None,
        }
    }

    /// The byte that opens a stream of this kind.
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Feedback => STREAM_KIND_FEEDBACK,
            Self::RepairStatus => STREAM_KIND_REPAIR_STATUS,
        }
    }
}

/// Largest `len` on a client-to-server stream.
pub const CLIENT_STREAM_CAP: u16 = 1020;

/// Bytes in a TLV header: type and length.
pub const TLV_HEADER_LEN: usize = 3;

/// Append `[ty][body.len() u16 LE][body]` to `out`. Panics if the body does not
/// fit a `u16`.
pub fn write_tlv(out: &mut Vec<u8>, ty: u8, body: &[u8]) {
    let len = u16::try_from(body.len()).expect("TLV body over 65535 bytes");
    out.push(ty);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(body);
}

/// A framing violation: the stream cannot be read past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TlvError {
    /// A header announced a `len` over the reader's cap.
    #[error("TLV type 0x{ty:02x} announces len {len} over the cap {cap}")]
    OverCap { ty: u8, len: u16, cap: u16 },
}

/// Reassembles `[type][len u16 LE][body]` from the chunks a stream delivers.
#[derive(Debug)]
pub struct TlvReader {
    cap: u16,
    buf: Vec<u8>,
    off: usize,
    failed: bool,
}

impl TlvReader {
    /// A reader that fails on any `len` above `cap`.
    pub fn new(cap: u16) -> Self {
        Self {
            cap,
            buf: Vec::new(),
            off: 0,
            failed: false,
        }
    }

    /// A reader with the client-to-server cap, [`CLIENT_STREAM_CAP`].
    pub fn client() -> Self {
        Self::new(CLIENT_STREAM_CAP)
    }

    /// Append a chunk. Ignored once the reader has failed.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.failed {
            return;
        }
        if self.off > 0 {
            self.buf.drain(..self.off);
            self.off = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete `(type, body)`. `None` when the buffer ends inside a
    /// message (push more), and for good after an error. `Some(Err(OverCap))`
    /// is returned once: the reader is then failed and its buffer dropped.
    #[allow(
        clippy::should_implement_trait,
        reason = "not an Iterator: None means 'push more', and it resumes after a push"
    )]
    pub fn next(&mut self) -> Option<Result<(u8, Vec<u8>), TlvError>> {
        if self.failed {
            return None;
        }
        let data = &self.buf[self.off..];
        if data.len() < TLV_HEADER_LEN {
            return None;
        }
        let ty = data[0];
        let len = u16::from_le_bytes([data[1], data[2]]);
        if len > self.cap {
            self.failed = true;
            self.buf = Vec::new();
            self.off = 0;
            return Some(Err(TlvError::OverCap {
                ty,
                len,
                cap: self.cap,
            }));
        }
        let total = TLV_HEADER_LEN + usize::from(len);
        if data.len() < total {
            return None;
        }
        let body = data[TLV_HEADER_LEN..total].to_vec();
        self.off += total;
        Some(Ok((ty, body)))
    }

    /// The type byte of the next unread message, if any byte is unread.
    pub fn peek_type(&self) -> Option<u8> {
        if self.failed {
            return None;
        }
        self.buf.get(self.off).copied()
    }

    /// Unread bytes held back.
    pub fn pending_len(&self) -> usize {
        self.buf.len() - self.off
    }

    /// Drop every unread byte (the reader stays usable).
    pub fn discard(&mut self) {
        self.buf.clear();
        self.off = 0;
    }

    /// `true` after an over-cap `len`.
    pub fn is_failed(&self) -> bool {
        self.failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;

    #[test]
    fn stream_kind_names_exactly_the_two_registered_bytes() {
        for b in 0..=u8::MAX {
            match StreamKind::from_u8(b) {
                Some(k) => assert_eq!(k.as_u8(), b),
                None => assert!(b != STREAM_KIND_FEEDBACK && b != STREAM_KIND_REPAIR_STATUS),
            }
        }
        assert_eq!(StreamKind::from_u8(0x01), Some(StreamKind::Feedback));
        assert_eq!(StreamKind::from_u8(0x02), Some(StreamKind::RepairStatus));
        assert_eq!(StreamKind::from_u8(0xF5), None);
    }

    fn drain(r: &mut TlvReader) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(m) = r.next() {
            out.push(m.expect("no framing error"));
        }
        out
    }

    proptest! {
        #[test]
        fn tlv_reader_is_split_invariant(
            msgs in proptest::collection::vec(
                (1u8..=255, proptest::collection::vec(any::<u8>(), 0..64)), 0..12),
            cuts in proptest::collection::vec(0usize..400, 0..8),
        ) {
            let mut wire = Vec::new();
            for (ty, body) in &msgs {
                write_tlv(&mut wire, *ty, body);
            }
            let mut points: Vec<usize> = cuts.into_iter().map(|c| c % (wire.len() + 1)).collect();
            points.push(0);
            points.push(wire.len());
            points.sort_unstable();
            let mut r = TlvReader::client();
            let mut got = Vec::new();
            for w in points.windows(2) {
                r.push(&wire[w[0]..w[1]]);
                got.extend(drain(&mut r));
            }
            prop_assert_eq!(got, msgs);
            prop_assert_eq!(r.pending_len(), 0);
        }
    }

    #[test]
    fn over_cap_fails_for_good() {
        let mut r = TlvReader::new(1020);
        r.push(&[0x03, 0xFD, 0x03]); // len 1021
        assert_eq!(
            r.next(),
            Some(Err(TlvError::OverCap {
                ty: 0x03,
                len: 1021,
                cap: 1020
            }))
        );
        assert!(r.is_failed());
        assert_eq!(r.next(), None);
        r.push(&[0x01, 0x01, 0x00, 0x00]);
        assert_eq!(r.next(), None, "a failed reader reads nothing more");
        // The cap itself is legal.
        let mut ok = TlvReader::new(1020);
        let mut wire = Vec::new();
        write_tlv(&mut wire, 0x03, &[7; 1020]);
        ok.push(&wire);
        assert_eq!(ok.next(), Some(Ok((0x03, vec![7; 1020]))));
    }

    #[test]
    fn header_split_across_pushes_waits() {
        let mut r = TlvReader::client();
        r.push(&[0x05]);
        assert_eq!(r.next(), None);
        r.push(&[0x02]);
        assert_eq!(r.next(), None);
        r.push(&[0x00, 0xAA]);
        assert_eq!(r.next(), None);
        r.push(&[0xBB]);
        assert_eq!(r.next(), Some(Ok((0x05, vec![0xAA, 0xBB]))));
    }
}
