// SPDX-License-Identifier: AGPL-3.0-or-later
//! Path suspension, judged on the server from ACK arrivals.
//!
//! The client used to judge this itself and report it in FEEDBACK's
//! `suspension_detected`. The rule is the same one, moved to where both halves
//! of the comparison already are: the bundle's real departure time
//! (`DepartureTracker`, not the ledger's seal time, so a bundle held in
//! `pending_bundles` is not read as a network stall) and the client's arrival
//! stamp for it from ACK v4.
//!
//! A stall is an arrival gap between two consecutive acknowledged bundles that
//! exceeds their departure gap by more than [`SUSPENSION_GAP_US`]: the network
//! sat on a bundle the sender had already let go of, the WiFi-suspension
//! signature (a hole followed by a burst). Comparing arrival gaps alone is the
//! bug this replaced: a sender with nothing to say is quiet, so the first
//! bundle after a 9.4 s idle screen read as "arrived after a suspension" and
//! forced H.264 with hysteresis bypassed, which then could not leave.
//!
//! Every acknowledged bundle counts (tile, H.264, padding), not only tiles:
//! the departure-gap comparison is what keeps the rule robust to a quiet
//! sender, in any mode. ACK v4 never acknowledges a bundle rebuilt from FEC
//! parity, so there is no rebuilt-bundle exclusion to make. A bundle that
//! departed before the baseline was overtaken by newer traffic and says
//! nothing about the path.
//!
//! The flag stays raised for [`SUSPENSION_HOLD_US`] after the last detection
//! (it replaces the client's two 100 ms FEEDBACK windows).

/// An arrival gap this much longer than the departure gap is a stall. Same
/// value as the client's `SUSPENSION_GAP_US` in `loss_tracker.rs`, which is
/// deleted with FEEDBACK.
pub(crate) const SUSPENSION_GAP_US: u64 = 100_000;

/// How long the flag stays raised after the last detection.
pub(crate) const SUSPENSION_HOLD_US: u64 = 200_000;

/// Judges suspension from `(departure, arrival)` pairs of acknowledged bundles.
#[derive(Debug, Default)]
pub(crate) struct SuspensionDetector {
    /// Departure (emitter clock, us) and client arrival (client clock, us,
    /// wrapping at 2^32) of the last timed bundle.
    baseline: Option<(u64, u32)>,
    /// `now_us` of the last detection.
    last_detected_us: Option<u64>,
}

impl SuspensionDetector {
    /// Note one live-acknowledged bundle. `departure_us` is its real departure
    /// on the emitter clock, `arrival_client_us` the client's arrival stamp
    /// (wrapping at 2^32 us), `now_us` the server clock the hold runs on.
    pub(crate) fn on_acked_bundle(
        &mut self,
        departure_us: u64,
        arrival_client_us: u32,
        now_us: u64,
    ) {
        let Some((prev_departure, prev_arrival)) = self.baseline else {
            self.baseline = Some((departure_us, arrival_client_us));
            return;
        };
        // Overtaken by newer traffic: its lateness is its own, not the path's.
        let Some(send_gap) = departure_us.checked_sub(prev_departure) else {
            return;
        };
        // Signed, so the wrap at 2^32 us (71.6 min) reads as a small forward
        // step rather than a huge backward one. A negative gap is an entry
        // listed out of arrival order: no stall.
        let arrival_gap = arrival_client_us.wrapping_sub(prev_arrival) as i32;
        if arrival_gap > 0 && arrival_gap as u64 > send_gap.saturating_add(SUSPENSION_GAP_US) {
            self.last_detected_us = Some(now_us);
        }
        self.baseline = Some((departure_us, arrival_client_us));
    }

    /// True while a detection is at most [`SUSPENSION_HOLD_US`] old.
    pub(crate) fn is_suspended(&self, now_us: u64) -> bool {
        self.last_detected_us
            .is_some_and(|t| now_us.saturating_sub(t) <= SUSPENSION_HOLD_US)
    }
}

