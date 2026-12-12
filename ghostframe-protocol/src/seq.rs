// SPDX-License-Identifier: MIT OR Apache-2.0
//! The 31-bit `frame_seq` space: one definition of its width, successor and
//! order, for the server that produces the numbers and every client that
//! orders them.
//!
//! `frame_seq` names the frame in every TILE, H264_FRAGMENT and FRAME_DIMENSIONS
//! record. It lives in the low 31 bits and **wraps** `0x7FFF_FFFF -> 0`; a
//! record writes and reads it masked ([`FRAME_SEQ_MASK`]). Nothing may order
//! two numbers with a plain `<` (it inverts at the wrap).
//!
//! Ordering is RFC 1982 serial arithmetic with a half range of 2^30: `a` is
//! newer than `b` when it is 1 to 2^30 - 1 ahead. Two numbers 2^30 or more
//! apart (about 207 days at 60 fps) read the other way round, which is the
//! assumption the H.264 gate and the tile labels (`LABEL_EXPIRY` in the
//! client core) already make. A set of numbers that spans less than 2^30 has a serial
//! maximum, and [`cmp`] orders it; a first number seen on a connection can be
//! anywhere in the space (the server's counter is process-wide), so a
//! receiver must start from "nothing seen", never from 0.

use core::cmp::Ordering;

/// Mask of the frame number: the low 31 bits.
pub const FRAME_SEQ_MASK: u32 = 0x7FFF_FFFF;

/// Half of the 31-bit range: the largest forward distance that still reads
/// as "newer".
const HALF: u32 = 1 << 30;

/// The frame number after `seq`, in the 31-bit space (`0x7FFF_FFFF` -> 0).
/// The result never has bit 31 set, whatever `seq` held.
pub const fn next(seq: u32) -> u32 {
    seq.wrapping_add(1) & FRAME_SEQ_MASK
}

/// How far `a` is ahead of `b`, modulo 2^31 (`0` when equal). Both operands
/// are masked to 31 bits first.
pub const fn forward(a: u32, b: u32) -> u32 {
    (a & FRAME_SEQ_MASK).wrapping_sub(b & FRAME_SEQ_MASK) & FRAME_SEQ_MASK
}

/// Is `a` strictly newer than `b`? RFC 1982 on 31 bits: `a` is 1 to 2^30 - 1
/// ahead of `b`.
pub const fn is_newer(a: u32, b: u32) -> bool {
    let f = forward(a, b);
    f != 0 && f < HALF
}

/// Serial order, for `max_by` / `min_by` / sorting a set that spans less than
/// 2^30. `Equal` only when the two are equal modulo 2^31.
///
/// Two numbers exactly 2^30 apart each read as older than the other, so a
/// window must be narrower than that. Not a total order over the whole space (serial order is not transitive
/// across half-range distances); over a window it is, and that is all a
/// receiver or a cache ever holds.
pub fn cmp(a: u32, b: u32) -> Ordering {
    let f = forward(a, b);
    if f == 0 {
        Ordering::Equal
    } else if f < HALF {
        Ordering::Greater
    } else {
        Ordering::Less
    }
}

/// Is `s` more than `window` frames behind `latest`: older than
/// `latest - window`, in serial order? `false` for a `s` that is not behind
/// `latest` at all, and for one exactly `window` behind.
pub const fn older_than_window(s: u32, latest: u32, window: u32) -> bool {
    is_newer(latest, s) && forward(latest, s) > window
}

/// The generation after `g`, in the 16-bit space (`0xFFFF` -> 0).
pub const fn gen_forward(g: u16) -> u16 {
    g.wrapping_add(1)
}

/// Is generation `a` strictly newer than `b`? RFC 1982 serial arithmetic on
/// 16 bits: `a` is 1 to 2^15 - 1 ahead of `b`, so `0x0000` follows `0xFFFF`.
/// A generation 2^15 or more apart reads the other way round; the label
/// (`frame_seq`) orders anything that far apart.
pub const fn gen_is_newer(a: u16, b: u16) -> bool {
    let f = a.wrapping_sub(b);
    f != 0 && f < 0x8000
}

