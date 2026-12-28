// SPDX-License-Identifier: MIT OR Apache-2.0
//! The render thread's frame clock: when `flush` + `publish` may run.
//!
//! Applying an event to the `Renderer` is cheap; `flush` (a compute pass and a
//! submit, which ends a panfrost job batch), the export blit, `publish`'s
//! blocking `device.poll`, the host's present and the compositor's repaint are
//! not. Under trickle load -- one packet's worth of tiles at a time -- running
//! them once per drained batch means many cycles per display refresh, almost
//! all of which no one can see. So events are applied as they arrive and the
//! expensive half is paced to at most one per [`FrameClock::interval`], with
//! the damage accumulating in between (as EFL does between animator ticks).
//!
//! Pure on purpose: callers pass `now`, so the policy is testable without
//! sleeping and without reading a clock of its own.
//!
//! # Latched to the display, when the host says when it presents
//!
//! A host that knows when its frames reach the screen (Wayland's
//! `wp_presentation`, X11's Present extension, a compositor's own vblank)
//! reports each one through [`crate::Client::presentation_feedback`]. From
//! then on the clock does not flush on the first event after a quiet spell:
//! it flushes at a *latch*, [`LATCH_LEAD_DIVISOR`]-th of a refresh before each
//! predicted presentation, at most once per refresh. Whatever arrives before
//! the latch goes into that one picture. That is what a burst needs: a tile
//! that changes on a quiet screen is re-sent as several datagrams, and a
//! flush on the first of them drew a half-arrived tile (the CDF 5/3 grid now
//! holds a new generation for one flush, so the cost of a flush landing early
//! is one refresh of latency rather than a smudged frame). Drawing earlier
//! than the latch would not show anything sooner: the compositor takes the
//! buffer for the same vblank either way.
//!
//! The prediction is the last reported presentation plus whole refreshes, so a
//! quiet host (no commits, no feedback) keeps its phase. Without any feedback,
//! or with a refresh that is not a display's, the clock paces itself by
//! [`FrameClock::interval`] as before.

use std::time::{Duration, Instant};

/// One display refresh at 60 Hz. The default for [`FrameClock::new`]; a
/// different panel rate only needs a different interval.
pub(crate) const DEFAULT_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);

/// What to do with a pending render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pace {
    /// Flush and publish now.
    Now,
    /// Keep applying events; flush and publish at (or after) this instant,
    /// even if nothing else arrives before then.
    WaitUntil(Instant),
}

/// The latch runs `refresh / LATCH_LEAD_DIVISOR` before the predicted
/// presentation: half a refresh for the flush, the export blit, the host's
/// commit and the compositor's own repaint deadline (weston's default repaint
/// window is 7 ms of a 16.7 ms refresh).
pub(crate) const LATCH_LEAD_DIVISOR: u32 = 2;

/// An event this close after an unused latch still makes that latch: the
/// render thread's wake-up for it can run a little late, and an event that
/// beat the timer by a hair is the same case.
const LATCH_SLACK: Duration = Duration::from_micros(500);

/// A refresh outside this range is not a display's (wp_presentation reports 0
/// for "unknown", a variable-rate output may report nonsense): it is ignored
/// and the clock paces itself.
const MIN_REFRESH: Duration = Duration::from_millis(2);
const MAX_REFRESH: Duration = Duration::from_millis(200);

/// A presented frame, as the host reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Presentation {
    /// When the frame reached the screen.
    pub presented: Instant,
    /// The output's refresh interval.
    pub refresh: Duration,
}

impl Presentation {
    /// `presented_ns` is a `CLOCK_MONOTONIC` time, `now_ns` that clock read
    /// at `now`. `std::time::Instant` is `CLOCK_MONOTONIC` on Linux but has no
    /// constructor from a raw time, so the conversion goes through a reading of
    /// both clocks taken together. A time more than a second in the future, or
    /// a refresh that is not a display's, is refused.
    pub(crate) fn from_monotonic(
        presented_ns: u64,
        refresh_ns: u32,
        now_ns: u64,
        now: Instant,
    ) -> Option<Self> {
        let refresh = Duration::from_nanos(u64::from(refresh_ns));
        if !(MIN_REFRESH..=MAX_REFRESH).contains(&refresh) {
            return None;
        }
        let presented = if presented_ns <= now_ns {
            now.checked_sub(Duration::from_nanos(now_ns - presented_ns))?
        } else {
            let ahead = Duration::from_nanos(presented_ns - now_ns);
            if ahead > Duration::from_secs(1) {
                return None;
            }
            now.checked_add(ahead)?
        };
        Some(Presentation { presented, refresh })
    }
}

