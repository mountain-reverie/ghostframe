// SPDX-License-Identifier: AGPL-3.0-or-later
//! Token-bucket bandwidth cap for tests + bench scenarios.
//!
//! `GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP` sets bytes-per-second; absent or zero
//! = no cap. Parsing lives in `crate::config::TransportConfig` (see its
//! `outbound_bandwidth_cap_bps` field) — this type only carries the rate.

use std::time::Instant;

#[derive(Debug)]
pub(crate) struct BandwidthCap {
    bytes_per_sec: u64,
    tokens_bytes: f64,
    last_refill: Instant,
}

impl BandwidthCap {
    /// A full bucket as of `now`, the caller's clock (the bridge's `now_std()`).
    pub(crate) fn new(bytes_per_sec: u64, now: Instant) -> Self {
        Self {
            bytes_per_sec,
            tokens_bytes: bytes_per_sec as f64,
            last_refill: now,
        }
    }

    /// True iff `bytes` worth of tokens were consumed. False = drop / defer.
    /// Refills tokens at `bytes_per_sec` * the time from the last call to
    /// `now`, which is the caller's clock: under a paused tokio clock a wall
    /// clock here would refill at the wrong rate.
    pub(crate) fn try_consume(&mut self, bytes: usize, now: Instant) -> bool {
        let elapsed_s = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = now;
        self.tokens_bytes = (self.tokens_bytes + elapsed_s * self.bytes_per_sec as f64)
            .min(self.bytes_per_sec as f64);
        if self.tokens_bytes >= bytes as f64 {
            self.tokens_bytes -= bytes as f64;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The clock is the caller's: 10_000 bytes/s, the whole bucket taken, and
    /// 600 ms of the caller's clock later about 6_000 tokens are back. No
    /// sleeping: a wall clock inside the cap would see no time pass.
    #[test]
    fn consumes_until_empty_then_refills_on_the_callers_clock() {
        let t0 = Instant::now();
        let mut cap = BandwidthCap::new(10_000, t0);
        assert!(cap.try_consume(10_000, t0));
        assert!(!cap.try_consume(10_000, t0), "empty");
        let t1 = t0 + Duration::from_millis(600);
        assert!(!cap.try_consume(7_000, t1), "only about 6_000 are back");
        assert!(cap.try_consume(5_000, t1));
        // Five seconds later the bucket is full again, and capped there.
        let t2 = t1 + Duration::from_secs(5);
        assert!(cap.try_consume(10_000, t2));
        assert!(!cap.try_consume(1, t2));
    }

    /// A `now` before the last refill (a caller whose clock stepped back)
    /// refills nothing and does not panic.
    #[test]
    fn a_clock_that_steps_back_refills_nothing() {
        let t0 = Instant::now() + Duration::from_secs(10);
        let mut cap = BandwidthCap::new(1_000, t0);
        assert!(cap.try_consume(1_000, t0));
        assert!(!cap.try_consume(1, t0 - Duration::from_secs(5)));
    }

    // Env-var parsing (`GHOSTFRAME_OUTBOUND_BANDWIDTH_CAP`) moved to
    // `crate::config::TransportConfig::from_lookup`; its tests live there.
    #[test]
    fn new_stores_the_configured_rate() {
        let cap = BandwidthCap::new(1_250_000, Instant::now());
        assert_eq!(cap.bytes_per_sec, 1_250_000);
        assert_eq!(cap.tokens_bytes, 1_250_000.0, "bucket starts full");
    }
}
