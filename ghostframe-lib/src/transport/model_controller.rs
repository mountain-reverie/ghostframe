// SPDX-License-Identifier: AGPL-3.0-or-later
//! quinn's congestion controller: a window derived from the
//! bandwidth estimate, not a controller of its own.
//!
//! goog_cc owns the send rate. The admission bucket paces to it
//! (`io_bridge::pacing`); this controller only bounds what may be in flight:
//!
//! ```text
//! W = max(4 x MTU, ceil(R_w x (min_rtt + max_ack_delay) x G))
//! ```
//!
//! `R_w` is the rate the window must be able to carry: the estimate, or a
//! probe cluster's rate while one is open (then `W = max(G x R_est, R_probe) x
//! RTT_eff`, so a probe at the link's rate or below is never clipped, and one
//! above it is, which is correct). `G` (2 by default) is slack for the ack clock and for the
//! //! estimate rising between two updates; it is also what bounds the bottleneck
//! queue a wrong estimate can build, to about `(G x R_w / C - 1) x RTT_eff`.
//!
//! What the controller does not do: grow or shrink on acknowledgements (quinn's
//! `app_limited` flag stops mattering), or react to ordinary loss, which
//! goog_cc already learns from the transmission ledger and must not be told
//! twice. The one loss signal it acts on is persistent congestion, the
//! backstop for lost feedback: when every packet of a PTO-scaled span is lost
//! the estimator may be blind (it learns nothing from acknowledgements that
//! do not arrive), so the window drops to `4 x MTU` until the estimator next
//! hears feedback ([`ModelCell::publish`] with `fresh_feedback`).
//!
//! The estimate reaches the controller through a [`ModelCell`], a bundle of
//! atomics shared with `IoBridge`. quinn builds one controller per connection;
//! they all read the one cell, which is right for the single live session this
//! server serves.

use crate::config::ModelSettings;
use crate::transport::rtt_estimator::MAX_ACK_DELAY;
use quinn_proto::RttEstimator;
use quinn_proto::congestion::{Controller, ControllerFactory};
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Datagrams the window never falls below: enough for a handshake flight and
/// for the feedback that restores the estimate after a collapse.
const MIN_WINDOW_MTUS: u64 = 4;

/// The window before the connection has a round-trip sample, in datagrams.
/// quinn's own default is 12 (14 720 bytes); the hybrid post-quantum handshake
/// flight is several datagrams, and a smaller window would cost it round trips.
/// Sizing it from the start rate and the handshake round trip would be better, but
/// `Controller::initial_window` is asked before there is one.
const INITIAL_WINDOW_MTUS: u64 = 10;

/// The window for rate `rate_bytes_per_s` over an effective round trip
/// `rtt_eff`, with gain `gain` (to the nearest thousandth, never under 1),
/// never under `4 x mtu`. Pure; the controller and the scenes' bounds use the
/// same arithmetic.
pub fn model_window(rate_bytes_per_s: u64, rtt_eff: Duration, gain: f64, mtu: u64) -> u64 {
    // Integer arithmetic, rounded up: a float product of 0.035 s drifts a
    // byte either side of the exact figure.
    let rtt_us = rtt_eff.as_micros();
    let bdp = (u128::from(rate_bytes_per_s) * rtt_us * u128::from(gain_to_milli(gain)))
        .div_ceil(1_000_000_000);
    u64::try_from(bdp)
        .unwrap_or(u64::MAX)
        .max(MIN_WINDOW_MTUS * mtu)
}

/// What the controller counted, for scenes and the periodic log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ModelStats {
    /// `is_persistent_congestion` events seen.
    pub persistent_congestion_events: u64,
    /// Largest window returned, bytes.
    pub window_max: u64,
}

/// The estimator's side of the window, shared with every controller.
#[derive(Debug)]
pub struct ModelCell {
    /// `R_w`, bytes per second of wire bytes (token rate).
    rate_bytes_per_s: AtomicU64,
    /// `G`, thousandths.
    gain_milli: AtomicU32,
    /// Rate of the open probe cluster, wire bytes per second; zero with none open.
    probe_rate: AtomicU64,
    /// quinn's minimum and smoothed round trip as the controller last saw
    /// them, microseconds; zero before the first sample.
    min_rtt_us: AtomicU64,
    srtt_us: AtomicU64,
    /// Bumped by every publish that follows estimator feedback. A collapse
    /// lasts until it moves.
    feedback_epoch: AtomicU64,
    persistent: AtomicU64,
    window_max: AtomicU64,
}

