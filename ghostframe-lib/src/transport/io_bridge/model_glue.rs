// SPDX-License-Identifier: AGPL-3.0-or-later
//! The model controller's side of `IoBridge`: the rate the
//! window must carry, the idle-restart policy, and the persistent-congestion
//! notice.
//!
//! Owns, as logic over `IoBridge` fields that stay in `io_bridge.rs`:
//! - `ModelGlue`, the controller's state;
//! - `model_rate_bytes_per_s`, `R`: the estimator's rate in the bucket's
//!   units, which admission, the window and the classifier all read;
//! - `publish_model_window`, which hands `R_w` and `G` to quinn's controller
//!   through the shared cell (a few atomic stores, O(1));
//! - `model_before_admission`, the §6.6 restart policy;
//! - `model_after_feedback`, which ends a restart and restores a collapsed
//!   window;
//! - `model_probe`, the counters a scene reads.
//!
//! Must not: compute the per-pass admission rate (`pacing.rs` does, from
//! `model_rate_bytes_per_s`), decode feedback, or open or close probe windows
//! (`bwe_glue.rs`; it calls `publish_model_window` when it does).

use super::*;
use crate::transport::instruments::ModelProbe;
use crate::transport::model_controller::{
    BaseRise, CapacityTracker, ModelCell, RestartPolicy, Resume,
};

/// The model controller's state.
pub(super) struct ModelGlue {
    pub(super) cell: Arc<ModelCell>,
    pub(super) restart: RestartPolicy,
    /// Persistent-congestion events already reported to the log.
    pub(super) persistent_seen: u64,
    /// Tokens the bucket held when the depth gate stopped a pass with work
    /// waiting, cumulative. Counted as spent where the estimate ceiling asks
    /// whether the sender used its grant (see `model_note_gated_pass`).
    pub(super) forfeited: f64,
    pub(super) base_rise: BaseRise,
    /// The path's validated capacity, which the mode classifier reads.
    pub(super) capacity: CapacityTracker,
    /// `growth_held_feedbacks` at the previous `capacity.on_estimate`: a rise
    /// means the growth gate bound on that feedback.
    pub(super) prev_growth_held: u64,
    /// Persistent congestion was reported since the last `on_estimate`.
    pub(super) congestion_pending: bool,
}

impl ModelGlue {
    pub(super) fn new(cell: Arc<ModelCell>, settings: crate::config::ModelSettings) -> Self {
        Self {
            cell,
            restart: RestartPolicy::new(settings),
            persistent_seen: 0,
            forfeited: 0.0,
            base_rise: BaseRise::default(),
            capacity: CapacityTracker::default(),
            prev_growth_held: 0,
            congestion_pending: false,
        }
    }
}

impl ModelGlue {
    /// One estimate for the capacity tracker. A fall is path evidence unless
    /// the growth gate bound on this feedback: goog_cc lowers its own target
    /// only on delay overuse, loss or a saturated ceiling reseed, all about
    /// the path, so the gate is the one app-side source of a published fall.
    /// A pending persistent-congestion event counts too. The tracker itself
    /// ignores `congested` unless the estimate fell since its previous one.
    pub(super) fn note_capacity(
        &mut self,
        now: std::time::Instant,
        estimate_bps: u64,
        gate_bound: bool,
    ) {
        let congested = !gate_bound || self.congestion_pending;
        self.congestion_pending = false;
        self.capacity.on_estimate(now, estimate_bps, congested);
    }
}

impl IoBridge {
    /// Run before an admission pass that has work to send: classify the gap
    /// since the last send and apply §6.6.
    ///
    /// * Up to `t_hold` of idle: keep the validated rate, send with
    ///   `restart_gain` until the first feedback.
    /// * Past `t_hold`: resume the estimate from `restart_fraction x` the held
    ///   rate (never under the start rate), same gain. goog_cc's delay
    ///   detector resets after 2 s without feedback and is blind for 21 groups,
    ///   which is exactly when the held estimate is most likely stale.
    ///
    /// A pass with nothing to send is not a send, so a gap is measured to the
    /// first pass that has something.
    pub(super) fn model_before_admission(&mut self, now: std::time::Instant) {
        if !self.admission_backlog(now) {
            return;
        }
        self.model_restart_at(now);
    }

