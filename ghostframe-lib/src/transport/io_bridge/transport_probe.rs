// SPDX-License-Identifier: AGPL-3.0-or-later
//! Transport measurements for the `cumulative emit` log line and the
//! browserless harness. MEASUREMENT ONLY, bar `check_black_hole` (it keeps the
//! departure mirror true and marks quinn's local discards for the FEC loss
//! gate): nothing else here feeds a decision, the bandwidth estimator or the
//! classifier.
//!
//! It answers the questions the retransmission cascade left open: how deep
//! quinn's datagram send queue stands, whether the congestion window has been
//! cut, and what the client says it received, lost and rebuilt from parity.
//! Everything is read on the loop side (`sample_all_path_stats` already holds
//! the live connection); the frame worker never touches it.

use super::{IoBridge, RateCtl, Telemetry};
use crate::transport::departure::fifo_bytes;
use crate::transport::instruments::{
    AdmissionCounters, BudgetBinding, EcnObservation, FifoSeries, InstrumentSummary, OfferedBytes,
};
use quinn_proto::ConnectionHandle;

/// Read-only view of the controller (log line, browserless harness).
/// `saturated` counts closed blocks sized at the cap (the 1e-3 target
/// unreachable for the link's burst), out of `blocks_sized`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FecAdaptProbe {
    pub engaged: bool,
    pub p_hat_ppm: u64,
    pub b_hat_x100: u64,
    pub k_max: u8,
    pub t_ms: u8,
    /// Whether the ladder is in the frame notch, notch changes and entries
    /// into it (cumulative).
    pub frame: bool,
    pub notch_changes: u64,
    pub frame_entries: u64,
    pub r_at_k8: u8,
    pub r_at_k64: u8,
    pub changes: u64,
    /// Transitions of the floor state alone (engage, release); `changes`
    /// also counts span moves while engaged.
    pub floor_changes: u64,
    pub congestion_skips: u64,
    /// Loss runs (and the losses in them) left out of the estimate because
    /// they were longer than FEC could repair, cumulative; and the longest
    /// run it would repair, as of the last report.
    pub runs_unrepairable: u64,
    pub losses_unrepairable: u64,
    pub run_limit: u64,
    pub trim_steps: u64,
    pub blocks_sized: u64,
    pub saturated: u64,
    /// The ledger loss gate (`fec_tx::queue_loss`): source-bundle verdicts
    /// classed as queue losses, datagrams quinn discarded locally after an
    /// MTU black hole, black-hole events, and losses a LOSS_REPORT did not
    /// charge to the path.
    pub queue_losses: u64,
    pub local_discards: u64,
    pub black_holes: u64,
    pub losses_excused: u64,
    /// Verdicts on local discards, credits withdrawn by a late ack and
    /// expired unspent, and verdicts (and credits) that came after a report
    /// whose range had already reached them.
    pub local_losses: u64,
    pub credits_withdrawn: u64,
    pub credits_expired: u64,
    pub verdicts_behind_report: u64,
    pub credits_behind_report: u64,
    /// Losses of the reports the standing queue skipped whole, excused
    /// credits a late acknowledgement took back (debits), how many of those
    /// were paid off against a later report, and clock steps seen by the
    /// queueing-delay window.
    pub losses_skipped: u64,
    pub debits: u64,
    pub debits_paid: u64,
    pub clock_resets: u64,
}