impl ModelCell {
    pub fn new(rate_bytes_per_s: u64, gain: f64) -> Arc<Self> {
        Arc::new(Self {
            rate_bytes_per_s: AtomicU64::new(rate_bytes_per_s),
            gain_milli: AtomicU32::new(gain_to_milli(gain)),
            probe_rate: AtomicU64::new(0),
            min_rtt_us: AtomicU64::new(0),
            srtt_us: AtomicU64::new(0),
            feedback_epoch: AtomicU64::new(0),
            persistent: AtomicU64::new(0),
            window_max: AtomicU64::new(0),
        })
    }

    /// Count one persistent-congestion event, as the controller does.
    #[cfg(test)]
    pub(crate) fn test_bump_persistent_congestion(&self) {
        self.persistent.fetch_add(1, Ordering::Relaxed);
    }

    /// Write `R_w` and `G`. `fresh_feedback` is true when the estimator has
    /// just heard feedback (a persistent-congestion collapse ends there).
    pub fn publish(&self, rate_bytes_per_s: u64, gain: f64, probe_rate: u64, fresh_feedback: bool) {
        self.probe_rate.store(probe_rate, Ordering::Relaxed);
        self.rate_bytes_per_s
            .store(rate_bytes_per_s, Ordering::Relaxed);
        self.gain_milli
            .store(gain_to_milli(gain), Ordering::Relaxed);
        if fresh_feedback {
            self.feedback_epoch.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn rate_bytes_per_s(&self) -> u64 {
        self.rate_bytes_per_s.load(Ordering::Relaxed)
    }

    pub fn probe_rate(&self) -> u64 {
        self.probe_rate.load(Ordering::Relaxed)
    }

    /// Record the base round trip (windowed minimum) and the smoothed one.
    pub fn note_rtts(&self, min: Duration, srtt: Duration) {
        self.min_rtt_us
            .store(min.as_micros() as u64, Ordering::Relaxed);
        self.srtt_us
            .store(srtt.as_micros() as u64, Ordering::Relaxed);
    }

    /// `(base rtt, srtt)` as last seen, `None` before a sample.
    pub fn rtts(&self) -> Option<(Duration, Duration)> {
        let min = self.min_rtt_us.load(Ordering::Relaxed);
        (min > 0).then(|| {
            (
                Duration::from_micros(min),
                Duration::from_micros(self.srtt_us.load(Ordering::Relaxed)),
            )
        })
    }

    pub fn gain(&self) -> f64 {
        f64::from(self.gain_milli.load(Ordering::Relaxed)) / 1000.0
    }

    fn epoch(&self) -> u64 {
        self.feedback_epoch.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> ModelStats {
        ModelStats {
            persistent_congestion_events: self.persistent.load(Ordering::Relaxed),
            window_max: self.window_max.load(Ordering::Relaxed),
        }
    }
}

fn gain_to_milli(gain: f64) -> u32 {
    (gain * 1000.0).round().clamp(1000.0, f64::from(u32::MAX)) as u32
}

/// Builds a [`ModelController`] per connection, all on one [`ModelCell`].
#[derive(Debug, Clone)]
pub(crate) struct ModelControllerFactory {
    cell: Arc<ModelCell>,
}

impl ModelControllerFactory {
    pub(crate) fn new(cell: Arc<ModelCell>) -> Self {
        Self { cell }
    }
}

impl ControllerFactory for ModelControllerFactory {
    fn build(self: Arc<Self>, _now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(ModelController {
            cell: self.cell.clone(),
            mtu: u64::from(current_mtu),
            min_rtt: None,
            rtt_cur: None,
            rtt_prev: None,
            collapsed_at: None,
        })
    }
}

#[derive(Clone)]
pub(crate) struct ModelController {
    cell: Arc<ModelCell>,
    mtu: u64,
    /// quinn's minimum round trip, once it has a sample.
    min_rtt: Option<Duration>,
    /// Minimum smoothed round trip, as two buckets of `RTT_WINDOW / 2`.
    rtt_cur: Option<(Instant, Duration)>,
    rtt_prev: Option<Duration>,
    /// The feedback epoch a persistent-congestion event collapsed the window
    /// in. The window stays at the floor while the cell is still in it.
    collapsed_at: Option<u64>,
}

/// The span the base round trip is the minimum over (BBR's `RTprop` window).
pub const RTT_WINDOW: Duration = Duration::from_secs(3);

impl ModelController {
    /// Fold one smoothed-round-trip reading into the windowed minimum.
    fn note_rtt(&mut self, now: Instant, srtt: Duration) {
        match self.rtt_cur {
            Some((start, _)) if now.saturating_duration_since(start) >= RTT_WINDOW / 2 => {
                self.rtt_prev = self.rtt_cur.map(|(_, m)| m);
                self.rtt_cur = Some((now, srtt));
                // A bucket two old is gone: `rtt_prev` is only the last one.
            }
            Some((start, m)) => self.rtt_cur = Some((start, m.min(srtt))),
            None => self.rtt_cur = Some((now, srtt)),
        }
        let cur = self.rtt_cur.map_or(srtt, |(_, m)| m);
        self.min_rtt = Some(self.rtt_prev.map_or(cur, |p| p.min(cur)));
    }

    fn current_window(&self) -> u64 {
        if self.collapsed_at == Some(self.cell.epoch()) {
            return MIN_WINDOW_MTUS * self.mtu;
        }
        let Some(min_rtt) = self.min_rtt else {
            return self.initial_window();
        };
        let rate = self.cell.rate_bytes_per_s();
        let eff = min_rtt + MAX_ACK_DELAY;
        // G x R over the base round trip (a probe: its own rate over it,
        // which a probe above the link outgrows by design). The base round
        // trip is a windowed minimum of the smoothed round trip, not quinn's
        // `min_rtt`, which never rises: after a route change or under a
        // competitor's standing queue that would hold the flow to
        // W / srtt << R for the rest of the connection.
        model_window(rate, eff, self.cell.gain(), self.mtu).max(model_window(
            self.cell.probe_rate(),
            eff,
            1.0,
            self.mtu,
        ))
    }
}

impl Controller for ModelController {
    fn on_ack(
        &mut self,
        now: Instant,
        _sent: Instant,
        _bytes: u64,
        _app_limited: bool,
        rtt: &RttEstimator,
    ) {
        let srtt = rtt.get();
        self.note_rtt(now, srtt);
        let min = self.min_rtt.unwrap_or(srtt);
        self.cell.note_rtts(min, srtt);
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        if is_persistent_congestion {
            self.collapsed_at = Some(self.cell.epoch());
            self.cell.persistent.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu);
    }

    fn window(&self) -> u64 {
        let w = self.current_window();
        self.cell.window_max.fetch_max(w, Ordering::Relaxed);
        w
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        INITIAL_WINDOW_MTUS * self.mtu
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// A base round trip that rose, and the estimate it cost.
///
/// While the old minimum is in the window the flow is held to `W / srtt`, so
/// the acknowledged rate says nothing about the path, and goog_cc, which takes
/// the delay step for overuse and cuts to 0.85 x that rate, learns nothing
/// either. This remembers the largest rate the path acknowledged before the
/// flow went stale, and when the window has re-learned a higher base round
/// trip continues the estimate from it. The acknowledged rate, not the
/// estimate before: that one overshoots the link (goog_cc probes above it) and
/// restoring it builds a queue the delay detector then, rightly, cuts. Not when the flow merely
/// stopped being stale because a queue drained: the base did not rise, and the
/// cut was the answer to that queue.
#[derive(Debug, Default)]
pub(crate) struct BaseRise {
    /// Largest acknowledged rate seen while not stale: two buckets of
    /// `RTT_WINDOW / 2`, like the base round trip itself.
    cur: Option<(Instant, u64)>,
    prev: Option<u64>,
    /// `(peak, base round trip)` at the moment the flow went stale.
    frozen: Option<(u64, Duration)>,
}

/// How much the base must rise for the estimate before it to be restored: the
/// standing-queue test's own ratio, since a base that rose by less is a queue.
const BASE_RISE_RATIO: f64 = 1.25;

impl BaseRise {
    /// One estimator feedback: the estimate and the acknowledged rate (payload
    /// bit/s), whether the window is stale (`srtt > G x RTT_eff`) and the base
    /// round trip. Returns the estimate to continue from, when the base has
    /// risen and the estimate is under what the path carried before.
    pub(crate) fn on_feedback(
        &mut self,
        now: Instant,
        est_bps: u64,
        acked_bps: u64,
        stale: bool,
        base: Duration,
    ) -> Option<u64> {
        if stale {
            if self.frozen.is_none() {
                let peak = self.cur.map(|(_, m)| m).max(self.prev);
                self.frozen = peak.map(|p| (p, base));
            }
            return None;
        }
        let mut restore = None;
        if let Some((peak, base0)) = self.frozen.take() {
            if base.as_secs_f64() > BASE_RISE_RATIO * base0.as_secs_f64() && est_bps < peak {
                restore = Some(peak);
            }
            self.cur = None;
            self.prev = None;
        }
        match self.cur {
            Some((start, _)) if now.saturating_duration_since(start) >= RTT_WINDOW / 2 => {
                self.prev = self.cur.map(|(_, m)| m);
                self.cur = Some((now, acked_bps));
            }
            Some((start, m)) => self.cur = Some((start, m.max(acked_bps))),
            None => self.cur = Some((now, acked_bps)),
        }
        restore
    }
}

/// The idle-restart policy, as a pure state machine.
/// `IoBridge` feeds it the instant of every send and every estimator
/// feedback and applies what it says.
#[derive(Debug, Clone)]
pub(crate) struct RestartPolicy {
    settings: ModelSettings,
    last_send: Option<Instant>,
    /// A restart is open: the gain stays `restart_gain` until feedback.
    restarting: bool,
}

/// What a send after a gap asks of the glue.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Resume {
    /// Not a restart.
    No,
    /// An idle of at most `t_hold`: keep the estimate, send with the
    /// restart gain until the first feedback.
    Hold,
    /// An idle past `t_hold`: resume the estimate from `restart_fraction x`
    /// the held rate (never under the start rate), with the restart gain.
    Cold,
}

impl RestartPolicy {
    pub(crate) fn new(settings: ModelSettings) -> Self {
        Self {
            settings,
            last_send: None,
            restarting: false,
        }
    }

    /// A send is about to happen at `now`. Classifies the gap since the last
    /// one; the first send of a session is no restart.
    pub(crate) fn on_send(&mut self, now: Instant) -> Resume {
        let gap = self
            .last_send
            .map(|t| now.saturating_duration_since(t))
            .unwrap_or_default();
        self.last_send = Some(now);
        if gap < self.settings.idle_after {
            return Resume::No;
        }
        self.restarting = true;
        if gap > self.settings.t_hold {
            Resume::Cold
        } else {
            Resume::Hold
        }
    }

    /// The estimator heard feedback: the restart is over.
    pub(crate) fn on_feedback(&mut self) {
        self.restarting = false;
    }

    /// The gain to publish now.
    pub(crate) fn gain(&self) -> f64 {
        if self.restarting {
            self.settings.restart_gain
        } else {
            self.settings.gain
        }
    }

    #[cfg(test)]
    pub(crate) fn restarting(&self) -> bool {
        self.restarting
    }

    /// The rate a cold restart resumes at, for a held rate `held_bps` and the
    /// session's start rate `start_bps`.
    pub(crate) fn cold_rate_bps(&self, held_bps: u64, start_bps: u64) -> u64 {
        (((held_bps as f64) * self.settings.restart_fraction) as u64).max(start_bps)
    }
}

/// How long a cold idle restart's span may last before it closes on its own.
/// Well past a fade (about 0.6 s) plus the classifier's 500 ms enter dwell, so
/// the restart's low start cannot bring #478 back; short enough that a path
/// which got worse while the screen was idle is believed within seconds.
const RESTART_SPAN_MAX: Duration = Duration::from_secs(3);

/// The path's capacity: the highest bandwidth estimate it has shown, lowered
/// only by congestion evidence. The estimate can fall for reasons that are
/// not the path (an idle restart resumes it low), so the classifier reads
/// this rather than the estimate. Outside a restart span, congestion sets
/// capacity to the estimate. Inside one (a cold idle restart is open), a
/// congested fall lowers capacity by the ratio of the fall, not to the
/// estimate, so the restart's own low start cannot drag it down. A span that
/// has not seen the estimate recover within `RESTART_SPAN_MAX` closes, and
/// capacity drops to the highest estimate it saw.
#[derive(Debug, Clone, Default)]
pub(crate) struct CapacityTracker {
    capacity: Option<u64>,
    /// The previous estimate, for the size of a fall.
    prev: Option<u64>,
    /// A cold idle restart is open and no estimate has yet reached capacity:
    /// when it began, and the highest estimate seen since.
    span: Option<(Instant, u64)>,
}

impl CapacityTracker {
    /// One estimator update after feedback, at `now`.
    pub(crate) fn on_estimate(&mut self, now: Instant, estimate_bps: u64, congested: bool) {
        let Some(cap) = self.capacity else {
            self.capacity = Some(estimate_bps);
            self.prev = Some(estimate_bps);
            return;
        };
        if let Some((since, seen)) = self.span.as_mut() {
            *seen = (*seen).max(estimate_bps);
            if now.saturating_duration_since(*since) >= RESTART_SPAN_MAX {
                // No recovery: the path is what the span showed of it.
                let seen = *seen;
                self.capacity = Some(cap.min(seen));
                self.span = None;
                return self.on_estimate(now, estimate_bps, congested);
            }
        }
        // `prev` is set with `capacity`, so it is present here.
        let prev = self.prev.unwrap_or(cap);
        if estimate_bps >= cap {
            self.capacity = Some(estimate_bps);
            self.span = None;
        } else if congested && estimate_bps < prev {
            self.capacity = Some(if self.span.is_some() {
                // capacity x estimate / prev, exact in u128 (prev > estimate >= 0).
                (u128::from(cap) * u128::from(estimate_bps) / u128::from(prev)) as u64
            } else {
                cap.min(estimate_bps)
            });
        }
        self.prev = Some(estimate_bps);
    }

    /// A cold idle restart begins at `now`, publishing `restart_bps` with no
    /// feedback yet. The tracker never sees that estimate, so it becomes
    /// `prev`: a congested fall right after the restart is measured from it,
    /// not from the pre-restart estimate.
    pub(crate) fn on_cold_restart(&mut self, now: Instant, restart_bps: u64) {
        self.span = Some((now, restart_bps));
        self.prev = Some(restart_bps);
    }

    /// The capacity, or `None` until the first estimate.
    pub(crate) fn capacity_bps(&self) -> Option<u64> {
        self.capacity
    }

    /// Whether a cold restart is open and no estimate has yet reached capacity.
    pub(crate) fn in_restart_span(&self) -> bool {
        self.span.is_some()
    }

    /// Forget everything (a new session).
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MTU: u64 = 1200;

    fn controller(cell: &Arc<ModelCell>) -> ModelController {
        ModelController {
            cell: cell.clone(),
            mtu: MTU,
            min_rtt: Some(Duration::from_millis(30)),
            rtt_cur: None,
            rtt_prev: None,
            collapsed_at: None,
        }
    }

    #[test]
    fn the_window_is_the_gain_times_rate_times_effective_rtt() {
        // 2 Mbit/s of wire bytes, 30 ms + 5 ms, G = 2: 250 kB/s x 35 ms x 2.
        let w = model_window(250_000, Duration::from_millis(35), 2.0, MTU);
        assert_eq!(w, 17_500);
        // The controller reads the same cell: 10x the rate, 10x the window.
        let cell = ModelCell::new(250_000, 2.0);
        let c = controller(&cell);
        assert_eq!(c.window(), 17_500);
        cell.publish(2_500_000, 2.0, 0, true);
        assert_eq!(c.window(), 175_000);
        // And the gain: the same rate at G = 1 is half.
        cell.publish(2_500_000, 1.0, 0, true);
        assert_eq!(c.window(), 87_500);
    }

    #[test]
    fn an_open_probe_widens_the_window_to_its_rate_and_no_further() {
        let cell = ModelCell::new(250_000, 2.0);
        let c = controller(&cell);
        assert_eq!(c.window(), 17_500);
        // A 36 Mbit/s cluster (4.5 MB/s): its rate over RTT_eff, no cluster carry.
        cell.publish(250_000, 2.0, 4_500_000, false);
        assert_eq!(c.window(), 157_500);
        // A probe under 2 x the estimate leaves the G x R bound in force.
        cell.publish(250_000, 2.0, 400_000, false);
        assert_eq!(c.window(), 17_500);
        cell.publish(250_000, 2.0, 0, false);
        assert_eq!(c.window(), 17_500);
    }

    /// quinn's `min_rtt` never rises. The base round trip here is the minimum
    /// of the smoothed round trip over 10 s, so after a route change the
    /// window follows the new path once the old samples age out. Mutation:
    /// use `rtt.min()` (never rising) and the last assertion fails.
    #[test]
    fn the_base_round_trip_rises_after_the_window() {
        let cell = ModelCell::new(1_000_000, 2.0);
        let mut c = controller(&cell);
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let w = RTT_WINDOW.as_millis() as u64;
        c.note_rtt(t0, ms(10));
        assert_eq!(c.min_rtt, Some(ms(10)));
        // The path moves to 80 ms: the old minimum holds for under half the
        // window (one bucket) ...
        for k in 1..=4 {
            c.note_rtt(t0 + ms(k * w / 10), ms(80));
        }
        assert_eq!(c.min_rtt, Some(ms(10)));
        // ... and is gone within two windows.
        for k in 5..=20 {
            c.note_rtt(t0 + ms(k * w / 10), ms(80));
        }
        assert_eq!(c.min_rtt, Some(ms(80)));
        assert_eq!(c.window(), 2 * 85_000);
    }

    #[test]
    fn a_base_that_rose_restores_the_estimate_from_before_the_flow_went_stale() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut b = BaseRise::default();
        for i in 0..20 {
            assert_eq!(
                b.on_feedback(t0 + ms(i * 50), 9_000_000, 8_000_000, false, ms(10)),
                None
            );
        }
        // Stale, and cut: nothing is learned from it, nothing is restored.
        for i in 20..60 {
            assert_eq!(
                b.on_feedback(t0 + ms(i * 50), 1_000_000, 900_000, true, ms(10)),
                None
            );
        }
        // The base rose: the peak from before comes back, once.
        assert_eq!(
            b.on_feedback(t0 + ms(3_000), 1_000_000, 900_000, false, ms(75)),
            Some(8_000_000)
        );
        assert_eq!(
            b.on_feedback(t0 + ms(3_050), 1_000_000, 900_000, false, ms(75)),
            None
        );
    }

    #[test]
    fn a_queue_that_drained_restores_nothing() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut b = BaseRise::default();
        b.on_feedback(t0, 9_000_000, 8_000_000, false, ms(10));
        b.on_feedback(t0 + ms(50), 2_000_000, 1_900_000, true, ms(10));
        // Not stale again, base unchanged: the cut was the answer to a queue.
        assert_eq!(
            b.on_feedback(t0 + ms(500), 2_000_000, 1_900_000, false, ms(10)),
            None
        );
    }

    #[test]
    fn the_window_never_falls_below_four_datagrams() {
        let cell = ModelCell::new(1, 2.0);
        assert_eq!(controller(&cell).window(), 4 * MTU);
        cell.publish(0, 2.0, 0, false);
        assert_eq!(controller(&cell).window(), 4 * MTU);
        // A rate that would overflow saturates rather than wrapping.
        assert_eq!(
            model_window(u64::MAX, Duration::from_secs(1000), 64.0, MTU),
            u64::MAX
        );
    }

    #[test]
    fn before_a_round_trip_sample_the_window_is_the_initial_one() {
        let cell = ModelCell::new(25_000_000, 2.0);
        let mut c = controller(&cell);
        c.min_rtt = None;
        assert_eq!(
            c.window(),
            10 * MTU,
            "a fast start rate must not open the window"
        );
        assert_eq!(c.initial_window(), 10 * MTU);
    }

    /// Persistent congestion collapses the window; only a publish that follows
    /// feedback restores it. Mutation: ignore persistent congestion in
    /// `on_congestion_event` and the first assertion fails.
    #[test]
    fn persistent_congestion_collapses_the_window_until_the_next_feedback() {
        let cell = ModelCell::new(2_500_000, 2.0);
        let mut c = controller(&cell);
        let now = Instant::now();
        let before = c.window();
        assert!(before > 4 * MTU, "premise: the window is above the floor");

        // Ordinary loss does not move it: goog_cc has that signal already.
        c.on_congestion_event(now, now, false, 3 * MTU);
        assert_eq!(c.window(), before, "ordinary loss is not counted twice");
        assert_eq!(cell.stats().persistent_congestion_events, 0);

        c.on_congestion_event(now, now, true, MTU);
        assert_eq!(c.window(), 4 * MTU, "persistent congestion collapses it");
        assert_eq!(cell.stats().persistent_congestion_events, 1);

        // A new rate without feedback behind it does not end the collapse
        // (a probe opening, an idle restart) ...
        cell.publish(5_000_000, 2.0, 0, false);
        assert_eq!(c.window(), 4 * MTU);
        // ... the estimator hearing feedback does.
        cell.publish(2_000_000, 2.0, 0, true);
        assert!(c.window() > 4 * MTU, "feedback restores the window");
        assert_eq!(
            c.window(),
            2 * 35 * 2_000_000 / 1000,
            "to the estimate's window"
        );

        // A second collapse, later, is a new one.
        c.on_congestion_event(now, now, true, MTU);
        assert_eq!(c.window(), 4 * MTU);
        assert_eq!(cell.stats().persistent_congestion_events, 2);
    }

    #[test]
    fn a_collapse_on_one_connection_does_not_outlive_feedback_on_another() {
        // Controllers are per connection; the epoch is the cell's.
        let cell = ModelCell::new(2_500_000, 2.0);
        let mut a = controller(&cell);
        let b = controller(&cell);
        let now = Instant::now();
        a.on_congestion_event(now, now, true, 0);
        assert_eq!(a.window(), 4 * MTU);
        assert!(b.window() > 4 * MTU, "the other connection is untouched");
    }

    fn policy() -> (RestartPolicy, Instant) {
        (RestartPolicy::new(ModelSettings::default()), Instant::now())
    }

    #[test]
    fn the_restart_policy_classifies_the_gap_before_a_send() {
        let (mut p, t0) = policy();
        let ms = Duration::from_millis;
        assert_eq!(p.on_send(t0), Resume::No, "the first send is no restart");
        assert_eq!(p.on_send(t0 + ms(33)), Resume::No, "a frame interval");
        assert_eq!(p.gain(), 2.0);
        // 1 s of silence: held, restart gain until feedback.
        assert_eq!(p.on_send(t0 + ms(1033)), Resume::Hold);
        assert!(p.restarting());
        assert_eq!(p.gain(), 1.0);
        p.on_feedback();
        assert_eq!(p.gain(), 2.0);
        // Exactly t_hold is still held; past it is cold.
        assert_eq!(p.on_send(t0 + ms(3033)), Resume::Hold);
        p.on_feedback();
        assert_eq!(p.on_send(t0 + ms(3033 + 2001)), Resume::Cold);
        assert_eq!(p.gain(), 1.0);
        // A second send before feedback is not a new restart, but the gain stays.
        assert_eq!(p.on_send(t0 + ms(3033 + 2001 + 10)), Resume::No);
        assert_eq!(p.gain(), 1.0, "the restart gain lasts until feedback");
    }

    #[test]
    fn a_cold_restart_resumes_at_a_quarter_of_the_held_rate_never_under_the_start() {
        let (p, _) = policy();
        assert_eq!(p.cold_rate_bps(20_000_000, 2_000_000), 5_000_000);
        assert_eq!(
            p.cold_rate_bps(4_000_000, 2_000_000),
            2_000_000,
            "floor: the start rate"
        );
        assert_eq!(p.cold_rate_bps(0, 2_000_000), 2_000_000);
    }

    #[test]
    fn capacity_starts_unknown_and_takes_the_first_estimate() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        assert_eq!(c.capacity_bps(), None);
        c.on_estimate(t0, 8_000_000, false);
        assert_eq!(c.capacity_bps(), Some(8_000_000));
    }

    #[test]
    fn a_cold_restart_does_not_lower_capacity() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.on_estimate(t0, 2_000_000, false); // the quartered estimate
        assert_eq!(c.capacity_bps(), Some(8_000_000));
        assert!(c.in_restart_span());
    }

