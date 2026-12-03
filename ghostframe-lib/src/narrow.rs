// SPDX-License-Identifier: AGPL-3.0-or-later
//! Narrowing conversions that say what happens when the value does not fit.
//!
//! A bare `as` between integer widths truncates silently. In the tile path
//! that is how column 256 became column 0 (review 2026-11-25, LD-5), so the
//! modules that carry tile coordinates and wire counts warn on
//! `clippy::cast_possible_truncation` and convert through these instead. Each
//! one **saturates** at the target's maximum: an out-of-range value reads as
//! "the largest representable" rather than as a small, plausible, wrong one.

use std::time::Duration;

/// Microseconds in `d`, saturating at `u64::MAX` (about 584 000 years).
pub(crate) fn us(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Nanoseconds in `d`, saturating at `u64::MAX` (about 584 years).
pub(crate) fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Milliseconds in `d`, saturating at `u64::MAX`.
pub(crate) fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Microseconds in `d` as a signed value, saturating at `i64::MAX`.
pub(crate) fn us_i64(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// `n` as a `u8`, saturating at 255.
pub(crate) fn u8_sat(n: usize) -> u8 {
    u8::try_from(n).unwrap_or(u8::MAX)
}

/// `n` as a `u16`, saturating at 65535.
pub(crate) fn u16_sat(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

/// `n` as a `u32`, saturating at `u32::MAX`.
pub(crate) fn u32_sat(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// `x` as a `u32`. Rust's float-to-integer `as` saturates and maps NaN to 0;
/// this names that.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "float-to-integer `as` saturates (and NaN is 0); that is the contract of this function"
)]
pub(crate) fn f64_u32(x: f64) -> u32 {
    x as u32
}

/// `x` as a `u64`, saturating (NaN is 0).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "float-to-integer `as` saturates (and NaN is 0); that is the contract of this function"
)]
pub(crate) fn f64_u64(x: f64) -> u64 {
    x as u64
}

/// `x` as a `usize`, saturating (NaN is 0).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "float-to-integer `as` saturates (and NaN is 0); that is the contract of this function"
)]
pub(crate) fn f32_usize(x: f32) -> usize {
    x as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_saturate_instead_of_wrapping() {
        assert_eq!(u8_sat(255), 255);
        assert_eq!(u8_sat(256), 255, "256 must not become 0");
        assert_eq!(u16_sat(65_536), 65_535);
        assert_eq!(u32_sat(usize::MAX), u32::MAX);
        assert_eq!(u32_sat(7), 7);
    }

    #[test]
    fn durations_convert_and_saturate() {
        let d = Duration::from_millis(1_500);
        assert_eq!(
            (us(d), ns(d), ms(d), us_i64(d)),
            (1_500_000, 1_500_000_000, 1_500, 1_500_000)
        );
        assert_eq!(us(Duration::MAX), u64::MAX);
        assert_eq!(ns(Duration::MAX), u64::MAX);
        assert_eq!(ms(Duration::MAX), u64::MAX);
        assert_eq!(us_i64(Duration::MAX), i64::MAX);
    }

    #[test]
    fn floats_saturate_and_nan_is_zero() {
        assert_eq!(f64_u32(1e20), u32::MAX);
        assert_eq!(f64_u32(-3.0), 0);
        assert_eq!(f64_u32(f64::NAN), 0);
        assert_eq!(f64_u64(12.7), 12);
        assert_eq!(f32_usize(-1.0), 0);
    }
}