/// The serially newer of `a` and `b` (`a` when equal).
pub fn newer_of(a: u32, b: u32) -> u32 {
    if is_newer(b, a) { b } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Bit 31, which is not part of a frame number (Task 7 removes the mask).
    const TOP_BIT: u32 = 1 << 31;
    use proptest::prelude::*;

    #[test]
    fn gen_serial_arithmetic_wraps_at_16_bits() {
        assert_eq!(gen_forward(0), 1);
        assert_eq!(gen_forward(0xFFFF), 0);
        assert!(gen_is_newer(1, 0));
        assert!(gen_is_newer(0, 0xFFFF));
        assert!(gen_is_newer(2, 0xFFFF));
        assert!(!gen_is_newer(0xFFFF, 0));
        assert!(!gen_is_newer(0xFFFE, 0));
        assert!(!gen_is_newer(7, 7));
        assert!(gen_is_newer(0x7FFF, 0));
        assert!(!gen_is_newer(0x8000, 0));
        assert!(gen_is_newer(17, 0), "17 ahead is newer, not aliased to 1");
    }

    #[test]
    fn next_wraps_at_the_31_bit_boundary() {
        assert_eq!(next(0), 1);
        assert_eq!(next(0x7FFF_FFFE), 0x7FFF_FFFF);
        assert_eq!(next(0x7FFF_FFFF), 0, "wraps to 0, not to bit 31");
        // A value that already has bit 31 set is brought back into the space.
        assert_eq!(next(u32::MAX), 0);
        assert_eq!(next(TOP_BIT), 1);
    }

    #[test]
    fn is_newer_across_the_wrap() {
        assert!(is_newer(0, 0x7FFF_FFFF));
        assert!(is_newer(1, 0x7FFF_FFFE));
        assert!(!is_newer(0x7FFF_FFFF, 0));
        assert!(!is_newer(5, 5));
        // The half range: 2^30 ahead reads as older, 2^30 - 1 as newer.
        assert!(is_newer(HALF - 1, 0));
        assert!(!is_newer(HALF, 0));
        // Bit 31 is not part of the number.
        assert!(is_newer(TOP_BIT | 3, 2));
    }

    #[test]
    fn cmp_orders_a_wrapping_window() {
        let window = [0x7FFF_FFFD, 0x7FFF_FFFE, 0x7FFF_FFFF, 0, 1, 2];
        for (i, &a) in window.iter().enumerate() {
            for (j, &b) in window.iter().enumerate() {
                assert_eq!(cmp(a, b), i.cmp(&j), "{a:#x} vs {b:#x}");
            }
        }
        assert_eq!(window.iter().copied().max_by(|a, b| cmp(*a, *b)), Some(2));
        assert_eq!(newer_of(0x7FFF_FFFF, 1), 1);
        assert_eq!(newer_of(1, 0x7FFF_FFFF), 1);
    }

    #[test]
    fn older_than_window_across_the_wrap() {
        // latest = 1 (just past the wrap): 0x7FFF_FFFE is 3 behind.
        assert!(older_than_window(0x7FFF_FFFE, 1, 2));
        assert!(!older_than_window(0x7FFF_FFFF, 1, 2), "exactly 2 behind");
        assert!(!older_than_window(0, 1, 2));
        assert!(!older_than_window(1, 1, 2));
        assert!(!older_than_window(2, 1, 2), "ahead of latest");
        // A first-seen number far above 2^30 is not "older" than a 0.
        assert!(!older_than_window(0x5000_0000, 0x5000_0001, 2));
    }

    proptest! {
        /// `is_newer` against an integer reference model: `a = b + delta`
        /// with `|delta| < 2^30` is newer exactly when `delta > 0`.
        #[test]
        fn is_newer_matches_the_reference_model(
            base in 0u32..=FRAME_SEQ_MASK,
            delta in -((1i64 << 30) - 1)..(1i64 << 30),
            flag_a in any::<bool>(),
            flag_b in any::<bool>(),
        ) {
            let a_masked = (i64::from(base) + delta).rem_euclid(1i64 << 31) as u32;
            let a = a_masked | if flag_a { TOP_BIT } else { 0 };
            let b = base | if flag_b { TOP_BIT } else { 0 };
            prop_assert_eq!(is_newer(a, b), delta > 0);
            prop_assert_eq!(is_newer(b, a), delta < 0);
            prop_assert_eq!(cmp(a, b), 0i64.cmp(&-delta));
        }

        #[test]
        fn is_newer_is_antisymmetric(a in any::<u32>(), b in any::<u32>()) {
            prop_assert!(!(is_newer(a, b) && is_newer(b, a)));
        }

        #[test]
        fn next_never_sets_the_tile_flag(x in any::<u32>()) {
            prop_assert_eq!(next(x) & TOP_BIT, 0);
            prop_assert_eq!(next(x), ((x & FRAME_SEQ_MASK) + 1) & FRAME_SEQ_MASK);
        }
    }
}