/// Cumulative and latest transport readings for the live session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TransportProbe {
    /// quinn's congestion window, bytes (latest).
    pub cwnd: u64,
    /// Packets quinn declared lost on the path (cumulative).
    pub lost_packets: u64,
    /// Packets quinn sent on the path (cumulative).
    pub sent_packets: u64,
    /// Congestion events (window cuts) on the path (cumulative).
    pub congestion_events: u64,
    /// Payload bytes queued in quinn's datagram send buffer at the last
    /// reading (`fifo_bytes` less quinn's per-datagram overhead). Read once
    /// per loop turn AFTER the
    /// outbound drain, so it is what was left queued, not what was queued
    /// at the moment of the burst.
    pub queue_bytes: usize,
    /// Highest `queue_bytes` seen: the largest post-drain reading, not the
    /// true peak.
    pub max_queue_bytes: usize,
    /// Number of readings taken; zero means nothing below was ever measured.
    pub samples: u64,
    /// Sums of the client's `ReceiverFeedback` (cumulative). `client_recovered`
    /// is the datagrams it rebuilt from FEC parity.
    pub client_received: u64,
    pub client_recovered: u64,
    /// LOSS_REPORTs (0x07) received, and the key fields of the last one:
    /// datagrams lost before repair, rebuilt by FEC, and lost after it.
    pub loss_reports: u64,
    pub report_lost_pre_fec: u16,
    /// Sum of `lost_pre_fec` over every LOSS_REPORT received (cumulative).
    pub report_lost_pre_fec_total: u64,
    pub report_recovered: u16,
    pub report_residual: u16,
    /// LOSS_REPORTs received with `lost_pre_fec > 0`, and of those the ones
    /// at which the bandwidth estimator's `standing_queue()` held. Counted
    /// in every mode, before the adaptive branch, under the predicate the
    /// controller's `congestion_skips` uses, so the mode-off arm of a sweep
    /// gives the share of reports the gate would fire on by the stream's own
    /// queue alone (the null model of criterion 5).
    pub reports_with_loss: u64,
    pub report_queue_reads: u64,
    /// The adaptive FEC controller (default, all zero, when not adaptive).
    pub adapt: FecAdaptProbe,
    /// The transport instruments (see [`crate::transport::instruments`]). Filled when
    /// the probe is published to the harness; zero in the live copy.
    pub instr: InstrumentSummary,
}

/// The mutable state behind [`InstrumentSummary`]. Measurement only: nothing
/// in the bridge reads any field of this to decide anything.
///
/// Scope. The offered-load accounting, the FIFO series and the quinn byte
/// counters describe the LIVE session only (the departure tracker, which is
/// not an instrument, follows the same rule on the bridge): they are
/// reset when a different connection becomes live (`apply_hello`) and when a
/// session is forgotten, and only sends to the live session are billed.
/// The budget, ECN, and ledger counters belong to the bridge and run for its
/// whole life (the ledger is not per session).
#[derive(Debug, Default)]
pub(super) struct Instruments {
    pub(super) offered: OfferedBytes,
    pub(super) fifo: FifoSeries,
    /// Largest FIFO depth seen right after a datagram was accepted.
    pub(super) fifo_peak_at_enqueue: u64,
    pub(super) budget: BudgetBinding,
    pub(super) admission: AdmissionCounters,
    pub(super) ecn: EcnObservation,
    /// Session counter and queue depth at the last post-drain reading.
    quinn_bytes_enqueued: u64,
    quinn_bytes_queued: u64,
    /// The live session's accepted-byte counter when it became live, so the
    /// counters compared with `offered` cover the same sends.
    session_bytes_base: u64,
    /// Ledger expiries (declared lost) and how many were handed to goog_cc.
    pub(super) losses_declared: u64,
    pub(super) loss_retx_requested: u64,
    /// NACKs for a pass not in the retransmit cache, split by whether the
    /// scheduler still holds the tile's work (`pending`: not sent yet) or the
    /// pass is no longer owed.
    pub(super) nack_miss_pending: u64,
    pub(super) nack_miss_not_owed: u64,
    pub(super) pto_probes_requested: u64,
    pub(super) losses_flushed: u64,
    /// Declared lost, departed inside a probe burst, and so not reported to
    /// goog_cc.
    pub(super) losses_probe_burst: u64,
    /// Of those, `[tile, h264, pad][in the window, in the drain]`.
    pub(super) losses_probe_burst_by: [[u64; 2]; 3],
    /// By class (queue, local, path): confirmed by a LOSS_REPORT gap, and so
    /// let through to goog_cc (before the probe-burst filter), and unconfirmed
    /// when their wait ran out (phantoms: the client had the datagram).
    pub(super) loss_class_confirmed: [u64; 3],
    pub(super) loss_class_unconfirmed: [u64; 3],
    /// Declared lost but dropped from the pending list by its cap.
    pub(super) losses_overflowed: u64,
    pub(super) flushed: crate::transport::instruments::FlushedLosses,
    /// Late acknowledgements of losses goog_cc had already been told about.
    pub(super) late_acked_after_flush: u64,
    pub(super) probe_windows: [crate::transport::instruments::ProbeWindow;
        crate::transport::instruments::PROBE_WINDOWS_KEPT],
    pub(super) probe_windows_closed: u64,
    /// Idle restarts, by kind (model controller).
    pub(super) model_restarts_hold: u64,
    pub(super) model_restarts_cold: u64,
}

