// SPDX-License-Identifier: AGPL-3.0-or-later
//! The pending input echo (spec section 8.2): the newest INPUT stamp the
//! daemon injected, waiting for the first changed frame that is sent.
//!
//! This is a heuristic ("first changed frame after an injection"), not
//! proven causality: a frame that was already changing for another reason
//! takes the echo, and an input with no visible effect takes the next
//! unrelated change inside [`ECHO_EXPIRY_US`]. The latency it yields is
//! "input to the next picture", which is what the stats line reports.

/// How many injected stamps are remembered for an embedder to name.
const RECENT_CAP: usize = 64;

/// A pending echo with no changed frame within this long is dropped: the
/// input had no visible effect.
pub(crate) const ECHO_EXPIRY_US: u64 = 1_000_000;

#[derive(Debug, Clone, Copy)]
struct Pending {
    /// The INPUT message's `client_time_us`, echoed verbatim.
    client_time_us: u32,
    /// The bridge clock when the event was injected, microseconds.
    injected_at_us: u64,
    /// Duration of handling that INPUT message, when diagnostics trace was
    /// active; `None` on the off path (never zero-filled).
    input_us: Option<u32>,
}

/// The newest injected stamp not yet echoed.
#[derive(Debug, Default)]
pub(crate) struct InputEcho {
    /// The client set `CAP_INPUT_ECHO` in its HELLO.
    enabled: bool,
    pending: Option<Pending>,
    /// The injector hands each event's stamp to an embedder (a stamped C API
    /// callback), which owns that input's echo (R18): the heuristic does not
    /// arm for it, so one input never gets two echoes.
    embedder_names: bool,
    /// The newest injections, oldest first: an embedder names a stamp that
    /// the heuristic may already have replaced with a newer one.
    recent: std::collections::VecDeque<Pending>,
}