/// The latch grid: every `refresh`, starting at `origin`.
#[derive(Debug, Clone, Copy)]
struct Phase {
    origin: Instant,
    refresh: Duration,
}

impl Phase {
    fn of(p: Presentation) -> Self {
        let lead = p.refresh / LATCH_LEAD_DIVISOR;
        // Any point of the grid will do as the origin; one refresh later
        // avoids an underflow just after boot.
        let origin = p
            .presented
            .checked_sub(lead)
            .unwrap_or(p.presented + (p.refresh - lead));
        Phase {
            origin,
            refresh: p.refresh,
        }
    }

    /// The latest latch at or before `t`.
    fn at_or_before(&self, t: Instant) -> Option<Instant> {
        let r = self.refresh.as_nanos();
        if t >= self.origin {
            let n = t.duration_since(self.origin).as_nanos() / r;
            self.origin.checked_add(nanos(n * r))
        } else {
            let n = self.origin.duration_since(t).as_nanos().div_ceil(r);
            self.origin.checked_sub(nanos(n * r))
        }
    }

    /// The first latch strictly after `t`.
    fn after(&self, t: Instant) -> Instant {
        match self.at_or_before(t) {
            Some(l) => l + self.refresh,
            None => t + self.refresh,
        }
    }
}

fn nanos(n: u128) -> Duration {
    Duration::from_nanos(u64::try_from(n).unwrap_or(u64::MAX))
}

pub(crate) struct FrameClock {
    interval: Duration,
    /// When the last flush + publish was attempted. `None` before the first.
    last: Option<Instant>,
    /// The display's latches, once the host has reported a presentation.
    phase: Option<Phase>,
}

impl FrameClock {
    pub(crate) fn new(interval: Duration) -> Self {
        FrameClock {
            interval,
            last: None,
            phase: None,
        }
    }

    /// Latch to the display from now on (see the module doc).
    pub(crate) fn set_presentation(&mut self, p: Presentation) {
        self.phase = Some(Phase::of(p));
    }

    /// Whether the clock is latched to the display.
    #[cfg(test)]
    pub(crate) fn is_latched(&self) -> bool {
        self.phase.is_some()
    }

    /// When to look again for work that is still pending after a flush (the
    /// CDF 5/3 grid's budget or hold): the next latch, or one interval on.
    pub(crate) fn next_deadline(&self, now: Instant) -> Instant {
        match self.phase {
            Some(ph) => ph.after(now),
            None => now + self.interval,
        }
    }

    /// The next predicted presentation instant strictly after `now`, when the
    /// host has reported at least one presentation and the clock is latched.
    /// Latch marks sit `refresh / LATCH_LEAD_DIVISOR` before each presentation.
    pub(crate) fn predicted_presentation_after(&self, now: Instant) -> Option<Instant> {
        let ph = self.phase?;
        let lead = ph.refresh / LATCH_LEAD_DIVISOR;
        let first = ph.origin.checked_add(lead)?;
        // Extrapolate the refresh grid backward from the phase point, so a
        // report that names a presentation still in the future predicts the
        // next real grid point after `now`, not the distant reported one.
        if now < first {
            let refresh_ns = ph.refresh.as_nanos();
            if refresh_ns == 0 {
                return None;
            }
            let diff = first.saturating_duration_since(now).as_nanos();
            let back_steps = diff.saturating_sub(1) / refresh_ns;
            let back = ph.refresh.checked_mul(u32::try_from(back_steps).ok()?)?;
            return first.checked_sub(back);
        }
        let refresh_ns = ph.refresh.as_nanos();
        if refresh_ns == 0 {
            return None;
        }
        let elapsed = now.saturating_duration_since(first).as_nanos();
        let steps = elapsed / refresh_ns + 1;
        let steps = u32::try_from(steps).ok()?;
        ph.refresh
            .checked_mul(steps)
            .and_then(|d| first.checked_add(d))
    }

