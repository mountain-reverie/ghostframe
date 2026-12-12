// SPDX-License-Identifier: AGPL-3.0-or-later
//! Reconstructs a monotonic microsecond timeline from the u32 microsecond
//! timestamps carried on the wire.
//!
//! The ACK's `arrival_us` is the client's monotonic clock truncated to 32 bits,
//! so it wraps every 71.6 minutes. A delay-gradient controller cannot take a
//! wrap: it reads as a 71-minute backward jump and poisons the gradient signal.
//! Each sample is read as a signed step (serial arithmetic) from the previous
//! one, which is right while consecutive samples are less than about 35 minutes
//! apart.

/// Per-series unwrapper. One instance per timestamp series: the emit series
/// and the arrival series come from different clocks and must NOT share one.
/// State is kept unclamped (may be negative) so that a backward step near the
/// anchor does not corrupt subsequent deltas; only the returned value is floored
/// at zero.
#[derive(Debug, Default)]
pub(crate) struct UsTimeline {
    last: Option<i64>,
}

impl UsTimeline {
    /// Map the next u32 sample onto the monotonic timeline, in microseconds.
    pub(crate) fn unwrap_us(&mut self, us: u32) -> u64 {
        let Some(last) = self.last else {
            // Anchor on the first value so early timestamps stay small and
            // readable in logs.
            self.last = Some(i64::from(us));
            return u64::from(us);
        };
        let step = i64::from(us.wrapping_sub(last as u32) as i32);
        let candidate = last + step;
        self.last = Some(candidate);
        candidate.max(0) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::UsTimeline;

    #[test]
    fn first_sample_anchors_without_jumping() {
        let mut t = UsTimeline::default();
        assert_eq!(t.unwrap_us(5_000_000), 5_000_000);
    }

    #[test]
    fn steps_keep_their_microseconds() {
        let mut t = UsTimeline::default();
        let a = t.unwrap_us(1_000_000);
        let b = t.unwrap_us(1_002_500);
        assert_eq!(b - a, 2_500);
    }

    #[test]
    fn carries_across_the_u32_wrap() {
        let mut t = UsTimeline::default();
        let a = t.unwrap_us(u32::MAX - 500);
        let b = t.unwrap_us(1_500); // 2_001 us later
        assert_eq!(b - a, 2_001);
        let c = t.unwrap_us(3_500);
        assert_eq!(c - b, 2_000);
    }

    #[test]
    fn small_backward_step_stays_backward_not_wrapped() {
        // Reordered ACK: 50 ms earlier must read as 50 ms earlier, not as
        // one wrap period later.
        let mut t = UsTimeline::default();
        assert_eq!(t.unwrap_us(10_000_000), 10_000_000);
        assert_eq!(t.unwrap_us(9_950_000), 9_950_000);
    }

    #[test]
    fn many_consecutive_wraps_stay_monotonic() {
        let mut t = UsTimeline::default();
        let mut expected: u64 = 0;
        let first = t.unwrap_us(0);
        assert_eq!(first, 0);
        for step in 1..20_000u64 {
            expected = step * 500_000; // 20 000 steps: crosses the wrap twice
            assert_eq!(t.unwrap_us(expected as u32), expected, "step {step}");
        }
        assert!(expected > 2 * (1 << 32));
    }

    /// The zero floor applies to the returned value only; the timeline must
    /// remember the true (possibly negative) position.
    #[test]
    fn the_zero_floor_does_not_corrupt_stored_state() {
        let mut t = UsTimeline::default();
        assert_eq!(t.unwrap_us(100_000), 100_000);
        // 136 ms before the anchor: floors to 0 on the way out.
        assert_eq!(t.unwrap_us(100_000u32.wrapping_sub(136_000)), 0);
        // 100 ms later it is 64 ms past the anchor, which is only so if the
        // true position (-36 ms) was remembered: had the floored 0 been
        // stored, this would read 100 ms.
        assert_eq!(t.unwrap_us(100_000u32.wrapping_sub(36_000)), 64_000);
    }
}