    #[test]
    fn the_span_ends_when_the_estimate_is_back() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.on_estimate(t0, 2_000_000, false);
        c.on_estimate(t0, 8_500_000, false);
        assert_eq!(c.capacity_bps(), Some(8_500_000));
        assert!(!c.in_restart_span());
    }

    #[test]
    fn congestion_outside_a_span_lowers_capacity_to_the_estimate() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_estimate(t0, 5_000_000, true);
        assert_eq!(c.capacity_bps(), Some(5_000_000));
    }

    #[test]
    fn congestion_inside_a_span_lowers_capacity_by_the_ratio_only() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.on_estimate(t0, 2_000_000, false);
        c.on_estimate(t0, 1_000_000, true);
        // 8M x 1M / 2M: the fall halves the capacity, not 1M.
        assert_eq!(c.capacity_bps(), Some(4_000_000));
        assert!(c.in_restart_span());
    }

    #[test]
    fn a_fall_without_congestion_is_not_evidence() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_estimate(t0, 5_000_000, false);
        assert_eq!(c.capacity_bps(), Some(8_000_000));
    }

    #[test]
    fn a_congested_fall_right_after_a_restart_is_measured_from_the_restarted_estimate() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000); // published with no feedback yet
        c.on_estimate(t0, 1_700_000, true);
        // 8M x 1.7M / 2M, not 8M x 1.7M / 8M.
        assert_eq!(c.capacity_bps(), Some(6_800_000));
    }

    #[test]
    fn reset_forgets_capacity() {
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.reset();
        assert_eq!(c.capacity_bps(), None);
        assert!(!c.in_restart_span());
    }

    #[test]
    fn a_span_that_never_recovers_closes_at_the_highest_estimate_it_saw() {
        // Idle at 27 Mbit/s, then a download leaves 3: the estimate restarts
        // at 6.9, settles near 3 and never gets back to capacity.
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 27_000_000, false);
        c.on_cold_restart(t0, 6_900_000);
        c.on_estimate(t0 + ms(200), 6_900_000, false);
        c.on_estimate(t0 + ms(1_000), 4_000_000, false);
        c.on_estimate(t0 + ms(2_000), 3_000_000, false);
        // Inside the bound nothing has moved.
        assert_eq!(c.capacity_bps(), Some(27_000_000));
        assert!(c.in_restart_span());
        c.on_estimate(t0 + ms(3_000), 3_000_000, false);
        assert_eq!(c.capacity_bps(), Some(6_900_000));
        assert!(!c.in_restart_span());
        // Outside the span congestion now follows the estimate down.
        c.on_estimate(t0 + ms(3_500), 2_800_000, true);
        assert_eq!(c.capacity_bps(), Some(2_800_000));
    }

    #[test]
    fn a_span_that_recovers_before_the_bound_behaves_as_before() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.on_estimate(t0 + ms(500), 2_000_000, false);
        c.on_estimate(t0 + ms(2_900), 8_500_000, false);
        assert_eq!(c.capacity_bps(), Some(8_500_000));
        assert!(!c.in_restart_span());
        // A later fall is outside any span: the bound no longer applies.
        c.on_estimate(t0 + ms(9_000), 8_400_000, false);
        assert_eq!(c.capacity_bps(), Some(8_500_000));
    }

    #[test]
    fn a_span_within_its_bound_is_not_quartered_by_the_restart() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut c = CapacityTracker::default();
        c.on_estimate(t0, 8_000_000, false);
        c.on_cold_restart(t0, 2_000_000);
        c.on_estimate(t0 + ms(2_999), 2_000_000, false);
        assert_eq!(c.capacity_bps(), Some(8_000_000));
    }
}