impl Instruments {
    /// Start the session-scoped instruments afresh. `bytes_base` is the new
    /// live session's accepted-byte counter at this moment.
    pub(super) fn reset_session_scope(&mut self, bytes_base: u64) {
        self.offered = OfferedBytes::default();
        self.fifo = FifoSeries::default();
        self.fifo_peak_at_enqueue = 0;
        self.quinn_bytes_enqueued = 0;
        self.quinn_bytes_queued = 0;
        self.session_bytes_base = bytes_base;
    }
}

impl IoBridge {
    /// A different connection just became the live session.
    pub(super) fn reset_session_instruments(&mut self, handle: ConnectionHandle) {
        let base = self
            .sessions
            .wt_sessions
            .get(&handle)
            .map_or(0, |wt| wt.datagram_bytes_enqueued());
        self.telemetry.instr.reset_session_scope(base);
        // The previous live session's queue is gone with it.
        self.release_departures();
    }

    /// The session the departure tracker describes is over (or another one
    /// became live): nothing will ever stamp what it still holds, so forget
    /// those transmissions rather than leave them on the books. They are
    /// neither lost nor delivered, they were never sent to anyone who counts,
    /// so the estimator hears nothing about them. Quinn reuses handles, so a
    /// stale tracker would alias the next connection.
    pub(super) fn release_departures(&mut self) {
        self.loss.departures = Default::default();
        self.loss.departures_handle = None;
        self.loss.black_holes_seen = 0;
        self.loss.discarded_unstamped.clear();
        self.loss.queue_loss.reset_session();
        // The whole ledger, not just what never left: records of the old
        // session would otherwise be declared lost into the next connection's
        // estimator, and its adapted threshold would carry over.
        self.loss.transmission_ledger.reset_session();
        self.wire.recent_bundles.clear();
        // Rev 6 framing: the packer's open bundle and sequence, the bundles
        // quinn has not taken and the parked record meta are the old
        // session's too.
        self.wire.packer.reset();
        self.fec.block_table.reset();
        self.fec.pending_repairs.clear();
        self.wire.pending_bundles.clear();
        self.wire.last_refused_bundle = None;
        self.wire.last_enqueued_was_short = false;
        self.wire.emitted_meta.clear();
        // And what was waiting to be reported about it: a loss of the old
        // path handed to the new connection's estimator at its first
        // acknowledgement, and the late-ack marks that name the old session's
        // wire_seqs.
        self.loss.pending_losses.clear();
        self.loss.loss_confirm.reset_session();
        self.loss.late_acked.clear();
        self.telemetry.instr.flushed = Default::default();
        // The sampler's `delivered` and ordinals belong to the session that
        // is gone, and the ledger reset above dropped the marks it issued:
        // one place resets both.
        self.loss.delivery_sampler =
            crate::transport::delivery_sampler::DeliverySampler::new(super::now_std());
    }

