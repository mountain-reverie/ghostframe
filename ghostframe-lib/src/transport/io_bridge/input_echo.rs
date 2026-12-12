// SPDX-License-Identifier: AGPL-3.0-or-later
//! The pending input echo (spec section 8.2): the newest INPUT stamp the
//! daemon injected, waiting for the first changed frame that is sent.
//!
//! This is a heuristic ("first changed frame after an injection"), not
//! proven causality: a frame that was already changing for another reason
//! takes the echo, and an input with no visible effect takes the next
//! unrelated change inside [`ECHO_EXPIRY_US`]. The latency it yields is
//! "input to the next picture", which is what the stats line reports.

/// A pending echo with no changed frame within this long is dropped: the
/// input had no visible effect.
pub(crate) const ECHO_EXPIRY_US: u64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct Pending {
    /// The INPUT message's `client_time_us`, echoed verbatim.
    client_time_us: u32,
    /// The bridge clock when the event was injected, microseconds.
    injected_at_us: u64,
}

/// The newest injected stamp not yet echoed.
#[derive(Debug, Default)]
pub(crate) struct InputEcho {
    /// The client set `CAP_INPUT_ECHO` in its HELLO.
    enabled: bool,
    pending: Option<Pending>,
}

impl InputEcho {
    /// Follows the live session's HELLO. A change drops what was pending: it
    /// belonged to another client or another capability set.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.pending = None;
    }

    /// An INPUT stamped `client_time_us` was injected at `now_us` (bridge
    /// clock). The newest stamp replaces an older one that was never echoed.
    /// Without `CAP_INPUT_ECHO` nothing is kept.
    pub(crate) fn on_injected(&mut self, client_time_us: u32, now_us: u64) {
        if !self.enabled {
            return;
        }
        self.pending = Some(Pending {
            client_time_us,
            injected_at_us: now_us,
        });
    }

    /// The echo for a frame, if it is due: `(input_echo, stages)`.
    ///
    /// `has_damage`: the frame changed something. `sent`: it is actually going
    /// out (a frame dropped before encoding passes the echo on). The frame
    /// started capture at `capture_start_us` and its FRAME_INFO is built at
    /// `built_us`, both on the bridge clock. `stages` is injection to capture
    /// start, then capture start to built (spec 5.3).
    ///
    /// A frame whose capture began before the injection is not "after" it and
    /// leaves the echo pending. A pending echo older than [`ECHO_EXPIRY_US`]
    /// at the capture is dropped.
    pub(crate) fn take_for_frame(
        &mut self,
        has_damage: bool,
        sent: bool,
        capture_start_us: u64,
        built_us: u64,
    ) -> Option<(u32, [u32; 2])> {
        let p = self.pending?;
        if capture_start_us.saturating_sub(p.injected_at_us) > ECHO_EXPIRY_US {
            self.pending = None;
            return None;
        }
        if !has_damage || !sent || capture_start_us < p.injected_at_us {
            return None;
        }
        self.pending = None;
        let clamp = |d: u64| u32::try_from(d).unwrap_or(u32::MAX);
        Some((
            p.client_time_us,
            [
                clamp(capture_start_us - p.injected_at_us),
                clamp(built_us.saturating_sub(capture_start_us)),
            ],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn armed() -> InputEcho {
        let mut e = InputEcho::default();
        e.set_enabled(true);
        e
    }

    #[test]
    fn one_input_one_echo_on_first_changed_frame() {
        let mut e = armed();
        e.on_injected(777, 1_000);
        assert_eq!(
            e.take_for_frame(true, true, 1_500, 1_800),
            Some((777, [500, 300]))
        );
        assert_eq!(
            e.take_for_frame(true, true, 2_500, 2_800),
            None,
            "the echo is spent: one input, one echo"
        );
    }

    #[test]
    fn input_without_damage_echoes_nothing_and_expires() {
        let mut e = armed();
        e.on_injected(5, 1_000);
        assert_eq!(e.take_for_frame(false, true, 2_000, 2_100), None);
        // Still pending: a changed frame inside the window takes it.
        assert!(e.take_for_frame(true, true, 3_000, 3_100).is_some());

        e.on_injected(6, 10_000);
        assert_eq!(e.take_for_frame(false, true, 20_000, 20_100), None);
        assert_eq!(
            e.take_for_frame(true, true, 10_000 + ECHO_EXPIRY_US + 1, 1_100_000),
            None,
            "past 1 s the input had no visible effect"
        );
        assert_eq!(
            e.take_for_frame(true, true, 2_000_000, 2_000_100),
            None,
            "and the expired echo is gone, not merely skipped"
        );
    }

    #[test]
    fn skipped_frame_passes_the_echo_on() {
        let mut e = armed();
        e.on_injected(9, 1_000);
        assert_eq!(e.take_for_frame(true, false, 1_500, 1_600), None);
        assert_eq!(
            e.take_for_frame(true, true, 2_000, 2_250),
            Some((9, [1_000, 250]))
        );
    }

    #[test]
    fn no_echo_without_cap() {
        let mut e = InputEcho::default();
        e.on_injected(1, 1_000);
        assert_eq!(e.take_for_frame(true, true, 2_000, 2_100), None);
        e.set_enabled(true);
        e.on_injected(2, 3_000);
        e.set_enabled(false);
        e.on_injected(3, 3_500);
        assert_eq!(
            e.take_for_frame(true, true, 4_000, 4_100),
            None,
            "dropping the cap drops what was pending"
        );
    }

    #[test]
    fn a_frame_captured_before_the_injection_leaves_the_echo_pending() {
        let mut e = armed();
        e.on_injected(4, 5_000);
        assert_eq!(e.take_for_frame(true, true, 4_000, 4_900), None);
        assert_eq!(
            e.take_for_frame(true, true, 6_000, 6_100),
            Some((4, [1_000, 100]))
        );
    }

    #[test]
    fn the_newest_stamp_replaces_an_unechoed_one() {
        let mut e = armed();
        e.on_injected(1, 1_000);
        e.on_injected(2, 2_000);
        assert_eq!(
            e.take_for_frame(true, true, 3_000, 3_100),
            Some((2, [1_000, 100]))
        );
    }
}