impl InputEcho {
    /// Follows the live session's HELLO. A change drops what was pending: it
    /// belonged to another client or another capability set.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.pending = None;
        self.recent.clear();
    }

    /// Whether the live injector delivers stamps to an embedder. Inputs that
    /// arrive while it is true are remembered for [`Self::embedder_echo`]
    /// only; the heuristic keeps the others.
    pub(crate) fn set_embedder_names(&mut self, names: bool) {
        self.embedder_names = names;
    }

    /// An INPUT stamped `client_time_us` was injected at `now_us` (bridge
    /// clock). `input_us` is the measured INPUT-handling duration while trace
    /// is active, or `None` when unmeasured. The newest stamp replaces an
    /// older one that was never echoed. Without `CAP_INPUT_ECHO` nothing is
    /// kept.
    pub(crate) fn on_injected(&mut self, client_time_us: u32, now_us: u64, input_us: Option<u32>) {
        if !self.enabled {
            return;
        }
        let p = Pending {
            client_time_us,
            injected_at_us: now_us,
            input_us,
        };
        if !self.embedder_names {
            self.pending = Some(p);
        }
        if self.recent.len() == RECENT_CAP {
            self.recent.pop_front();
        }
        self.recent.push_back(p);
    }

    /// The embedder says the frame it submitted at `submitted_us` (bridge
    /// clock) shows the effect of the input stamped `stamp` (spec 8.5).
    /// Returns `stages[0]`, injection to submission, and the echo is that
    /// stamp's, whatever the heuristic holds. The heuristic is off for this
    /// input: a pending echo of the same stamp is dropped, so no later frame
    /// echoes it again; a newer pending input is another input's and stays.
    ///
    /// `None` leaves the heuristic alone: no `CAP_INPUT_ECHO`, or a stamp this
    /// session did not inject (or has forgotten, or already echoed).
    ///
    /// Returns `(stages[0], input_us)`: injection to submission, and the
    /// INPUT-handling duration measured when that input was injected.
    pub(crate) fn embedder_echo(
        &mut self,
        stamp: u32,
        submitted_us: u64,
    ) -> Option<(u32, Option<u32>)> {
        if !self.enabled {
            return None;
        }
        let at = self
            .recent
            .iter()
            .rposition(|p| p.client_time_us == stamp)?;
        let p = self.recent.remove(at)?;
        if self.pending.is_some_and(|q| q.client_time_us == stamp) {
            self.pending = None;
        }
        Some((
            u32::try_from(submitted_us.saturating_sub(p.injected_at_us)).unwrap_or(u32::MAX),
            p.input_us,
        ))
    }

    /// The echo for a frame, if it is due:
    /// `(input_echo, stages, input_us)`.
    ///
    /// `has_damage`: the frame changed something. `sent`: it is actually going
    /// out (a frame dropped before encoding passes the echo on). The frame
    /// started capture at `capture_start_us` and its FRAME_INFO is built at
    /// `built_us`, both on the bridge clock. `stages` is injection to capture
    /// start, then capture start to built (spec 5.3). `input_us` is the
    /// INPUT-handling duration if it was measured when the input was injected.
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
    ) -> Option<(u32, [u32; 2], Option<u32>)> {
        let p = self.pending?;
        if capture_start_us.saturating_sub(p.injected_at_us) > ECHO_EXPIRY_US {
            self.pending = None;
            return None;
        }
        if !has_damage || !sent || capture_start_us < p.injected_at_us {
            return None;
        }
        self.pending = None;
        // A stamp is echoed once: the embedder may still name it later.
        if let Some(at) = self
            .recent
            .iter()
            .rposition(|r| r.client_time_us == p.client_time_us)
        {
            self.recent.remove(at);
        }
        let clamp = |d: u64| u32::try_from(d).unwrap_or(u32::MAX);
        Some((
            p.client_time_us,
            [
                clamp(capture_start_us - p.injected_at_us),
                clamp(built_us.saturating_sub(capture_start_us)),
            ],
            p.input_us,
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
        e.on_injected(777, 1_000, None);
        assert_eq!(
            e.take_for_frame(true, true, 1_500, 1_800),
            Some((777, [500, 300], None))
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
        e.on_injected(5, 1_000, None);
        assert_eq!(e.take_for_frame(false, true, 2_000, 2_100), None);
        // Still pending: a changed frame inside the window takes it.
        assert!(e.take_for_frame(true, true, 3_000, 3_100).is_some());

        e.on_injected(6, 10_000, None);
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
        e.on_injected(9, 1_000, None);
        assert_eq!(e.take_for_frame(true, false, 1_500, 1_600), None);
        assert_eq!(
            e.take_for_frame(true, true, 2_000, 2_250),
            Some((9, [1_000, 250], None))
        );
    }

    #[test]
    fn no_echo_without_cap() {
        let mut e = InputEcho::default();
        e.on_injected(1, 1_000, None);
        assert_eq!(e.take_for_frame(true, true, 2_000, 2_100), None);
        e.set_enabled(true);
        e.on_injected(2, 3_000, None);
        e.set_enabled(false);
        e.on_injected(3, 3_500, None);
        assert_eq!(
            e.take_for_frame(true, true, 4_000, 4_100),
            None,
            "dropping the cap drops what was pending"
        );
    }

    #[test]
    fn a_frame_captured_before_the_injection_leaves_the_echo_pending() {
        let mut e = armed();
        e.on_injected(4, 5_000, None);
        assert_eq!(e.take_for_frame(true, true, 4_000, 4_900), None);
        assert_eq!(
            e.take_for_frame(true, true, 6_000, 6_100),
            Some((4, [1_000, 100], None))
        );
    }

    #[test]
    fn the_newest_stamp_replaces_an_unechoed_one() {
        let mut e = armed();
        e.on_injected(1, 1_000, None);
        e.on_injected(2, 2_000, None);
        assert_eq!(
            e.take_for_frame(true, true, 3_000, 3_100),
            Some((2, [1_000, 100], None))
        );
    }

    #[test]
    fn embedder_echo_gives_the_stage_from_injection_to_submission() {
        let mut e = armed();
        e.on_injected(7, 1_000, None);
        assert_eq!(e.embedder_echo(7, 1_900), Some((900, None)));
        assert_eq!(e.embedder_echo(7, 2_000), None, "a stamp is echoed once");
    }

    #[test]
    fn embedder_echo_names_an_older_input_and_leaves_the_newer_pending() {
        let mut e = armed();
        e.on_injected(1, 1_000, None);
        e.on_injected(2, 2_000, None);
        assert_eq!(e.embedder_echo(1, 2_500), Some((1_500, None)));
        assert_eq!(
            e.take_for_frame(true, true, 3_000, 3_100),
            Some((2, [1_000, 100], None)),
            "the heuristic still owns the newer input"
        );
    }

    #[test]
    fn embedder_echo_of_the_pending_stamp_spends_it() {
        let mut e = armed();
        e.on_injected(5, 1_000, None);
        assert!(e.embedder_echo(5, 1_500).is_some());
        assert_eq!(e.take_for_frame(true, true, 2_000, 2_100), None);
    }

    #[test]
    fn embedder_echo_ignores_unknown_stamps_and_a_missing_cap() {
        let mut e = armed();
        e.on_injected(5, 1_000, None);
        assert_eq!(e.embedder_echo(6, 1_500), None);
        assert!(e.take_for_frame(true, true, 2_000, 2_100).is_some());
        let mut off = InputEcho::default();
        off.on_injected(5, 1_000, None);
        assert_eq!(off.embedder_echo(5, 1_500), None);
    }

    #[test]
    fn dropping_the_cap_forgets_the_remembered_stamps() {
        let mut e = armed();
        e.on_injected(5, 1_000, None);
        e.set_enabled(false);
        e.set_enabled(true);
        assert_eq!(e.embedder_echo(5, 1_500), None);
    }

    #[test]
    fn only_the_newest_stamps_are_remembered() {
        let mut e = armed();
        for stamp in 0..=RECENT_CAP as u32 {
            e.on_injected(stamp, 1_000 + u64::from(stamp), None);
        }
        assert_eq!(e.embedder_echo(0, 9_000), None, "the oldest fell out");
        assert!(e.embedder_echo(1, 9_000).is_some());
    }

    #[test]
    fn an_embedder_owned_input_is_not_armed_for_the_heuristic() {
        let mut e = armed();
        e.set_embedder_names(true);
        e.on_injected(5, 1_000, None);
        assert_eq!(e.take_for_frame(true, true, 2_000, 2_100), None);
        assert_eq!(e.embedder_echo(5, 2_500), Some((1_500, None)));
        e.set_embedder_names(false);
        e.on_injected(6, 3_000, None);
        assert!(e.take_for_frame(true, true, 4_000, 4_100).is_some());
    }

    #[test]
    fn a_stamp_the_heuristic_echoed_is_not_echoed_again_by_the_embedder() {
        let mut e = armed();
        e.on_injected(5, 1_000, None);
        assert!(e.take_for_frame(true, true, 2_000, 2_100).is_some());
        assert_eq!(e.embedder_echo(5, 2_500), None, "one input, one echo");
    }
    #[test]
    fn input_us_travels_with_the_echo_for_heuristic_and_embedder() {
        let mut e = armed();
        e.on_injected(777, 1_000, Some(42));
        assert_eq!(
            e.take_for_frame(true, true, 1_500, 1_800),
            Some((777, [500, 300], Some(42)))
        );
        e.on_injected(5, 2_000, Some(17));
        assert_eq!(e.embedder_echo(5, 2_400), Some((400, Some(17))));
        e.on_injected(6, 3_000, None);
        assert_eq!(e.take_for_frame(true, true, 3_100, 3_200).unwrap().2, None);
    }
}