    /// Move what the emitter put on the wire since the last call into the
    /// ledger. A transmission has to be on the books before it can be stamped
    /// as departed, so this runs ahead of every departure poll as well as at
    /// the end of the turn.
    pub(super) fn record_emitted_transmissions(&mut self, now: std::time::Instant) {
        let mut recorded = false;
        for e in self.wire.reliable_emitter.take_transmissions() {
            self.fec.offered_wire_bytes += e.wire_bytes as f64;
            recorded = true;
            if matches!(
                e.content,
                crate::transport::reliable_emitter::Content::H264Frag { .. }
            ) {
                self.h264.stats.tx_recorded += 1;
            }
            // The ledger is keyed by bundle: the record waits here for the
            // packer (see `bundle_tx`).
            self.park_emitted(e);
        }
        if recorded {
            self.rate.bwe.note_offered(now, self.fec.offered_wire_bytes);
        }
    }

    /// The adaptive controller's readings with the ledger loss gate's
    /// counters; `None` when the bridge is not adaptive.
    pub(super) fn adapt_probe(&self) -> Option<FecAdaptProbe> {
        let mut p = self.fec.fec_adapt.as_ref()?.probe();
        let q = self.loss.queue_loss.stats();
        p.queue_losses = q.queue_losses;
        p.local_discards = q.local_discards;
        p.black_holes = q.black_holes;
        p.losses_excused = q.losses_excused;
        p.local_losses = q.local_losses;
        p.credits_withdrawn = q.withdrawn;
        p.credits_expired = q.expired;
        p.verdicts_behind_report = q.verdicts_behind_report;
        p.credits_behind_report = q.credits_behind_report;
        p.losses_skipped = q.losses_skipped;
        p.debits = q.debits;
        p.debits_paid = q.debits_paid;
        p.clock_resets = q.clock_resets;
        Some(p)
    }

    /// `wire_seq` left for the wire at `at`: give its ledger record a departure
    /// ledger record and the timer on its cache entry.
    pub(super) fn stamp_departure(&mut self, wire_seq: u32, at: std::time::Instant) {
        let pacer_limited = self.rate.pacer_limited_now();
        stamp_departure_in(
            &mut self.loss.transmission_ledger,
            &mut self.wire.reliable_emitter,
            &mut self.loss.delivery_sampler,
            pacer_limited,
            wire_seq,
            at,
        );
    }

    /// Mirror a datagram quinn just accepted into the departure tracker.
    /// `cum_enqueued` is the session's cumulative accepted byte count
    /// including it, `wire_seq` the transmission it carries if the ledger
    /// tracks it. Every datagram quinn accepts for the live session goes
    /// through here, whether or not it names a transmission: the byte
    /// arithmetic needs the whole FIFO.
    pub(super) fn track_enqueue(
        &mut self,
        handle: ConnectionHandle,
        wire_seq: Option<u32>,
        cum_enqueued: u64,
    ) {
        match self.loss.departures_handle {
            Some(h) if h == handle => {}
            other => {
                // A different connection than the tracker describes. Quinn
                // reuses handles from a slab, so the old state must not
                // alias it. With no tracker yet (`None`) there is nothing of
                // a previous session to release: everything on the books is
                // this session's, and the ledger holds transmissions queued
                // for it that have not been sent, which must stay.
                if other.is_some() {
                    self.release_departures();
                }
                self.loss.departures_handle = Some(handle);
                // A black hole this connection had before the tracker began
                // discarded nothing the tracker holds.
                self.loss.black_holes_seen = self
                    .server
                    .connections
                    .get_mut(&handle)
                    .map_or(0, |c| c.stats().path.black_holes_detected);
            }
        }
        let now = super::now_std();
        if let Some(pushed_out) = self.loss.departures.on_enqueue(wire_seq, cum_enqueued, now) {
            // The backstop cap; see `TRACKER_CAP`.
            self.stamp_departure(pushed_out, now);
        }
    }

