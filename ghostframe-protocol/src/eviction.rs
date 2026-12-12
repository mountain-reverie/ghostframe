// SPDX-License-Identifier: MIT OR Apache-2.0
//! The server telling a client it has been displaced.
//!
//! Carried as an EVICTION record (kind 0x05, two bytes: the kind and the
//! reason, `record.rs`).
//!
//! **This is best-effort.** Datagrams are lossy and the session closes
//! shortly after, so a client may never see it and will fall back to a
//! generic disconnect. That is degraded, not broken.

use crate::record::RECORD_KIND_EVICTION;

/// Why the server closed this session.
///
/// Not `#[repr(u8)]`: `Unknown` carries the raw byte, so there is no single
/// integer cast that represents every variant. Use `to_byte`/`from_byte`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictionReason {
    /// Another client connected. This server serves one client at a time.
    DisplacedByNewSession,
    /// A code this build does not know. Carried verbatim so the log line
    /// names the actual byte -- the client disconnects either way, but the
    /// operator debugging a version skew needs the number, not "unknown".
    Unknown(u8),
}

impl EvictionReason {
    pub fn to_byte(self) -> u8 {
        match self {
            Self::DisplacedByNewSession => 1,
            Self::Unknown(b) => b,
        }
    }

    pub fn from_byte(b: u8) -> Self {
        match b {
            1 => Self::DisplacedByNewSession,
            // Named, not `_`: this repo lost three months to a load-bearing
            // catch-all arm once (see `feedback_load_bearing_catch_all.md`).
            // `other` reads as a deliberate decision, not an oversight.
            other => Self::Unknown(other),
        }
    }
}

/// Build an EVICTION record (two bytes), without the `len` prefix.
pub fn build_eviction_record(reason: EvictionReason) -> Vec<u8> {
    vec![RECORD_KIND_EVICTION, reason.to_byte()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Record, parse_record};

    fn parse(rec: &[u8]) -> Option<EvictionReason> {
        match parse_record(rec) {
            Ok(Record::Eviction { reason }) => Some(reason),
            _ => None,
        }
    }

    #[test]
    fn round_trips_the_reason() {
        let rec = build_eviction_record(EvictionReason::DisplacedByNewSession);
        assert_eq!(rec.len(), 2);
        assert_eq!(parse(&rec), Some(EvictionReason::DisplacedByNewSession));
    }

    #[test]
    fn an_unknown_reason_code_parses_as_unknown_rather_than_none() {
        // A future server may add reasons this client predates. Treating an
        // unknown code as "not an eviction" would leave the client connected
        // to a server that has already dropped it; treating it as Unknown
        // still disconnects, just without a specific message. The byte is
        // carried, not discarded, so a log line can name it.
        let mut rec = build_eviction_record(EvictionReason::DisplacedByNewSession);
        rec[1] = 0xEE;
        assert_eq!(parse(&rec), Some(EvictionReason::Unknown(0xEE)));
    }

    #[test]
    fn every_known_reason_round_trips() {
        // Exhaustive on purpose. `from_byte` matches a u8, so
        // clippy::wildcard_enum_match_arm (lib.rs) cannot see a missing arm --
        // this match is the only compile-time guard. Adding a variant breaks
        // this match; adding it to the list below then fails the round trip
        // until `from_byte` learns it.
        for reason in [
            EvictionReason::DisplacedByNewSession,
            EvictionReason::Unknown(0xEE),
        ] {
            match reason {
                EvictionReason::DisplacedByNewSession | EvictionReason::Unknown(_) => {}
            }
            assert_eq!(parse(&build_eviction_record(reason)), Some(reason));
        }
    }

    #[test]
    fn a_tile_record_is_not_an_eviction() {
        use crate::protocol::Codec;
        use crate::record::TileRecord;
        // Routing is by the kind byte: an ordinary tile must not be mistaken
        // for an eviction, or a busy screen would disconnect the client.
        let rec = TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass: 0,
            frame_seq: 7,
            tile_x: 3,
            tile_y: 4,
            generation: 0,
            payload: &[0u8; 4],
        }
        .encode();
        assert_eq!(parse(&rec), None);
    }

    #[test]
    fn a_record_with_no_reason_byte_is_malformed() {
        assert_eq!(parse(&[RECORD_KIND_EVICTION]), None);
    }
}
