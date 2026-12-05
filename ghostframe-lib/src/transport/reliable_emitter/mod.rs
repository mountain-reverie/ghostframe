// SPDX-License-Identifier: AGPL-3.0-or-later
//! Reliable Tile Emitter — see docs/superpowers/specs/2026-06-17-reliable-tile-emitter-design.md

pub(crate) mod cache;
pub(crate) mod emission_queue;
pub(crate) mod emitter;
pub(crate) mod h264;
pub(crate) mod pto;
pub(crate) mod traits;
pub(crate) mod wire_seq;

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod pto_sim;
#[cfg(test)]
mod sim;

#[cfg(test)]
mod proptest_invariants;

pub use emitter::ReliableTileEmitter;
pub(crate) use emitter::{RetxCause, RetxRequest};

/// Logical identity of a tile-pass — the unit ACKed, NACKed, resent, and
/// cancelled by bump_generation. Matches M3.3d's ACK key bit-for-bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EmitKey {
    pub frame_seq: u32,
    pub tile_x: u8,
    pub tile_y: u8,
    pub pass_idx: u8,
}

impl EmitKey {
    pub fn new(frame_seq: u32, tile_x: u8, tile_y: u8, pass_idx: u8) -> Self {
        Self {
            frame_seq,
            tile_x,
            tile_y,
            pass_idx,
        }
    }
}

/// What a transmission carries, so an acknowledgement or a loss verdict can be
/// mapped back to the thing the sender owes: a tile pass, or one fragment of an
/// H.264 access unit. The two never share a key; code that only understands one
/// matches on the variant rather than inventing a sentinel for the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Content {
    /// One pass of one tile (a pass is one datagram).
    Tile(EmitKey),
    /// Fragment `frag_idx` of the H.264 frame `frame_seq`.
    H264Frag { frame_seq: u32, frag_idx: u16 },
    /// A datagram of probe padding, named by its own `wire_seq`. It owes the
    /// client nothing and is never sent again; its transmission is
    /// acknowledged or judged like any other.
    Pad(u32),
}

impl Content {
    /// The tile pass this is, if it is one.
    pub fn tile(self) -> Option<EmitKey> {
        match self {
            Content::Tile(k) => Some(k),
            Content::H264Frag { .. } | Content::Pad(_) => None,
        }
    }
}

impl From<EmitKey> for Content {
    fn from(k: EmitKey) -> Self {
        Content::Tile(k)
    }
}

// ---- Knob constants (spec §9) ----
// Historical sizing of the retransmit cache, kept only as the scale the cache
// tests exercise. The cache no longer has a capacity: an LRU bound of 8 K
// evicted ~16 K entries of a first-paint burst at 48 % wire loss and left
// half of it with no retransmit coverage, it was raised to 32 K, and the LRU
// was then deleted because it never evicted. A first-paint burst at 1080p is
// ~2040 tiles x 14 cdf53 passes ~= 28 K tile-passes (~500 B each, ~16 MB).
#[cfg(test)]
pub(crate) const CACHE_CAPACITY: usize = 32768;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn knob_invariants() {
        const {
            assert!(CACHE_CAPACITY.is_power_of_two() || CACHE_CAPACITY >= 1024);
        }
    }

    #[test]
    fn emit_key_hashable_and_ordered() {
        use std::collections::HashMap;
        let mut m = HashMap::new();
        let k1 = EmitKey {
            frame_seq: 1,
            tile_x: 2,
            tile_y: 3,
            pass_idx: 4,
        };
        let k2 = EmitKey {
            frame_seq: 1,
            tile_x: 2,
            tile_y: 3,
            pass_idx: 4,
        };
        let k3 = EmitKey {
            frame_seq: 1,
            tile_x: 2,
            tile_y: 3,
            pass_idx: 5,
        };
        m.insert(k1, "a");
        assert_eq!(m.get(&k2), Some(&"a"));
        assert!(!m.contains_key(&k3));
    }
}