    /// quinn's MTU black-hole detector fired since the last look: it reset the
    /// path's MTU and discarded every queued datagram longer than `max_size()`
    /// (`drop_oversized`), which never reach the wire. Take them out of the
    /// departure mirror (they are not departures, and the datagrams behind
    /// them must not be stamped early), and mark them local: whatever the
    /// ledger later judges of them is the sender's own loss, never the path's
    /// (`queue_loss`). Their ledger records are stamped at the next
    /// `poll_departures`, as they were before, so the loss machinery still
    /// finishes with them.
    ///
    /// Called once, right after each quinn call that can detect one
    /// (`handle_datagram` for a lost-packet verdict on an acknowledgement,
    /// `handle_timeout` for the loss timer): quinn's black-hole detector runs
    /// only inside those two (and `drop_oversized` also runs on a path
    /// migration, which `QuicServer` disables, and in `path_changed`, which
    /// the bridge never calls), and the bridge mirrors nothing into the tracker
    /// between such a call returning and this check, so every entry then in
    /// the tracker was queued when the discard happened. That is the same
    /// guarantee a check before every enqueue gave, at one stats read per
    /// inbound packet or timer instead of one per datagram.
    pub(super) fn check_black_hole(&mut self) {
        let Some(handle) = self.loss.departures_handle else {
            return;
        };
        let Some(conn) = self.server.connections.get_mut(&handle) else {
            return;
        };
        let total = conn.stats().path.black_holes_detected;
        if total == self.loss.black_holes_seen {
            return;
        }
        let rose = total > self.loss.black_holes_seen;
        self.loss.black_holes_seen = total;
        if !rose {
            return;
        }
        let Some(max) = conn.datagrams().max_size() else {
            return;
        };
        let mut gone = Vec::new();
        let n = self
            .loss
            .departures
            .discard_oversized(max, |ws| gone.extend(ws));
        tracing::info!(
            target: super::LOG_TARGET,
            black_holes = total,
            max_size = max,
            discarded = n,
            "quinn's MTU black-hole detector discarded queued datagrams locally"
        );
        self.loss.queue_loss.on_local_discard(&gone, n);
        self.loss.discarded_unstamped.extend(gone);
    }

    /// Read the live session's quinn stats and send-queue depth.
    pub(super) fn update_transport_probe(&mut self) {
        let capacity = self.server.datagram_send_buffer();
        let Some(handle) = self.sessions.last_hello_from else {
            return;
        };
        let Some(conn) = self.server.connections.get_mut(&handle) else {
            return;
        };
        let stats = conn.stats();
        let held = fifo_bytes(capacity, conn.datagrams().send_buffer_space()) as u64;
        // Payload against payload (`quinn_bytes_enqueued`, `D_target`): drop
        // quinn's overhead per queued datagram, which the tracker counts,
        // when it describes this connection.
        let queued = self.fifo_payload(handle, held);
        let enqueued = self
            .sessions
            .wt_sessions
            .get(&handle)
            .map_or(0, |wt| wt.datagram_bytes_enqueued());
        let now = super::now_std();
        self.telemetry.instr.fifo.record(now, queued);
        self.telemetry.instr.quinn_bytes_enqueued =
            enqueued.saturating_sub(self.telemetry.instr.session_bytes_base);
        self.telemetry.instr.quinn_bytes_queued = queued;
        let p = &mut self.telemetry.transport_probe;
        p.cwnd = stats.path.cwnd;
        p.lost_packets = stats.path.lost_packets;
        p.sent_packets = stats.path.sent_packets;
        p.congestion_events = stats.path.congestion_events;
        p.queue_bytes = queued as usize;
        p.max_queue_bytes = p.max_queue_bytes.max(p.queue_bytes);
        p.samples += 1;
    }