    /// Decide for a render that is due at `now`.
    ///
    /// Inside the interval the answer is always "wait for its end", whether or
    /// not the previous frame has been taken: the host takes a frame by
    /// emptying the `published` slot, which sends the render thread no
    /// message, so the slot can only be re-read at a wake-up we schedule.
    ///
    /// `unacquired` is whether the previous publish is still in that slot at
    /// `now`. Publishing over it withdraws it, which discards the damage chain
    /// and makes the next present whole-frame. The host normally takes a frame
    /// within microseconds of `FrameReady`, so a frame still there after a
    /// whole interval means a busy host. Waiting one more interval for it costs
    /// that host latency it is already incurring and keeps the partial present
    /// path alive; waiting longer would let a stuck host pin the picture, so
    /// after two intervals the frame is withdrawn as before.
    ///
    /// A render due after the quiet period (one interval, or two for an
    /// unacquired frame) goes out at once: an isolated keystroke echo never
    /// waits. Otherwise the added latency is bounded by that same period.
    ///
    /// Latched to the display, the render goes out at the next latch instead,
    /// and an unacquired frame is given one more latch (see the module doc).
    /// `woke_for` is the deadline the loop was waiting for, if any: reaching
    /// it is what makes a latch due, however late the wake-up ran.
    pub(crate) fn decide(&self, now: Instant, unacquired: bool, woke_for: Option<Instant>) -> Pace {
        if let Some(ph) = self.phase {
            return self.decide_latched(ph, now, unacquired, woke_for);
        }
        let Some(last) = self.last else {
            return Pace::Now;
        };
        let end = last + self.interval;
        if now < end {
            return Pace::WaitUntil(end);
        }
        let give_up = end + self.interval;
        if unacquired && now < give_up {
            Pace::WaitUntil(give_up)
        } else {
            Pace::Now
        }
    }

    fn decide_latched(
        &self,
        ph: Phase,
        now: Instant,
        unacquired: bool,
        woke_for: Option<Instant>,
    ) -> Pace {
        let unused = |l: Instant| self.last.is_none_or(|last| last < l);
        // The latch this render may go out at: the deadline it woke for, or a
        // latch it arrived just after.
        let due = woke_for.filter(|&d| now >= d && unused(d)).or_else(|| {
            ph.at_or_before(now)
                .filter(|&l| now.saturating_duration_since(l) <= LATCH_SLACK && unused(l))
        });
        let Some(due) = due else {
            return Pace::WaitUntil(ph.after(now));
        };
        // A frame the host has not taken one latch on is given a second; at
        // the latch after that it is withdrawn, as off the display's clock.
        let held_one = self
            .last
            .is_some_and(|last| due.saturating_duration_since(last) < ph.refresh * 3 / 2);
        if unacquired && held_one {
            Pace::WaitUntil(ph.after(now))
        } else {
            Pace::Now
        }
    }

    /// Record a flush + publish attempt made at `now`. Attempts count even when
    /// the ring was starved, so a starved ring is not hammered per event.
    ///
    /// `woke_for` is the deadline the loop was waiting for, if any. An attempt
    /// that ran at or just after it is anchored to the deadline itself, not to
    /// `now`: the scheduling slack of one wake-up must not accumulate into the
    /// next interval, or the cadence drifts to `interval + slack` and steady
    /// content periodically misses a refresh. A deadline more than an interval
    /// stale, or one that has not been reached, is not trusted.
    pub(crate) fn attempted(&mut self, now: Instant, woke_for: Option<Instant>) {
        self.last = Some(match woke_for {
            Some(d) if now >= d && now.saturating_duration_since(d) < self.interval => d,
            Some(_) | None => now,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I: Duration = Duration::from_millis(16);

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn the_first_render_is_immediate() {
        let c = FrameClock::new(I);
        assert_eq!(c.decide(Instant::now(), false, None), Pace::Now);
    }

    #[test]
    fn a_render_within_the_interval_waits_for_its_end() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        c.attempted(base, None);
        assert_eq!(
            c.decide(at(base, 3), false, None),
            Pace::WaitUntil(at(base, 16))
        );
        // The deadline does not slide with `now`.
        assert_eq!(
            c.decide(at(base, 15), false, None),
            Pace::WaitUntil(at(base, 16))
        );
    }

    #[test]
    fn a_render_after_a_quiet_interval_is_immediate() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        c.attempted(base, None);
        assert_eq!(c.decide(at(base, 16), false, None), Pace::Now);
        assert_eq!(c.decide(at(base, 500), false, None), Pace::Now);
        assert_eq!(c.decide(at(base, 500), true, None), Pace::Now);
    }

    #[test]
    fn an_unacquired_frame_is_given_a_second_interval_then_withdrawn() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        c.attempted(base, None);
        assert_eq!(
            c.decide(at(base, 16), true, None),
            Pace::WaitUntil(at(base, 32))
        );
        assert_eq!(
            c.decide(at(base, 20), true, None),
            Pace::WaitUntil(at(base, 32))
        );
        assert_eq!(c.decide(at(base, 32), true, None), Pace::Now);
        // Acquired in the meantime: back to one interval.
        assert_eq!(c.decide(at(base, 17), false, None), Pace::Now);
    }