    /// `model_before_admission` once there is work: the policy and its effect.
    fn model_restart_at(&mut self, now: std::time::Instant) {
        let snap = self.rate.bwe.snapshot();
        let m = &mut self.rate.model;
        let resume = m.restart.on_send(now);
        if resume == Resume::No {
            return;
        }
        // Before the first feedback there is no validated rate to hold: the
        // startup ladder is the policy there.
        if snap.samples_seen == 0 {
            m.restart.on_feedback();
            return;
        }
        let held_bps = snap.bitrate_bps;
        let cold_bps = m
            .restart
            .cold_rate_bps(held_bps, crate::transport::bwe::BweWrapper::INITIAL_BPS);
        if resume == Resume::Cold {
            self.telemetry.instr.model_restarts_cold += 1;
            tracing::debug!(
                target: LOG_TARGET, held_bps, cold_bps,
                "model: cold restart, resuming from a fraction of the held rate"
            );
            // A held rate under the cold one is not raised.
            if cold_bps < held_bps {
                self.rate.bwe.restart_from(now, cold_bps);
                // The restart re-seeds the tracker's own prev: a fall is
                // measured from the restarted value.
                self.rate.model.capacity.on_cold_restart(now, cold_bps);
            }
        } else {
            self.telemetry.instr.model_restarts_hold += 1;
            tracing::debug!(target: LOG_TARGET, held_bps, "model: restart, holding the rate");
        }
        self.rate.publish_model_window(false);
    }

    pub(super) fn model_probe(&self) -> ModelProbe {
        let m = &self.rate.model;
        ModelProbe {
            restarts_hold: self.telemetry.instr.model_restarts_hold,
            restarts_cold: self.telemetry.instr.model_restarts_cold,
            rate_bytes_per_s: m.cell.rate_bytes_per_s(),
            gain_milli: (m.cell.gain() * 1000.0).round() as u64,
            stats: m.cell.stats(),
        }
    }

    /// The cell quinn's controller reads, for a harness that wants the
    /// controller's counters after the bridge has moved into its task.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn model_cell_handle(&self) -> Arc<ModelCell> {
        self.rate.model.cell.clone()
    }
}
impl RateCtl {
    /// `R`: what the estimator currently allows, as a rate of the bytes the
    /// bucket bills (bytes per second). An open probe window raises it to the
    /// probe's rate, so a probe is never clipped by the window or the bucket.
    ///
    /// The estimate and the probe target count payload; the bucket and the
    /// window count every byte on the wire, so both are divided by the payload
    /// fraction (`countable_to_token_bps`).
    pub(super) fn model_rate_bytes_per_s(&self) -> f64 {
        let (est, probe) = self.model_rate_parts();
        est.max(probe)
    }

    /// The estimate and the open probe's rate (zero with none), each in
    /// billed bytes per second.
    fn model_rate_parts(&self) -> (f64, f64) {
        let snap = self.bwe.snapshot();
        let tokens =
            |bps: u64| pacing::countable_to_token_bps(bps, snap.payload_fraction) as f64 / 8.0;
        let probe = self
            .active_probe
            .as_ref()
            .map_or(0.0, |p| tokens(p.target_rate_bps));
        (tokens(snap.bitrate_bps), probe)
    }

    /// Write `R_w` and `G` to the cell quinn's controller reads. Called when
    /// the estimate moves (after each estimator update), when a probe window
    /// opens or closes, and when a restart begins.
    pub(super) fn publish_model_window(&mut self, fresh_feedback: bool) {
        let (rate, probe) = self.model_rate_parts();
        let m = &mut self.model;
        m.cell
            .publish(rate as u64, m.restart.gain(), probe as u64, fresh_feedback);
    }

    /// The estimator heard feedback: a restart ends, a collapsed window is
    /// restored, and the new estimate reaches the window.
    pub(super) fn model_after_feedback(&mut self) {
        let snap = self.bwe.snapshot();
        let stale = !self.model_window_limit_is_load();
        let held = snap.stats.growth_held_feedbacks;
        let m = &mut self.model;
        let gate_bound = held > m.prev_growth_held;
        m.prev_growth_held = held;
        let now = now_std();
        m.note_capacity(now, snap.bitrate_bps, gate_bound);
        m.restart.on_feedback();
        if let Some((base, _)) = m.cell.rtts()
            && let Some(bps) = m.base_rise.on_feedback(
                now,
                snap.bitrate_bps,
                snap.stats.ceiling_acked_bps,
                stale,
                base,
            )
        {
            self.bwe.restore_from(now, bps);
        }
        self.publish_model_window(true);
    }