    /// After a `poll_transmit` batch, stamp the datagrams that left quinn's
    /// FIFO: start the ledger's loss clock and the emitter's retransmission
    /// timer for each transmission among them, at `now`, the instant given to
    /// `poll_transmit`. Does nothing while the tracker is empty.
    pub(super) fn poll_departures(&mut self, now: std::time::Instant) {
        if !self.loss.discarded_unstamped.is_empty() {
            self.record_emitted_transmissions(now);
            for ws in std::mem::take(&mut self.loss.discarded_unstamped) {
                self.stamp_departure(ws, now);
            }
        }
        let Some(handle) = self.loss.departures_handle else {
            return;
        };
        if self.loss.departures.is_empty() {
            return;
        }
        // Everything stamped below was built before it was sent, but the
        // ledger only hears of it at the end of a turn.
        self.record_emitted_transmissions(now);
        let capacity = self.server.datagram_send_buffer();
        let (Some(conn), Some(wt)) = (
            self.server.connections.get_mut(&handle),
            self.sessions.wt_sessions.get(&handle),
        ) else {
            return;
        };
        let queued = fifo_bytes(capacity, conn.datagrams().send_buffer_space()) as u64;
        let ledger = &mut self.loss.transmission_ledger;
        let emitter = &mut self.wire.reliable_emitter;
        let sampler = &mut self.loss.delivery_sampler;
        let pacer_limited = pacer_limited_term(self.rate.last_admission_term);
        let marked_before = sampler.marked();
        self.loss
            .departures
            .on_poll(wt.datagram_bytes_enqueued(), queued, now, |ws, _| {
                if let Some(ws) = ws {
                    stamp_departure_in(ledger, emitter, sampler, pacer_limited, ws, now);
                }
            });
        // App-limited, in the delivery-rate draft's sense: these departures
        // left nothing behind in admission and nothing queued in quinn, so
        // the sender, not the path, ran out of work. `queued` is the FIFO
        // after the batch; admission's own backlog is the admission signal.
        if self.loss.delivery_sampler.marked() != marked_before
            && queued == 0
            && !self.admission_backlog(now)
        {
            self.loss.delivery_sampler.note_no_backlog();
        }
    }

