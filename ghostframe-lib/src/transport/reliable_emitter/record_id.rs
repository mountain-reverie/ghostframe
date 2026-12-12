// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server-internal record identity.
//!
//! Every record the emitter builds (a tile pass, an H.264 fragment, a pad, and
//! each retransmission of one) gets a fresh [`RecordId`]. It names the record
//! in the emitter's caches (`latest_ws`, the judged id of a verdict), in the
//! emission queue, in the parked per-record meta and inside a ledger
//! transmission's `records`. It is never written into the record's bytes: the
//! client acknowledges bundles (`bundle_seq`) and rejects `(bundle_seq,
//! record_idx)`, and the ledger maps both back to the ids
//! ([`TransmissionLedger::record_for`](crate::transport::transmission_ledger::TransmissionLedger::record_for)).

/// A record's server-internal id: unique per transmission of a record,
/// retransmissions included, and local to one session's emitter.
pub(crate) type RecordId = u32;

/// Per-session monotonic [`RecordId`] counter.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RecordIdAllocator {
    next: RecordId,
}

impl RecordIdAllocator {
    pub(crate) fn new() -> Self {
        Self { next: 0 }
    }
    pub(crate) fn peek(&self) -> RecordId {
        self.next
    }
    /// The next id. Wraps at `u32::MAX`; nothing outside the server sees it,
    /// so no value is reserved.
    pub(crate) fn allocate(&mut self) -> RecordId {
        let v = self.next;
        self.next = self.next.wrapping_add(1);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_monotonically_from_zero() {
        let mut a = RecordIdAllocator::new();
        assert_eq!(a.allocate(), 0);
        assert_eq!(a.allocate(), 1);
        assert_eq!(a.allocate(), 2);
    }

    #[test]
    fn peek_does_not_advance() {
        let mut a = RecordIdAllocator::new();
        let _ = a.allocate();
        assert_eq!(a.peek(), 1);
        assert_eq!(a.peek(), 1);
        assert_eq!(a.allocate(), 1);
    }

    #[test]
    fn wraps_at_u32_max() {
        let mut a = RecordIdAllocator { next: u32::MAX };
        assert_eq!(a.allocate(), u32::MAX);
        assert_eq!(a.allocate(), 0);
        assert_eq!(a.allocate(), 1);
    }
}