    /// A pass ended with quinn holding all it will take (the depth gate) and
    /// work still waiting: the window, not the rate, limited the sender.
    ///
    /// The estimate ceiling bounds the estimate by what the path acknowledged,
    /// but only for a sender that used its grant: acknowledgements of a sender
    /// with nothing to send describe the sender. A sender held back by its own
    /// window is not that sender, it had more to send than it was allowed to,
    /// and its acknowledged rate is the path's answer. Left to read as "spent
    /// under nine tenths of the grant" it kept a stale estimate (4.7 Mbit/s on
    /// a 2 Mbit/s link) for as long as the window held the flow at the link
    /// rate, because the delay detector sees a flat queue as no trend.
    ///
    /// So the tokens the bank held at the stop are dropped from the bank,
    /// since quinn could not take them, and count as spent, provided the round
    /// trip shows a queue (`BweWrapper::standing_queue`). A window that binds with
    /// the round trip at its base is the acknowledgement clock (acknowledgements
    /// held back keep bytes in flight), not the link: counting it made nearly
    /// every reading of a CBR stream saturated (95 %, against 37 % without), and
    /// with it the ceiling's lifts and cuts, depend on when the client
    /// acknowledges.
    pub(super) fn model_note_gated_pass(&mut self, bank_dropped: f64) {
        self.model.forfeited += bank_dropped;
    }

    /// Whether a window-limited pass was limited by load rather than by a
    /// round trip that has outgrown the window: `srtt <= G x RTT_eff`. Past it
    /// the flow is held below its rate by `min_rtt` being stale (a route
    /// change, a competitor's queue), its acknowledged rate says nothing about
    /// the path, and counting it as saturated would walk the estimate down.
    pub(super) fn model_window_limit_is_load(&self) -> bool {
        let m = &self.model;
        m.cell.rtts().is_none_or(|(min, srtt)| {
            srtt.as_secs_f64()
                <= m.cell.gain()
                    * (min + crate::transport::rtt_estimator::MAX_ACK_DELAY).as_secs_f64()
        })
    }

    /// Tokens counted as spent that were forfeited to the window.
    pub(super) fn model_forfeited(&self) -> f64 {
        self.model.forfeited
    }