    /// Snapshot every instrument.
    pub(super) fn instrument_summary(&self) -> InstrumentSummary {
        let i = &self.telemetry.instr;
        // Mirror the session counter against what was still queued at the
        // last reading; both are as of the last `update_transport_probe`.
        let lag = &self.loss.departures.lag;
        let late_total = self
            .loss
            .transmission_ledger
            .stats()
            .acked_after_declared_lost;
        InstrumentSummary {
            window_us: i.fifo.window_us(),
            fifo_samples: i.fifo.samples(),
            fifo_depth_max: i.fifo.max(),
            fifo_depth_peak_at_enqueue: i.fifo_peak_at_enqueue,
            fifo_depth_mean: i.fifo.time_weighted_mean().round() as u64,
            fifo_depth_slope_last_quarter_bps: i.fifo.slope_last_quarter().round() as i64,
            quinn_limited_turns: i.fifo.nonempty(),
            quinn_limited_us: i.fifo.nonempty_us(),
            ledger_expired_before_departure: self
                .loss
                .transmission_ledger
                .stats()
                .expired_before_departure,
            ledger_departures_stamped: self.loss.transmission_ledger.stats().departures_stamped,
            ledger_evicted_before_departure: self
                .loss
                .transmission_ledger
                .stats()
                .evicted_before_departure,
            loss_by_packet_threshold: self.loss.transmission_ledger.stats().lost_packet_threshold,
            loss_by_time_threshold: self.loss.transmission_ledger.stats().lost_time_threshold,
            loss_by_pto: self.loss.transmission_ledger.stats().lost_pto,
            ledger_spurious_losses: self.loss.transmission_ledger.stats().spurious_losses,
            ledger_lost_records: self.loss.transmission_ledger.stats().lost_records,
            ledger_spurious_lost_records: self
                .loss
                .transmission_ledger
                .stats()
                .spurious_lost_records,
            k_pkt: self.loss.transmission_ledger.stats().k_pkt,
            k_pkt_raises: self.loss.transmission_ledger.stats().k_pkt_raises,
            block_handoffs: self.fec.block_tx.handoffs,
            block_handoff_queued: self.fec.block_tx.handoff_queued,
            block_requests_served: self.fec.block_tx.requests_served,
            block_request_rows_sent: self.fec.block_tx.request_rows_sent,
            block_declined_handled: self.fec.block_tx.declined_handled,
            block_protected_timer_suppressed: self.fec.block_tx.protected_timer_suppressed,
            block_pto_repair_rows: self.fec.block_tx.pto_repair_rows,
            block_nack_on_protected: self.fec.block_tx.nack_on_protected,
            block_t_lr_fired: self.fec.block_table.stats().t_lr_fired,
            block_deferral_timeout: self.fec.block_table.stats().deferral_alarm_h264,
            block_content_lost_h264: self.fec.block_tx.content_lost_h264,
            block_closed_accounted: self.fec.block_table.stats().closed_accounted,
            block_closed_declined: self.fec.block_table.stats().closed_declined,
            block_closed_declined_late: self.fec.block_table.stats().closed_declined_late,
            block_evicted: self.fec.block_table.stats().block_evicted,
            block_cached_bytes_peak: self.fec.block_table.stats().cached_bytes_peak,
            block_closed_handed_off: self.fec.block_table.stats().closed_handed_off,
            block_closed_timed_out: self.fec.block_table.stats().closed_timed_out,
            block_packed: self.fec.block_tx.closed_kmax
                + self.fec.block_tx.closed_time
                + self.fec.block_tx.closed_empty
                + self.fec.block_tx.closed_mtu,
            block_k_sum: self.fec.block_tx.k_sum,
            block_k_buckets: self.fec.block_tx.k_buckets,
            block_repairs_sent: self.fec.block_tx.repairs_sent,
            block_split: self.fec.block_tx.split,
            fec_recovered_rx: self.fec.fec_in.recovered_rx,
            fec_declined_rx: self.fec.fec_in.declined_rx,
            fec_repair_requests_rx: self.fec.fec_in.repair_requests_rx,
            reo_wnd_us: self.loss.transmission_ledger.stats().reo_wnd_us,
            reo_wnd_raises: self.loss.transmission_ledger.stats().reo_wnd_raises,
            reo_learned_packet: self.loss.transmission_ledger.stats().reo_learned_packet,
            reo_learned_time: self.loss.transmission_ledger.stats().reo_learned_time,
            spurious_gap_us_max: self.loss.transmission_ledger.stats().spurious_gap_us_max,
            spurious_disp_max: self.loss.transmission_ledger.stats().spurious_disp_max,
            reo_depth: self.loss.transmission_ledger.stats().reo_depth,
            reo_stall_skips: self.loss.transmission_ledger.stats().reo_stall_skips,
            reo_judged_depth: self.loss.transmission_ledger.stats().reo_judged_depth,
            reo_judged_quiet: self.loss.transmission_ledger.stats().reo_judged_quiet,
            loss_retx_requested: i.loss_retx_requested,
            nack_miss_pending: i.nack_miss_pending,
            nack_miss_not_owed: i.nack_miss_not_owed,
            pto_probes_requested: i.pto_probes_requested,
            pto_fires: self.wire.reliable_emitter.stats.pto_fires,
            loss_retransmits: self.wire.reliable_emitter.stats.loss_retransmits,
            pto_probe_retransmits: self.wire.reliable_emitter.stats.pto_probe_retransmits,
            verdict_content_gone: self.wire.reliable_emitter.stats.verdict_content_gone,
            verdict_newer_in_flight: self.wire.reliable_emitter.stats.verdict_newer_in_flight,
            verdict_already_queued: self.wire.reliable_emitter.stats.verdict_already_queued,
            verdict_deferred_to_pto: self.wire.reliable_emitter.stats.verdict_deferred_to_pto,
            spurious_loss: self.wire.reliable_emitter.stats.spurious_loss,
            spurious_pto: self.wire.reliable_emitter.stats.spurious_pto,
            ledger_unknown_acks: self.loss.transmission_ledger.stats().unknown_acks,
            ledger_tombstone_evictions: self.loss.transmission_ledger.stats().tombstone_evictions,
            ledger_lost_packet_threshold: self
                .loss
                .transmission_ledger
                .stats()
                .lost_packet_threshold,
            ledger_lost_time_threshold: self.loss.transmission_ledger.stats().lost_time_threshold,
            offered: i.offered,
            quinn_bytes_enqueued: i.quinn_bytes_enqueued,
            quinn_bytes_departed: i.quinn_bytes_enqueued.saturating_sub(i.quinn_bytes_queued),
            lag_samples: lag.count(),
            lag_p50_us: lag.quantile_us(0.5),
            lag_p95_us: lag.quantile_us(0.95),
            lag_max_us: lag.max_us(),
            mirror_len: self.loss.departures.len() as u64,
            mirror_overflowed: self.loss.departures.overflowed,
            budget: i.budget,
            admission: i.admission,
            ledger_losses_declared: i.losses_declared,
            ledger_losses_flushed: i.losses_flushed,
            ledger_losses_probe_burst: i.losses_probe_burst,
            ledger_losses_probe_burst_by: i.losses_probe_burst_by,
            ledger_loss_class_confirmed: i.loss_class_confirmed,
            ledger_loss_class_unconfirmed: i.loss_class_unconfirmed,
            ledger_losses_overflowed: i.losses_overflowed,
            late_acked_before_flush: self.loss.pending_losses_retracted,
            late_acked_after_flush: i.late_acked_after_flush,
            late_acked_unreported: late_total
                .saturating_sub(self.loss.pending_losses_retracted)
                .saturating_sub(i.late_acked_after_flush),
            ecn: i.ecn,
            generation_replacements: self.wire.reliable_emitter.stats.generation_replacements,
            loss_path_resends_superseded: self
                .wire
                .reliable_emitter
                .stats
                .loss_path_resends_superseded,
            model: self.model_probe(),
            probe_windows: i.probe_windows,
            probe_windows_closed: i.probe_windows_closed,
            bwe: self.rate.bwe.snapshot().stats,
            delivery: self.loss.delivery_sampler.stats(super::now_std()),
        }
    }
}