/// Turns ACK v4's 16-bit millisecond arrival stamp into a u32 microsecond one
/// that wraps at 2^32, not at 65.536 s. Each stamp is read as a signed step
/// (within +-32 s) from the previous one. Goes away when the wire field is
/// widened to u32 us.
#[derive(Debug, Default)]
pub(crate) struct ArrivalUnwrap {
    last: Option<(u16, u32)>,
}

impl ArrivalUnwrap {
    pub(crate) fn unwrap_ms_lo16(&mut self, lo16: u16) -> u32 {
        let (prev_lo16, prev_us) = self.last.unwrap_or((lo16, 0));
        let step_ms = i32::from(lo16.wrapping_sub(prev_lo16) as i16);
        let us = prev_us.wrapping_add_signed(step_ms.wrapping_mul(1000));
        self.last = Some((lo16, us));
        us
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_then_one_change_does_not_flag_suspension() {
        let mut d = SuspensionDetector::default();
        d.on_acked_bundle(1_000_000, 5_000, 1_000_000);
        // 9.4 s of quiet, then one change: both gaps are 9.4 s (+5 ms).
        d.on_acked_bundle(10_400_000, 5_000 + 9_400_000 + 5_000, 10_400_000);
        assert!(!d.is_suspended(10_400_000));
    }

    #[test]
    fn hole_then_burst_flags_suspension() {
        let mut d = SuspensionDetector::default();
        let mut arrival = 0u32;
        let mut t = 0u64;
        for i in 0..10u32 {
            t = u64::from(i) * 10_000;
            arrival += 10_000;
            d.on_acked_bundle(t, arrival, t);
            assert!(!d.is_suspended(t));
        }
        // One 300 ms hole in the arrivals, departures still 10 ms apart.
        t += 10_000;
        arrival += 300_000;
        d.on_acked_bundle(t, arrival, t);
        assert!(d.is_suspended(t));
        assert!(d.is_suspended(t + SUSPENSION_HOLD_US));
        assert!(!d.is_suspended(t + SUSPENSION_HOLD_US + 1));
    }

    #[test]
    fn overtaken_bundle_is_ignored() {
        let mut d = SuspensionDetector::default();
        d.on_acked_bundle(1_000_000, 1_000, 1_000_000);
        // Departed earlier, arrived much later: overtaken, not a stall, and
        // the baseline does not move.
        d.on_acked_bundle(900_000, 1_000 + 500_000, 1_100_000);
        assert!(!d.is_suspended(1_100_000));
        // The next bundle is judged against the first one: 400 ms of arrival
        // for 10 ms of departure is a stall. Against the overtaken baseline
        // (departed 900 ms, arrived 501 ms) the gaps are +110 ms of departure
        // and -100 ms of arrival, which cannot flag, so only an unmoved
        // baseline flags here.
        d.on_acked_bundle(1_010_000, 1_000 + 400_000, 1_110_000);
        assert!(d.is_suspended(1_110_000));
    }

    #[test]
    fn arrival_wrap_is_a_small_step() {
        let mut d = SuspensionDetector::default();
        d.on_acked_bundle(0, u32::MAX - 5_000, 0);
        d.on_acked_bundle(10_000, 5_000, 10_000);
        assert!(!d.is_suspended(10_000));
        // And a real stall across the wrap still flags.
        d.on_acked_bundle(20_000, 5_000 + 10_000 + 300_000, 20_000);
        assert!(d.is_suspended(20_000));
    }

    #[test]
    fn lo16_ms_stamp_wraps_as_a_small_step() {
        let mut u = ArrivalUnwrap::default();
        let a = u.unwrap_ms_lo16(65_530);
        let b = u.unwrap_ms_lo16(4); // 10 ms later, across the 65.536 s wrap
        assert_eq!(b.wrapping_sub(a), 10_000);
        let c = u.unwrap_ms_lo16(2); // an entry listed out of order
        assert_eq!(c.wrapping_sub(b) as i32, -2_000);
    }
}