    /// Report persistent congestion the controller counted since the last
    /// look. The window has already collapsed; this is the log line and the
    /// place a future consumer (the estimator) would be told.
    pub(super) fn model_note_persistent_congestion(&mut self) {
        let m = &mut self.model;
        let n = m.cell.stats().persistent_congestion_events;
        if n > m.persistent_seen {
            tracing::warn!(
                target: LOG_TARGET,
                events = n - m.persistent_seen,
                "model: persistent congestion, window collapsed to 4 datagrams until feedback"
            );
            m.persistent_seen = n;
            m.congestion_pending = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelSettings;
    use crate::transport::instruments::BudgetTerm;
    use std::time::Duration;
    use tokio::net::UnixStream;

    async fn model_bridge() -> IoBridge {
        let (our_end, _peer) = UnixStream::pair().expect("pair");
        let server = QuicServer::new().expect("server");
        let (_tx, rx) = mpsc::channel(1);
        let mut bridge = IoBridge::new_with_frames_for_test(our_end, server, rx);
        bridge.use_model_controller_for_test(ModelSettings::default());
        bridge
    }

    /// One feedback batch, so the estimator has heard something.
    fn feed(bridge: &mut IoBridge, at: std::time::Instant) {
        let records: Vec<crate::transport::bwe::AckArrival> = (0..12u32)
            .map(|i| crate::transport::bwe::AckArrival {
                wire_seq: 0,
                server_emit_us: u64::from(i) * 1_000,
                client_arrival_ms_lo16: (i + 15) as u16,
                size_bytes: 1_200,
                probe: None,
            })
            .collect();
        bridge.rate.bwe.update(&records, &[], at, 14_400);
        bridge.rate.model_after_feedback();
    }

    /// The rate is the estimate, whatever the path reading says: a 333 ms
    /// smoothed RTT (quinn's initial one) changes nothing about it, and the
    /// classifier reads the same figure. Mutation: scale `est` in
    /// `admission_rate` and the first assertion fails.
    #[tokio::test(start_paused = true)]
    async fn admission_runs_at_the_estimate() {
        let mut bridge = model_bridge().await;
        // The floor under the rate: one datagram a tick (36 kB/s), well under
        // the estimate, so the floor cannot be what the assertion reads.
        bridge.set_tick_budget_floor_bytes(1_200);
        bridge.apply_path_stats_snapshot(333_000.0);
        let snap = bridge.rate.bwe.snapshot();
        assert_eq!(
            snap.bitrate_bps,
            crate::transport::bwe::BweWrapper::INITIAL_BPS
        );
        let rate = bridge.admission_rate();
        let expect = snap.bitrate_bps as f64 / 8.0 / snap.payload_fraction;
        assert!(
            (rate.bytes_per_sec - expect).abs() < 1.0,
            "rate {} B/s, estimate {} B/s",
            rate.bytes_per_sec,
            expect
        );
        assert_eq!(rate.term, BudgetTerm::Pacer);
        // The classifier reads the same figure.
        let bpu = bridge.mode.adaptation_context.bytes_per_us as f64;
        assert!((bpu * 1e6 - expect).abs() < 1.0, "classifier {bpu} B/us");
    }

    /// An open probe window raises `R_w` to the probe's rate, so quinn's window
    /// cannot clip the cluster; closing it returns the window to the estimate.
    #[tokio::test(start_paused = true)]
    async fn the_window_carries_a_probe_while_one_is_open() {
        let mut bridge = model_bridge().await;
        let t0 = now_std();
        feed(&mut bridge, t0 + Duration::from_millis(20));
        let cell = bridge.model_cell_handle();
        let est = bridge.rate.model_rate_bytes_per_s() as u64;
        assert_eq!(cell.rate_bytes_per_s(), est, "published after feedback");

        let probe_bps = 60_000_000u64;
        bridge.rate.active_probe = Some(ActiveProbe {
            id: 7,
            target_rate_bps: probe_bps,
            ends_at: t0 + Duration::from_secs(1),
            min_probes: 1,
            min_bytes: 75_000,
            bytes_sent: 0,
            packets_sent: 0,
            opened_at: t0,
            starved: false,
        });
        bridge.rate.publish_model_window(false);
        let f = bridge.rate.bwe.snapshot().payload_fraction;
        assert_eq!(
            cell.probe_rate(),
            (probe_bps as f64 / f / 8.0) as u64,
            "the window is told the probe's rate separately from the estimate's"
        );
        assert_eq!(
            cell.rate_bytes_per_s(),
            est,
            "and the estimate is unchanged"
        );
        let probe = bridge.rate.active_probe.take().expect("open");
        bridge.close_probe_window(probe);
        assert_eq!(cell.probe_rate(), 0, "and lets it go");
        assert_eq!(
            cell.rate_bytes_per_s(),
            bridge.rate.model_rate_bytes_per_s() as u64
        );
        assert!(cell.rate_bytes_per_s() < 1_000_000, "back to the estimate");
    }

    /// Section 6.6: an idle within `t_hold` keeps the rate and drops the gain to
    /// `restart_gain` until feedback; an idle past it resumes from a quarter of
    /// the held rate. Mutation: skip the reseed in the cold arm and the held
    /// 40 Mbit/s stays.
    #[tokio::test(start_paused = true)]
    async fn an_idle_restarts_at_the_held_rate_then_at_a_fraction_of_it() {
        let mut bridge = model_bridge().await;
        let t0 = now_std();
        feed(&mut bridge, t0 + Duration::from_millis(20));
        // A validated 40 Mbit/s: the estimator continues from it.
        bridge
            .rate
            .bwe
            .restart_from(t0 + Duration::from_millis(30), 40_000_000);
        let held = bridge.rate.bwe.snapshot().bitrate_bps;
        assert!(held > 30_000_000, "premise: a high held rate ({held})");
        let cell = bridge.model_cell_handle();
        let sent = |b: &mut IoBridge, at| b.model_restart_at(at);

        // Steady sending: no restart.
        sent(&mut bridge, t0 + Duration::from_millis(40));
        sent(&mut bridge, t0 + Duration::from_millis(73));
        assert_eq!(
            bridge.model_probe().restarts_hold + bridge.model_probe().restarts_cold,
            0
        );
        assert_eq!(cell.gain(), 2.0);

        // A 1 s idle: the rate is held, the gain drops.
        sent(&mut bridge, t0 + Duration::from_millis(1_073));
        let p = bridge.model_probe();
        assert_eq!((p.restarts_hold, p.restarts_cold), (1, 0));
        assert_eq!(
            bridge.rate.bwe.snapshot().bitrate_bps,
            held,
            "held through a short idle"
        );
        assert_eq!(cell.gain(), 1.0, "restart gain until feedback");
        feed(&mut bridge, t0 + Duration::from_millis(1_110));
        assert_eq!(cell.gain(), 2.0, "feedback ends the restart");

        // A 3 s idle: past t_hold, resume from a quarter.
        sent(&mut bridge, t0 + Duration::from_millis(4_200));
        let p = bridge.model_probe();
        assert_eq!((p.restarts_hold, p.restarts_cold), (1, 1));
        let resumed = bridge.rate.bwe.snapshot().bitrate_bps;
        assert!(
            (resumed as f64) < 0.3 * held as f64 && resumed >= 2_000_000,
            "cold restart resumed at {resumed} from {held}"
        );
        assert_eq!(cell.gain(), 1.0);
    }

    /// A cold idle restart resumes the estimate low; the classifier keeps the
    /// capacity the path showed before it. Mutation: drop `on_cold_restart`
    /// and the `restart_span` assertion fails; drop `on_estimate` from
    /// `model_after_feedback` and the capacity assertion fails.
    #[tokio::test(start_paused = true)]
    async fn a_cold_restart_keeps_the_classifier_capacity() {
        let mut bridge = model_bridge().await;
        let t0 = now_std();
        feed(&mut bridge, t0 + Duration::from_millis(20));
        bridge
            .rate
            .bwe
            .restart_from(t0 + Duration::from_millis(30), 8_000_000);
        bridge.rate.model_after_feedback();
        bridge.model_restart_at(t0 + Duration::from_millis(40));
        // A 3 s idle, then work: a cold restart.
        bridge.model_restart_at(t0 + Duration::from_millis(4_200));
        assert_eq!(bridge.model_probe().restarts_cold, 1, "premise: cold");
        bridge.apply_path_stats_snapshot(20_000.0);
        let ctx = bridge.mode.adaptation_context;
        assert!(ctx.bwe_estimate_bps < 4_000_000, "{}", ctx.bwe_estimate_bps);
        assert!(ctx.capacity_bps >= 8_000_000, "{}", ctx.capacity_bps);
        assert!(ctx.restart_span);
    }

    /// Put the estimate at `bps` and report it as a feedback would.
    fn set_estimate(bridge: &mut IoBridge, at: std::time::Instant, bps: u64) {
        bridge.rate.bwe.restart_from(at, bps);
        bridge.rate.model_after_feedback();
    }

    /// A bridge whose capacity is 8 Mbit/s, outside a restart span.
    async fn bridge_at_8m() -> (IoBridge, std::time::Instant) {
        let mut bridge = model_bridge().await;
        let t0 = now_std();
        feed(&mut bridge, t0 + Duration::from_millis(20));
        set_estimate(&mut bridge, t0 + Duration::from_millis(30), 8_000_000);
        assert_eq!(bridge.rate.model.capacity.capacity_bps(), Some(8_000_000));
        (bridge, t0)
    }

    /// A fall the gate did not cause is path evidence: capacity follows it.
    /// Mutation: `congested = false` in `note_capacity` and this fails.
    #[tokio::test(start_paused = true)]
    async fn an_ungated_fall_lowers_capacity_to_the_estimate() {
        let (mut bridge, t0) = bridge_at_8m().await;
        set_estimate(&mut bridge, t0 + Duration::from_millis(40), 4_000_000);
        let est = bridge.rate.bwe.snapshot().bitrate_bps;
        assert!(est < 8_000_000, "premise: the estimate fell ({est})");
        assert_eq!(bridge.rate.model.capacity.capacity_bps(), Some(est));
    }

    /// A fall on a feedback where the growth gate bound is the app's own:
    /// capacity stays. Mutation: ignore `gate_bound` and this fails.
    #[tokio::test(start_paused = true)]
    async fn a_gated_fall_leaves_capacity() {
        let (mut bridge, _) = bridge_at_8m().await;
        bridge.rate.model.note_capacity(now_std(), 4_000_000, true);
        assert_eq!(bridge.rate.model.capacity.capacity_bps(), Some(8_000_000));
    }

    /// A persistent-congestion event, reported by the controller, makes the
    /// next feedback's fall count even where the gate bound. Mutation: drop
    /// `congestion_pending = true` and this fails.
    #[tokio::test(start_paused = true)]
    async fn persistent_congestion_lowers_capacity_on_the_next_feedback() {
        let (mut bridge, _) = bridge_at_8m().await;
        // A gated fall alone leaves capacity (checked above); with an event
        // pending it lowers it.
        bridge.rate.model.congestion_pending = false;
        let cell = bridge.model_cell_handle();
        cell.test_bump_persistent_congestion();
        bridge.rate.model_note_persistent_congestion();
        assert!(bridge.rate.model.congestion_pending);
        bridge.rate.model.note_capacity(now_std(), 4_000_000, true);
        assert_eq!(bridge.rate.model.capacity.capacity_bps(), Some(4_000_000));
        assert!(!bridge.rate.model.congestion_pending, "consumed");
    }

    /// Inside a cold restart's span a congested fall lowers capacity by the
    /// ratio of the fall, not to the estimate.
    #[tokio::test(start_paused = true)]
    async fn a_congested_fall_in_a_restart_span_lowers_capacity_by_the_ratio() {
        let (mut bridge, t0) = bridge_at_8m().await;
        bridge.model_restart_at(t0 + Duration::from_millis(40));
        bridge.model_restart_at(t0 + Duration::from_millis(4_200));
        assert!(bridge.rate.model.capacity.in_restart_span(), "premise");
        let restart = bridge.rate.bwe.snapshot().bitrate_bps;
        // Half of the restarted estimate: capacity 8M x 1/2 = 4M.
        bridge
            .rate
            .model
            .note_capacity(t0 + Duration::from_millis(4_300), restart / 2, false);
        assert_eq!(bridge.rate.model.capacity.capacity_bps(), Some(4_000_000));
    }

    /// With no feedback yet, capacity is the estimate and the classifier holds
    /// the mode on `estimate_unknown`.
    #[tokio::test(start_paused = true)]
    async fn no_feedback_yet_publishes_the_estimate_as_capacity() {
        let mut bridge = model_bridge().await;
        bridge.apply_path_stats_snapshot(20_000.0);
        let ctx = bridge.mode.adaptation_context;
        assert_eq!(ctx.capacity_bps, ctx.bwe_estimate_bps);
        assert!(!ctx.estimate_known);
        assert!(!ctx.restart_span);
    }

    /// Before the estimator has heard any feedback there is no validated rate
    /// to hold: an idle there is the startup, not a restart.
    #[tokio::test(start_paused = true)]
    async fn no_restart_before_the_first_feedback() {
        let mut bridge = model_bridge().await;
        let t0 = now_std();
        bridge.model_restart_at(t0);
        bridge.model_restart_at(t0 + Duration::from_secs(5));
        let p = bridge.model_probe();
        assert_eq!((p.restarts_hold, p.restarts_cold), (0, 0));
        assert_eq!(bridge.model_cell_handle().gain(), 2.0);
    }

    fn queue_two_tiles(bridge: &mut IoBridge) {
        use crate::transport::protocol::Codec;
        use crate::transport::scheduler::{TileWork, WorkState};
        for (tile_x, tile_y) in [(0u8, 0u8), (1, 0)] {
            bridge.tile.scheduler.enqueue(TileWork {
                tile_x,
                tile_y,
                generation: 0,
                pass_idx: 0,
                total_passes: 1,
                codec: Codec::Solid,
                payload: vec![10, 20, 30, 255],
                queued_at: now_std(),
                last_sent_at: None,
                state: WorkState::Pending,
                repaint: false,
            });
        }
        bridge.tile.last_drain_frame_context = Some(DrainFrameContext {
            seq: 7,
            timestamp_us: 123,
            max_frag: 1200,
        });
    }

    async fn model_bridge_with_grid() -> IoBridge {
        let (ours, _peer) = UnixStream::pair().expect("pair");
        let server = QuicServer::new().expect("server");
        let (_tx, rx) = mpsc::channel(8);
        let mut bridge = IoBridge::new_with_injection_for_test(ours, server, rx, 4, 4);
        bridge.use_model_controller_for_test(ModelSettings::default());
        bridge
    }

    /// A bridge whose estimator has heard a 20 ms round trip, and then `rtt`:
    /// the base round trip and the current one the pacer compares.
    async fn grid_bridge_with_rtt(rtt: Duration) -> IoBridge {
        let mut bridge = model_bridge_with_grid().await;
        bridge.rate.bwe.note_path_rtt(Duration::from_millis(20));
        feed(&mut bridge, std::time::Instant::now());
        bridge.rate.bwe.note_path_rtt(rtt);
        bridge
    }

    /// A pass the depth gate stopped with work waiting was limited by quinn's
    /// window, not by the rate: the bank is dropped, and counted as spent (so
    /// the estimate ceiling reads the sender as saturated) only when the round
    /// trip shows a queue, which is what makes it evidence about the link. A
    /// pass that sent everything it had forfeits nothing. Mutation: drop the
    /// `model_note_gated_pass` call and the first assertion fails; drop the
    /// `standing_queue` test and the queue-free case fails.
    #[tokio::test(start_paused = true)]
    async fn a_pass_the_window_stopped_counts_its_bank_as_spent_when_a_queue_stands() {
        // Control: quinn takes everything, nothing is forfeited.
        let mut open = model_bridge_with_grid().await;
        queue_two_tiles(&mut open);
        open.pump_admission();
        assert_eq!(
            open.rate.model_forfeited(),
            0.0,
            "an open gate forfeits nothing"
        );

        // The FIFO stands at the gate: the pass cannot send, work is waiting,
        // and the round trip is 1.4 x the base one and 8 ms over it: a queue.
        let mut gated = grid_bridge_with_rtt(Duration::from_millis(28)).await;
        queue_two_tiles(&mut gated);
        gated.hooks.test.forced_fifo_depth_for_test = Some(10_000_000);
        let cell = gated.model_cell_handle();
        cell.note_rtts(Duration::from_millis(20), Duration::from_millis(28));
        gated.pump_admission();
        assert!(
            !gated.scheduler_peek_for_test().is_empty(),
            "premise: work is still waiting"
        );
        let forfeited = gated.rate.model_forfeited();
        assert!(forfeited > 1_000.0, "the bank was counted ({forfeited} B)");
        assert_eq!(gated.rate.admission.available(), 0, "and dropped");

        // The same stop with the round trip at the base one: the window
        // held the flow, the link showed nothing. Dropped, not counted.
        let mut quiet = grid_bridge_with_rtt(Duration::from_millis(21)).await;
        queue_two_tiles(&mut quiet);
        quiet.hooks.test.forced_fifo_depth_for_test = Some(10_000_000);
        let cell = quiet.model_cell_handle();
        cell.note_rtts(Duration::from_millis(20), Duration::from_millis(21));
        quiet.pump_admission();
        assert_eq!(
            quiet.rate.model_forfeited(),
            0.0,
            "no queue: not saturation"
        );
        assert_eq!(
            quiet.rate.admission.available(),
            0,
            "but the bank is dropped"
        );

        // A round trip that has outgrown the window is not load: nothing
        // counted, though the queue stands.
        let mut stale = grid_bridge_with_rtt(Duration::from_millis(80)).await;
        queue_two_tiles(&mut stale);
        stale.hooks.test.forced_fifo_depth_for_test = Some(10_000_000);
        let cell = stale.model_cell_handle();
        cell.note_rtts(Duration::from_millis(20), Duration::from_millis(80));
        stale.pump_admission();
        assert_eq!(
            stale.rate.model_forfeited(),
            0.0,
            "srtt 80 ms against 2 x 15 ms"
        );
    }

    /// The model-controller twin of `test_force_bytes_per_us_overrides_path_stats`:
    /// that branch ignores the cwnd, so the override has to be applied to the
    /// model rate itself, or it never reaches the classifier by default.
    #[tokio::test]
    async fn the_bytes_per_us_override_reaches_the_classifier_under_the_model() {
        let mut bridge = model_bridge().await;
        bridge.hooks.loss.test_force_bytes_per_us = Some(0.1);
        // A window whose cwnd/rtt is nowhere near 0.1, as the live model's rate is.
        bridge.apply_path_stats_snapshot(20_000.0);
        assert!(
            (bridge.mode.adaptation_context.bytes_per_us - 0.1).abs() < 0.001,
            "got {}",
            bridge.mode.adaptation_context.bytes_per_us
        );
    }
}