impl Telemetry {
    /// Add one `ReceiverFeedback` to the client-side totals.
    pub(super) fn note_client_feedback(
        &mut self,
        fb: &crate::transport::feedback::ReceiverFeedback,
    ) {
        let p = &mut self.transport_probe;
        p.client_received += u64::from(fb.datagrams_received);
        p.client_recovered += u64::from(fb.datagrams_recovered_fec);
    }
}

impl RateCtl {
    fn pacer_limited_now(&self) -> bool {
        pacer_limited_term(self.last_admission_term)
    }
}

/// Whether the admission rate was set by goog_cc's pacer or the per-tick
/// floor rather than by the window or a probe: a delivery-rate sample over
/// such departures is capped by that term, not by the path.
fn pacer_limited_term(t: crate::transport::instruments::BudgetTerm) -> bool {
    use crate::transport::instruments::BudgetTerm;
    matches!(t, BudgetTerm::Pacer | BudgetTerm::Floor)
}

/// [`IoBridge::stamp_departure`] on the two fields it touches, for a caller
/// that holds a borrow of another one (the departure tracker's callback).
fn stamp_departure_in(
    ledger: &mut crate::transport::transmission_ledger::TransmissionLedger,
    emitter: &mut crate::transport::reliable_emitter::ReliableTileEmitter,
    sampler: &mut crate::transport::delivery_sampler::DeliverySampler,
    pacer_limited: bool,
    wire_seq: u32,
    at: std::time::Instant,
) {
    if ledger.mark_departed(wire_seq, at, emitter.emit_us64(at)) {
        ledger.mark_rate(wire_seq, |bytes, in_flight, dep_idx| {
            sampler.on_departure(at, bytes, in_flight, pacer_limited, dep_idx)
        });
    }
    emitter.on_departed(wire_seq, at);
}