    /// The host's acquire sends no message, so inside the first interval the
    /// clock must schedule a re-check at its end instead of committing to the
    /// longer unacquired hold: a frame taken a moment later must not cost the
    /// next event a second interval.
    #[test]
    fn inside_the_interval_the_wait_ends_at_one_interval_even_if_unacquired() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        c.attempted(base, None);
        assert_eq!(
            c.decide(at(base, 1), true, None),
            Pace::WaitUntil(at(base, 16))
        );
        assert_eq!(
            c.decide(at(base, 1), false, None),
            Pace::WaitUntil(at(base, 16))
        );
    }

    /// A deadline wake that runs late must not push the next deadline out by
    /// its lateness.
    #[test]
    fn a_late_deadline_wake_does_not_shift_the_cadence() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        c.attempted(base, None);
        // Woke for base+16 but ran at base+19.
        c.attempted(at(base, 19), Some(at(base, 16)));
        assert_eq!(
            c.decide(at(base, 20), false, None),
            Pace::WaitUntil(at(base, 32))
        );
        // Not a deadline wake (nothing was waited for): anchored to now.
        c.attempted(at(base, 100), None);
        assert_eq!(
            c.decide(at(base, 101), false, None),
            Pace::WaitUntil(at(base, 116))
        );
        // A stale deadline, or one not yet reached, is not trusted.
        c.attempted(at(base, 200), Some(at(base, 150)));
        assert_eq!(
            c.decide(at(base, 201), false, None),
            Pace::WaitUntil(at(base, 216))
        );
        c.attempted(at(base, 300), Some(at(base, 310)));
        assert_eq!(
            c.decide(at(base, 301), false, None),
            Pace::WaitUntil(at(base, 316))
        );
    }

    #[test]
    fn the_wait_never_exceeds_two_intervals() {
        let base = Instant::now();
        let mut c = FrameClock::new(I);
        for ms in [0u64, 7, 100] {
            c.attempted(at(base, ms), None);
            for off in 0..80 {
                let now = at(base, ms + off);
                for unacquired in [false, true] {
                    if let Pace::WaitUntil(t) = c.decide(now, unacquired, None) {
                        assert!(t.saturating_duration_since(now) <= I * 2);
                        assert!(t > now);
                    }
                }
            }
        }
    }

    #[test]
    fn predicted_presentation_after_is_next_grid_presentation() {
        let base = Instant::now();
        let mut c = FrameClock::new(Duration::from_millis(16));
        assert_eq!(c.predicted_presentation_after(base), None);
        c.set_presentation(Presentation {
            presented: base + Duration::from_millis(40),
            refresh: Duration::from_millis(16),
        });
        // presentations at base+40, +56, +72; latches at +32, +48, +64.
        assert_eq!(
            c.predicted_presentation_after(base),
            Some(base + Duration::from_millis(8)),
            "the grid also runs before the reported future presentation"
        );
        assert_eq!(
            c.predicted_presentation_after(base + Duration::from_millis(8)),
            Some(base + Duration::from_millis(24)),
            "a grid point at now is skipped"
        );
        assert_eq!(
            c.predicted_presentation_after(base + Duration::from_millis(33)),
            Some(base + Duration::from_millis(40))
        );
        assert_eq!(
            c.predicted_presentation_after(base + Duration::from_millis(41)),
            Some(base + Duration::from_millis(56))
        );
        assert_eq!(
            c.predicted_presentation_after(base + Duration::from_millis(56)),
            Some(base + Duration::from_millis(72))
        );
    }

    // ---- latched to the display ----

    const R: Duration = Duration::from_millis(16);

    /// Presented at base + 40 ms, every 16 ms: the latches are 8 ms before
    /// each presentation, at base + 0, 16, 32, 48, 64, ...
    fn latched(base: Instant) -> FrameClock {
        let mut c = FrameClock::new(I);
        c.set_presentation(Presentation {
            presented: at(base, 40),
            refresh: R,
        });
        assert!(c.is_latched());
        c
    }

    #[test]
    fn latched_an_event_between_latches_waits_for_the_next_one() {
        let base = Instant::now();
        let mut c = latched(base);
        // The first event after a quiet spell no longer goes out at once.
        assert_eq!(
            c.decide(at(base, 50), false, None),
            Pace::WaitUntil(at(base, 64))
        );
        assert_eq!(
            c.decide(at(base, 63), false, None),
            Pace::WaitUntil(at(base, 64))
        );
        assert_eq!(c.decide(at(base, 64), false, Some(at(base, 64))), Pace::Now);
        c.attempted(at(base, 64), Some(at(base, 64)));
        assert_eq!(
            c.decide(at(base, 65), false, None),
            Pace::WaitUntil(at(base, 80))
        );
    }

    #[test]
    fn latched_a_latch_is_used_once_however_late_the_wake() {
        let base = Instant::now();
        let mut c = latched(base);
        // Woke for 64 but ran at 70: still that latch's frame.
        assert_eq!(c.decide(at(base, 70), false, Some(at(base, 64))), Pace::Now);
        c.attempted(at(base, 70), Some(at(base, 64)));
        // A second render due before the next latch waits for it.
        assert_eq!(
            c.decide(at(base, 71), false, Some(at(base, 64))),
            Pace::WaitUntil(at(base, 80))
        );
    }

    #[test]
    fn latched_an_event_just_after_an_unused_latch_makes_it() {
        let base = Instant::now();
        let c = latched(base);
        let just_after = at(base, 64) + Duration::from_micros(300);
        assert_eq!(c.decide(just_after, false, None), Pace::Now);
        let too_late = at(base, 64) + Duration::from_millis(2);
        assert_eq!(
            c.decide(too_late, false, None),
            Pace::WaitUntil(at(base, 80))
        );
    }

    #[test]
    fn latched_an_unacquired_frame_is_given_one_more_latch_then_withdrawn() {
        let base = Instant::now();
        let mut c = latched(base);
        c.attempted(at(base, 64), Some(at(base, 64)));
        assert_eq!(
            c.decide(at(base, 80), true, Some(at(base, 80))),
            Pace::WaitUntil(at(base, 96))
        );
        assert_eq!(c.decide(at(base, 96), true, Some(at(base, 96))), Pace::Now);
        // Taken in the meantime: the next latch is the frame's.
        assert_eq!(c.decide(at(base, 80), false, Some(at(base, 80))), Pace::Now);
    }

    /// No commit means no feedback; the phase is extrapolated, not lost.
    #[test]
    fn latched_the_phase_holds_across_a_quiet_spell() {
        let base = Instant::now();
        let c = latched(base);
        let now = at(base, 10_005);
        let Pace::WaitUntil(t) = c.decide(now, false, None) else {
            panic!("an event between latches waits");
        };
        assert_eq!(t.duration_since(base).as_millis() % 16, 0, "on the grid");
        assert!(t > now && t.duration_since(now) <= R);
        assert_eq!(c.next_deadline(now), t);
    }

    #[test]
    fn latched_the_wait_is_at_most_one_refresh_and_two_with_a_busy_host() {
        let base = Instant::now();
        let mut c = latched(base);
        for last in [None, Some(3u64), Some(64), Some(70)] {
            if let Some(ms) = last {
                c.attempted(at(base, ms), None);
            }
            for off in 0..200u64 {
                let now = base + Duration::from_micros(64_000 + off * 250);
                for unacquired in [false, true] {
                    if let Pace::WaitUntil(t) = c.decide(now, unacquired, None) {
                        assert!(t > now);
                        assert!(t.duration_since(now) <= R, "{:?}", t.duration_since(now));
                    }
                }
            }
        }
    }

    #[test]
    fn the_deadline_for_pending_work_follows_the_mode() {
        let base = Instant::now();
        let free = FrameClock::new(I);
        assert_eq!(free.next_deadline(at(base, 5)), at(base, 21));
        assert!(!free.is_latched());
        let c = latched(base);
        assert_eq!(c.next_deadline(at(base, 50)), at(base, 64));
        assert_eq!(
            c.next_deadline(at(base, 64)),
            at(base, 80),
            "strictly after"
        );
    }

    #[test]
    fn a_presentation_converts_from_the_monotonic_clock_and_bad_ones_are_refused() {
        let now = Instant::now();
        let ms = 1_000_000u64;
        let p = Presentation::from_monotonic(90 * ms, 16_666_667, 100 * ms, now).unwrap();
        assert_eq!(p.presented, now - Duration::from_millis(10));
        assert_eq!(p.refresh, Duration::from_nanos(16_666_667));
        let ahead = Presentation::from_monotonic(105 * ms, 16_666_667, 100 * ms, now).unwrap();
        assert_eq!(ahead.presented, now + Duration::from_millis(5));
        // Unknown (0), absurd and far-future values are not a display's.
        for refresh in [0, ms as u32, 300 * ms as u32] {
            assert_eq!(
                Presentation::from_monotonic(90 * ms, refresh, 100 * ms, now),
                None
            );
        }
        assert_eq!(
            Presentation::from_monotonic(2_000 * ms, 16_666_667, 100 * ms, now),
            None
        );
    }
}
