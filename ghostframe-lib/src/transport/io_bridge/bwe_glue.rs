// SPDX-License-Identifier: AGPL-3.0-or-later
//! Glue between the transport's observations and the bandwidth estimator /
//! adaptation context: quinn path stats, the transmission ledger, receiver
//! feedback and the probe window.
//!
//! Owns, as logic over `IoBridge` fields that stay in `io_bridge.rs`:
//! - the loss signal: `transmission_ledger` expiry (`expire_transmissions`,
//!   `loss_path`, `live_path_rtt`, `select_live_rtt`), `pending_losses`,
//!   `loss_window` and `adaptation_context.loss_rate` (`refresh_loss_rate`);
//! - path-stats sampling (`sample_all_path_stats`,
//!   `apply_path_stats_snapshot`), which writes `adaptation_context`
//!   (`bytes_per_us`, `smoothed_rtt_us`);
//! - the suspension flag (`refresh_suspension`, fed from ACK arrivals);
//! - the probe window lifecycle (`open_probe_window_for_burst`,
//!   `poll_probe_window`, `close_probe_window`, `active_probe`,
//!   `ActiveProbe`);
//! - the record types the estimator is fed with or that summarise ACK latency
//!   (`BweSample`, `TierLatencyStats`, `PassTier`) and the constants that size
//!   them;
//! - the harness-only estimator accessor `bwe_snapshot`.
//!
//! Not here, deliberately: the `BweWrapper` itself (`crate::transport::bwe`);
//! the event loop that drains `bwe_samples_buffer` into the estimator and
//! publishes its snapshot (`IoBridge::run`); the ACK decoding that fills
//! `bwe_samples_buffer` (`ack_dispatch.rs`); and the budget the estimate is
//! turned into (`pacing.rs`).
//!
//! Boundary with `pacing.rs`: pacing reads `adaptation_context.bytes_per_us`
//! (written by `apply_path_stats_snapshot` here) and the estimator snapshot,
//! and while a probe window is open `emit_via_scheduler` replaces the budget
//! with `ActiveProbe::target_rate_bps`. `drain_scheduler_into_quinn` (in
//! `io_bridge.rs`) advances `ActiveProbe::bytes_sent`/`packets_sent`.
//! `apply_path_stats_snapshot` feeds the classifier's view of the path.
//!
//! Must not: compute a per-tick send budget or touch the scheduler or the
//! quinn send buffers.

use super::*;

/// The loss path: the transmission ledger, the departure mirror, the loss confirmer and the
/// verdicts parked until it rules.
pub(super) struct LossPath {
    /// When each datagram left quinn's FIFO for the wire (see
    /// `transport::departure`). Not an instrument: the ledger's loss clock
    /// and the emitter's retransmission timer start from what it stamps.
    pub(super) departures: crate::transport::departure::DepartureTracker,
    /// The connection `departures` mirrors; a different one starts it afresh.
    pub(super) departures_handle: Option<ConnectionHandle>,
    /// The live connection's `black_holes_detected` as last read, and the
    /// bundles it discarded that still await their departure stamp
    /// (`check_black_hole`).
    pub(super) black_holes_seen: u64,
    pub(super) discarded_unstamped: Vec<u32>,
    /// The ledger loss gate (`fec_tx::queue_loss`): which losses are the
    /// stream's own queue's or quinn's, for the adaptive FEC controller.
    pub(super) queue_loss: crate::transport::fec_tx::queue_loss::QueueLossClassifier,
    /// Losses the ledger declared, held until the client's LOSS_REPORT counts
    /// a gap for them (`fec_tx::loss_confirm`). A stall's phantom losses are
    /// never confirmed, so never reach goog_cc.
    pub(super) loss_confirm: crate::transport::fec_tx::loss_confirm::LossConfirmer<PendingLoss>,
    /// Confirmed losses awaiting a feedback report with at least one
    /// acknowledgement to travel in. See the drain site.
    pub(super) pending_losses: Vec<PendingLoss>,
    /// `wire_seq`s acknowledged late this turn while a loss was pending;
    /// drained by `retract_late_acked_losses`.
    pub(super) late_acked: std::collections::HashSet<u32>,
    /// Pending losses withdrawn because the transmission was acknowledged late.
    pub(super) pending_losses_retracted: u64,
    /// Per-transmission accounting. Deliberately not the retransmit cache:
    /// that one is content-scoped and emptied by supersession, which is what
    /// hid most losses from the estimator.
    pub(super) transmission_ledger: crate::transport::transmission_ledger::TransmissionLedger,
    /// Per-transmission delivery-rate samples. Observability only:
    /// nothing reads it to decide anything.
    pub(super) delivery_sampler: crate::transport::delivery_sampler::DeliverySampler,
    /// The ledger's verdicts as a rate: `adaptation_context.loss_rate`.
    pub(super) loss_window: crate::transport::loss_window::LossWindow,
}
use crate::transport::fec_tx::queue_loss::LossClass;
use crate::transport::transmission_ledger::BurstKind;

/// Path RTT of the live (HELLO'd) session only. An unauthenticated or
/// evicted connection must not steer the BWE reference.
/// `None` when there is no live session or its connection is gone.
pub(super) fn select_live_rtt(
    live: Option<ConnectionHandle>,
    rtts: impl Iterator<Item = (ConnectionHandle, std::time::Duration)>,
) -> Option<std::time::Duration> {
    let live = live?;
    rtts.filter(|(h, _)| *h == live).map(|(_, r)| r).min()
}

/// Cap on losses held waiting for an acknowledgement to report them with.
/// Comfortably more than a congested tick produces, and small enough that a
/// session whose acknowledgements never resume cannot accumulate without
/// bound.
pub(super) const MAX_PENDING_LOSSES: usize = 4096;

/// A transmission declared lost whose report has not yet gone to goog_cc. The
/// `wire_seq` is what lets a late acknowledgement withdraw exactly this loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PendingLoss {
    pub(super) wire_seq: u32,
    pub(super) emit_us: u64,
    pub(super) wire_bytes: usize,
    /// It is probe padding, or departed inside a probe window (not only the
    /// drain after it). The window overshoots the link by design and what it
    /// drops says nothing about the rate the link carries, so goog_cc is not
    /// told of it. A datagram that left in the drain is judged as any other.
    pub(super) in_probe_burst: bool,
    /// Where in the burst, and what it carried (measurement).
    pub(super) burst: Option<crate::transport::transmission_ledger::BurstClass>,
    /// What the ledger loss gate makes of it: a loss the stream's own queue (or
    /// quinn's own discard) explains, or one the path dropped. Reported, not
    /// acted on.
    pub(super) class: LossClass,
}

impl LossClass {
    /// Index into the per-class counters (`Ignored` never reaches them: the
    /// peek classes every datagram as queue, local or path).
    fn counter_index(self) -> usize {
        match self {
            LossClass::Queue => 0,
            LossClass::Local => 1,
            LossClass::Path | LossClass::Ignored => 2,
        }
    }
}

/// Outstanding transmissions the ledger will hold. Sized by send rate x round
/// trip rather than session length — roughly 2000 packets/s at 20 Mbps against
/// a round trip measured in hundreds of milliseconds. The cap is a backstop
/// against a peer that stops acknowledging (and, having no time horizon, the
/// only thing that retires the records of a dead tail the probe cannot find
/// content for), not the normal bound.
pub(super) const TRANSMISSION_LEDGER_CAPACITY: usize = 16_384;

/// Visual-importance tier of a CDF53 pass.
/// - Critical: passes 0-3 — LL3 sub-band + first 3 bit-planes. Carry
///   most of the perceived image quality. NACKed aggressively, given
///   priority in the pacer.
/// - Refinement: passes 4-13 — higher-frequency detail. NACKed
///   conservatively, lower priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum PassTier {
    Critical,
    Refinement,
}

pub(super) fn pass_tier(pass_idx: u8) -> PassTier {
    if pass_idx <= crate::transport::reliable_emitter::emission_queue::CRITICAL_PASS_MAX {
        PassTier::Critical
    } else {
        PassTier::Refinement
    }
}

/// Upper bound (ms, exclusive) of each of the first 7 `TierLatencyStats`
/// buckets; the 8th bucket is the open-ended "500ms+" tail. Fixed rather
/// than adaptive: this is a measurement tool, not a tuned production
/// percentile estimator, and tail latency is exactly what pacing is meant to
/// shrink — a mean alone can stay flat while p95 moves, or hide a regression.
const LATENCY_BUCKET_BOUNDS_MS: [u64; 7] = [5, 10, 20, 50, 100, 200, 500];

/// Per-tier ACK round-trip latency accumulator. Populated at the
/// `bwe_samples_buffer` drain site in
/// `run()` from `received_at - server_emit_us` — both timestamps are on
/// the server's own monotonic clock, so this is an emit-to-ACK-receipt
/// round trip, not a one-way delay. See that call site's comment for why
/// `client_arrival_us` (the client-clock field) is not used here.
///
/// Cumulative since bridge construction, mirroring `bytes_emitted_critical`
/// / `bytes_emitted_refinement` — never reset, so the periodic log's values
/// are always "since startup" and a browserless harness reader gets a
/// complete-scene total regardless of when it samples.
#[derive(Debug, Default, Clone, Copy)]
pub struct TierLatencyStats {
    pub count: u64,
    pub sum_us: u64,
    pub max_us: u64,
    /// Counts for buckets `0-5, 5-10, 10-20, 20-50, 50-100, 100-200,
    /// 200-500, 500+` ms, in that order. See `LATENCY_BUCKET_BOUNDS_MS`.
    pub buckets: [u64; 8],
}

impl TierLatencyStats {
    pub(super) fn record(&mut self, latency_us: u64) {
        self.count += 1;
        self.sum_us = self.sum_us.saturating_add(latency_us);
        self.max_us = self.max_us.max(latency_us);
        let latency_ms = latency_us / 1000;
        let bucket = LATENCY_BUCKET_BOUNDS_MS
            .iter()
            .position(|&bound| latency_ms < bound)
            .unwrap_or(LATENCY_BUCKET_BOUNDS_MS.len());
        self.buckets[bucket] += 1;
    }

    /// Mean latency in microseconds, or 0 on an empty accumulator (rather
    /// than dividing by zero) — matching the "zero is a valid, checkable
    /// reading" convention the rest of this module's stats use.
    pub fn mean_us(&self) -> u64 {
        self.sum_us.checked_div(self.count).unwrap_or(0)
    }
}

/// Maximum number of pending BweSample entries the per-tick drain
/// will hold between drains. Sized to comfortably exceed one tick's
/// worth of ACK throughput on a 1920×1080 first-paint burst
/// (~24K passes, ACK batches of ~64 entries → ~376 batches).
pub(super) const BWE_SAMPLES_BUFFER_CAPACITY: usize = 4096;

/// The probe cluster currently being filled, if any. One at
/// a time: a new request replaces this rather than queueing, because two
/// clusters' packets interleaving on the wire would corrupt both
/// measurements, and `ProbeController` does not expect concurrent clusters
/// anyway.
pub(super) struct ActiveProbe {
    pub(super) id: i32,
    /// Target rate for the burst; overrides the pacing budget for ticks
    /// inside the window (see `poll_probe_window`'s call sites) — sending
    /// above the current estimate is the entire point of a probe.
    pub(super) target_rate_bps: u64,
    /// Wall-clock end of the window, from the poll time the request was
    /// observed plus the config's `target_duration`.
    pub(super) ends_at: std::time::Instant,
    /// From the config's `target_probe_count` — see `ProbeRequest`.
    pub(super) min_probes: i64,
    /// From `target_data_rate x target_duration` — see `ProbeRequest`.
    pub(super) min_bytes: i64,
    /// Cumulative tagged bytes so far — goog_cc's `probe_cluster_bytes_sent`
    /// semantics. Advanced once per tagged datagram in
    /// `drain_scheduler_into_quinn`.
    pub(super) bytes_sent: i64,
    /// Cumulative tagged packets so far, for the min-probes check at close.
    pub(super) packets_sent: i64,
    /// When the window opened, for its length at close.
    pub(super) opened_at: std::time::Instant,
    /// An admission pass inside the window ran out of work.
    pub(super) starved: bool,
}

/// One acknowledged transmission, observed at ACK time. Used as input to the
/// per-tier latency histograms and the goog_cc estimator. The server-side
/// times are `u64` microseconds on the emitter's clock; the client's arrival
/// stamp is a wrapped `u16` in ms, and the consumer looks only at *relative*
/// deltas of it, so clock skew is fine.
///
/// `tier` and `received_at` are consumed at the drain site (`run()`) to
/// accumulate `TierLatencyStats`.
#[derive(Debug, Clone, Copy)]
pub(super) struct BweSample {
    /// The transmission's id (its ledger key, `wire_seq`): what goog_cc is
    /// given as the packet's sequence number, so a loss and the
    /// acknowledgements around it are told apart.
    pub(super) wire_seq: u32,
    pub(super) tier: PassTier,
    /// Server-side send time in microseconds on the emitter's clock
    /// (`ReliableTileEmitter::time_base`), taken from the transmission ledger,
    /// so a retransmitted pass reports when it actually went out rather than
    /// when it first did. Full width: the datagram header's `u32` stamp wraps
    /// every 71.6 minutes, this does not.
    pub(super) server_emit_us: u64,
    /// When this transmission left quinn's FIFO for the wire, on the same
    /// clock as `server_emit_us` (the datagram's header carries the earlier
    /// moment it was built). This is the send time the estimator is given
    /// The delay signal measures the path, not the host's queue. The
    /// latency statistics above stay on `server_emit_us` on purpose, so they
    /// keep reporting what the user waited for. `server_emit_us` itself when
    /// the transmission was never stamped (a test, or an acknowledgement that
    /// beat the poll).
    pub(super) depart_us: u64,
    /// The client's receive time, microseconds on its monotonic clock
    /// truncated to 32 bits, echoed back in the ACK's `arrival_us`.
    pub(super) client_arrival_us: u32,
    /// Wire size of this datagram in bytes, summed over its fragments.
    pub(super) size_bytes: u32,
    /// Probe cluster this pass was tagged with at emit time, read off
    /// `CacheEntry::probe` while the entry is still live —
    /// see the extraction site in `dispatch_ack_datagram`. Carried through
    /// unchanged to `AckArrival::probe` so `GoogCcDriver` can build the
    /// `PacedPacketInfo` goog_cc's probe estimator requires. `None` for
    /// the overwhelming majority of ordinary traffic.
    pub(super) probe: Option<crate::transport::reliable_emitter::cache::ProbeTag>,
    /// Wall-clock instant when the ACK arrived (for periodic-drain timing).
    pub(super) received_at: std::time::Instant,
}

impl BweSample {
    /// What the estimator is told of this acknowledgement. Its send time is
    /// when the transmission left quinn's FIFO (`depart_us`), not when it was
    /// built (`server_emit_us`): the delay signal and a probe cluster's send
    /// span should measure the path, not the host's queue.
    pub(super) fn ack_arrival(self) -> crate::transport::bwe::AckArrival {
        crate::transport::bwe::AckArrival {
            wire_seq: self.wire_seq,
            server_emit_us: self.depart_us,
            client_arrival_us: self.client_arrival_us,
            size_bytes: self.size_bytes,
            probe: self.probe,
        }
    }
}

/// How long after a probe window closes the queue it built is still draining,
/// for the loss path's patience (`TransmissionLedger::mark_probe_burst`).
const PROBE_BURST_DRAIN: std::time::Duration = std::time::Duration::from_millis(300);

impl IoBridge {
    /// Open a new probe window if goog_cc requested one
    /// since the last poll, then close the current window once its
    /// duration has elapsed. Called unconditionally from every `run()`
    /// iteration — not only when `bwe_samples_buffer` had something to
    /// drain — because a probe window on an otherwise-idle link (no
    /// further ACKs arriving) must still close on schedule rather than
    /// hang open forever waiting for the next sample.
    ///
    /// `take_probe_request()` only ever returns `Some` in the same tick
    /// `self.rate.bwe.update()` ran (it's populated by `absorb`, which only
    /// runs from inside `update()`), so in practice the "open" half of
    /// this only fires from ticks that also drained `bwe_samples_buffer` —
    /// but polling unconditionally costs nothing and keeps the "close"
    /// half correct regardless.
    /// Claim a pending probe cluster at the instant a drain with real work
    /// is about to run, so the burst it emits lands *inside* the window.
    ///
    /// goog_cc issues its initial ladder on a timer, which for us fires at
    /// session start — before the first frame has been captured. Measured,
    /// those windows opened at t=0 ms and t=4 ms and closed having sent
    /// nothing at all (`packets_sent=0`, not an under-fill), because the
    /// scheduler queue is empty at every tick: tiles are enqueued and
    /// drained inside one call, so no timer-driven observer between ticks
    /// ever sees work waiting. A `drain_for_probe_window_open` helper used
    /// to paper over this by draining on open; it could not work for the
    /// same reason — the queue it drained was always empty — and was
    /// removed along with this change.
    ///
    /// Opening here inverts that. `emit_via_scheduler` already switches its
    /// budget to `probe.target_rate_bps` whenever a window is open (see its
    /// `pre_clamp_budget`), so claiming the request immediately before that
    /// budget is computed means this frame drains *at the probe's rate*
    /// rather than the pacer's — which is what a probe cluster is. No
    /// padding is involved: the bytes are real frame content that was going
    /// to be sent regardless.
    ///
    /// This matters most at startup, where the first frame is a full screen
    /// and therefore the largest natural burst a session ever produces —
    /// the best probe material available, and available exactly when a
    /// fast capacity estimate is worth the most.
    pub(super) fn open_probe_window_for_burst(&mut self, now: std::time::Instant) {
        // An open window is already collecting; never replace it mid-flight.
        if self.rate.active_probe.is_some() {
            return;
        }
        let Some(req) = self.rate.bwe.take_probe_request() else {
            return;
        };
        self.open_probe_cluster(
            now,
            req.id,
            req.target_rate_bps,
            req.duration,
            req.min_probes,
            req.min_bytes,
        );
    }

    /// Open a probe window for cluster `id` now. The cluster is goog_cc's
    /// (`open_probe_window_for_burst`) or ghostframe's own (`h264_rate`).
    pub(super) fn open_probe_cluster(
        &mut self,
        now: std::time::Instant,
        id: i32,
        target_rate_bps: u64,
        duration: std::time::Duration,
        min_probes: i64,
        min_bytes: i64,
    ) {
        tracing::debug!(
            target: LOG_TARGET,
            probe_id = id,
            target_rate_bps,
            duration_ms = duration.as_millis() as u64,
            min_probes,
            min_bytes,
            "bwe: probe cluster window opened"
        );
        // The datagrams that depart in this window and just after it sit in
        // its queue: the loss path's time rule is patient with them.
        self.loss.transmission_ledger.mark_probe_window(
            now,
            now + duration,
            now + duration + PROBE_BURST_DRAIN,
        );
        self.rate.active_probe = Some(ActiveProbe {
            id,
            target_rate_bps,
            ends_at: now + duration,
            min_probes,
            min_bytes,
            bytes_sent: 0,
            packets_sent: 0,
            opened_at: now,
            starved: false,
        });
        // The window must carry the probe, or quinn clips the cluster.
        self.rate.publish_model_window(false);
    }

    /// Close the active probe window once its duration is up.
    ///
    /// Opening moved to `open_probe_window_for_burst` (see its doc comment):
    /// a window opened from this tick-driven poll could — and measurably did
    /// — open at a moment with no work to emit, then close having sent
    /// nothing. Requests therefore sit in `bwe`'s pending queue, bounded by
    /// `MAX_PENDING_PROBE_REQUESTS`, until a drain with real content claims
    /// one. A session that never emits never probes, which is correct: there
    /// is nothing to measure a link with.
    pub(super) fn poll_probe_window(&mut self, now: std::time::Instant) {
        // Padding nobody acknowledged is forgotten on the loop's tick.
        self.wire.reliable_emitter.expire_h264_pad(now);
        let is_due = matches!(&self.rate.active_probe, Some(p) if now >= p.ends_at);
        if is_due {
            let probe = self.rate.active_probe.take().expect("checked Some above");
            self.close_probe_window(probe);
        }
    }

    /// Credit exactly one of `probes_completed` / `probes_abandoned` for a
    /// window that just closed (naturally, at `ends_at`, or early because a
    /// new request replaced it). See `probes_abandoned`'s doc comment for
    /// why under-filling is the expected outcome on an idle link, not a
    /// bug — no padding is ever sent to force completion.
    pub(super) fn close_probe_window(&mut self, probe: ActiveProbe) {
        self.rate.publish_model_window(false);
        let n = self.telemetry.instr.probe_windows_closed as usize;
        if let Some(slot) = self.telemetry.instr.probe_windows.get_mut(n) {
            *slot = crate::transport::instruments::ProbeWindow {
                target_bps: probe.target_rate_bps,
                duration_us: probe
                    .ends_at
                    .saturating_duration_since(probe.opened_at)
                    .as_micros() as u64,
                bytes_sent: probe.bytes_sent.max(0) as u64,
                packets_sent: probe.packets_sent.max(0) as u64,
                starved: probe.starved,
            };
        }
        self.telemetry.instr.probe_windows_closed += 1;
        if probe.packets_sent >= probe.min_probes && probe.bytes_sent >= probe.min_bytes {
            self.rate.probes_completed += 1;
            tracing::debug!(
                target: LOG_TARGET,
                probe_id = probe.id,
                packets_sent = probe.packets_sent,
                bytes_sent = probe.bytes_sent,
                "bwe: probe cluster window completed"
            );
        } else {
            self.rate.probes_abandoned += 1;
            tracing::debug!(
                target: LOG_TARGET,
                probe_id = probe.id,
                packets_sent = probe.packets_sent,
                min_probes = probe.min_probes,
                bytes_sent = probe.bytes_sent,
                min_bytes = probe.min_bytes,
                "bwe: probe cluster window abandoned — under-filled (no \
                 padding is sent; an idle link legitimately under-fills)"
            );
        }
    }

    /// Snapshot of the bandwidth estimator, for the browserless harness.
    ///
    /// Gated the same way as `now_std`: the harness needs to assert on the
    /// estimate, production has no reason to reach in.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn bwe_snapshot(&self) -> crate::transport::bwe::BweSnapshot {
        self.rate.bwe.snapshot()
    }

    /// Recompute `adaptation_context.suspended` from the detector at `now`
    /// and, when it changed, push the context to the classifier. Called after
    /// ACKs are applied and once per tick, so the 200 ms hold also lapses.
    pub(super) fn refresh_suspension(&mut self, now: std::time::Instant) {
        let suspended = self.mode.suspension.is_suspended(self.bwe_ms(now) * 1000);
        if self.mode.adaptation_context.suspended != suspended {
            self.mode.adaptation_context.suspended = suspended;
            self.mode.adaptation_context.last_update_seq =
                self.mode.adaptation_context.last_update_seq.wrapping_add(1);
            self.mode
                .classifier
                .set_adaptation_context(self.mode.adaptation_context);
        }
    }

    /// Withdraw the pending loss of every transmission that has since been
    /// acknowledged late, one pass over `pending_losses` per call.
    ///
    /// A loss declared in a turn with no live acknowledgement waits in
    /// `pending_losses` for the next one. If the "lost" datagram turns up in
    /// the meantime it did not get lost, and reporting it to goog_cc would
    /// feed the loss-based estimator a loss that never happened. A loss
    /// that has already been handed to goog_cc cannot be taken back, and
    /// stays reported. The retracted transmission is deliberately fed to the
    /// estimator as neither lost nor delivered: its arrival time reflects the
    /// stall, not the path.
    ///
    /// `late_acked` is cleared unconditionally, so it is bounded by one turn's
    /// acknowledgements however long nothing is flushed.
    pub(super) fn retract_late_acked_losses(&mut self) {
        if self.loss.late_acked.is_empty() {
            return;
        }
        let before = self.loss.pending_losses.len();
        let late = std::mem::take(&mut self.loss.late_acked);
        self.loss
            .pending_losses
            .retain(|l| !late.contains(&l.wire_seq));
        self.loss.pending_losses_retracted += (before - self.loss.pending_losses.len()) as u64;
    }

    /// Declare lost what the acknowledgements received so far put out of
    /// contention (packet and time threshold, RFC 9002 section 6.1), queue one
    /// retransmission for each whose content is still current, and bring the
    /// loss rate up to date.
    ///
    /// This is the complete loss signal: it does not care whether the content
    /// was superseded, which is precisely what NACK- and RTO-derived signals
    /// could not see. It is not a time horizon: a 3 x RTT horizon would declare
    /// a loss for anything the clock called overdue, whether the path was
    /// dropping or only queueing.
    pub(super) fn expire_transmissions(&mut self, now: std::time::Instant) {
        let record_retx = self.trace_active_fast();
        let table = &self.fec.block_table;
        let out = crate::transport::loss_path::detect(
            &mut self.loss.transmission_ledger,
            &mut self.wire.reliable_emitter,
            now,
            |b| table.protected_block(b),
            record_retx,
        );
        self.fec.block_tx.protected_timer_suppressed += out.protected_suppressed;
        self.telemetry.instr.losses_declared += out.lost.len() as u64;
        self.telemetry.instr.loss_retx_requested += out.retx_queued;
        self.note_h264_verdicts(&out.lost, now);
        if record_retx {
            for (wire_seq, tx, reason) in &out.lost {
                self.note_trace_loss_verdict(*wire_seq, tx, *reason);
            }
            self.note_trace_retx_events(&out.retx_events);
        }
        for (wire_seq, tx, _reason) in out.lost {
            self.report_loss(wire_seq, tx);
        }
        self.refresh_loss_rate(now);
    }

    /// Map one lost transmission's records onto trace frames and queue a
    /// `LOSS` event for each with the verdict's wire reason.
    fn note_trace_loss_verdict(
        &mut self,
        wire_seq: u32,
        tx: &crate::transport::transmission_ledger::Transmission,
        reason: crate::transport::transmission_ledger::LossReason,
    ) {
        use crate::transport::transmission_ledger::LossReason;
        use ghostframe_protocol::trace::{TRACE_LOSS_PACKET, TRACE_LOSS_PTO, TRACE_LOSS_TIME};
        let code = match reason {
            LossReason::Packet => TRACE_LOSS_PACKET,
            LossReason::Time => TRACE_LOSS_TIME,
            LossReason::Pto => TRACE_LOSS_PTO,
        };
        for (_, content) in tx.records() {
            if let Some(frame_seq) = Self::trace_content_frame(content) {
                self.note_trace_loss(frame_seq, wire_seq, code);
            }
        }
    }

    /// Map queued retransmissions onto trace frames and queue `RETRANSMIT`
    /// events with their trigger cause.
    fn note_trace_retx_events(&mut self, events: &[crate::transport::loss_path::RetxEvent]) {
        use crate::transport::reliable_emitter::RetxCause;
        use ghostframe_protocol::trace::{TRACE_RETX_HANDOFF, TRACE_RETX_LOSS, TRACE_RETX_PROBE};
        for ev in events {
            let Some(frame_seq) = Self::trace_content_frame(ev.content) else {
                continue;
            };
            let cause = match ev.cause {
                RetxCause::Loss => TRACE_RETX_LOSS,
                RetxCause::Probe => TRACE_RETX_PROBE,
                RetxCause::Handoff => TRACE_RETX_HANDOFF,
            };
            self.note_trace_retransmit(frame_seq, Some(ev.origin), cause);
        }
    }

    /// Feed one loss verdict to the estimators: the pending list (flushed to
    /// goog_cc with the next acknowledgement) and the sender-side loss window.
    fn report_loss(
        &mut self,
        wire_seq: u32,
        tx: crate::transport::transmission_ledger::Transmission,
    ) {
        // Read before the verdict, which consumes a local mark. Needs the
        // acknowledgement tracking, which runs whatever the FEC mode.
        let class = self
            .loss
            .queue_loss
            .peek_class(wire_seq, self.bwe_ms(now_std()));
        if self.fec.fec_adapt.is_some() {
            let now_ms = self.bwe_ms(now_std());
            self.loss
                .queue_loss
                .on_verdict(wire_seq, !tx.records.is_empty(), now_ms);
        }
        // The loss is reported against the moment the datagram went out, the
        // same clock the acknowledgements' send times are on, not the moment
        // it was built.
        let burst = self.loss.transmission_ledger.probe_burst_class(wire_seq);
        // Withheld from goog_cc: probe padding, and whatever departed inside
        // the window itself. A datagram that left only in the drain after it
        // is judged as any other.
        let in_probe_burst = burst.is_some_and(|b| b.in_window || b.kind == BurstKind::Pad);
        let loss = PendingLoss {
            wire_seq,
            emit_us: tx.depart_us.unwrap_or(tx.emit_us),
            wire_bytes: tx.wire_bytes,
            in_probe_burst,
            burst,
            class,
        };
        // Held until the client's report counts a gap for it.
        let now_ms = self.bwe_ms(now_std());
        let newest = self.loss.transmission_ledger.newest_recorded();
        if let Some(l) = self
            .loss
            .loss_confirm
            .on_verdict(wire_seq, loss, now_ms, newest)
        {
            self.confirm_loss(l);
        }
        self.loss
            .loss_window
            .record(tx.emit_us as u32, true, tx.records.len() as u32);
        // CONTENT_REJECTED may still name it once its tombstone is gone.
        self.wire.recent_bundles.remember(wire_seq, &tx);
    }

    /// The client counted a gap for this loss: it goes to goog_cc.
    fn confirm_loss(&mut self, l: PendingLoss) {
        self.telemetry.instr.loss_class_confirmed[l.class.counter_index()] += 1;
        self.loss.pending_losses.push(l);
    }

    /// A LOSS_REPORT reached `last_bundle_seq` and counted `gaps` gaps: the
    /// held losses it confirms go to goog_cc.
    pub(super) fn confirm_losses_from_report(&mut self, last_bundle_seq: u32, gaps: u16) {
        let now_ms = self.bwe_ms(now_std());
        for l in self
            .loss
            .loss_confirm
            .on_report(last_bundle_seq, gaps, now_ms)
        {
            self.confirm_loss(l);
        }
    }

    /// Drop the losses no report confirmed in time: phantoms, which goog_cc
    /// is never told of.
    pub(super) fn expire_unconfirmed_losses(&mut self) {
        let now_ms = self.bwe_ms(now_std());
        self.expire_unconfirmed_losses_at(now_ms);
    }

    /// [`Self::expire_unconfirmed_losses`] at `now_ms` on the BWE clock.
    pub(super) fn expire_unconfirmed_losses_at(&mut self, now_ms: u64) {
        if self.loss.loss_confirm.is_idle() {
            return;
        }
        let newest = self.loss.transmission_ledger.newest_recorded();
        for l in self.loss.loss_confirm.expire(now_ms, newest) {
            self.telemetry.instr.loss_class_unconfirmed[l.class.counter_index()] += 1;
        }
    }

    /// Declare `wire_seqs` lost as a verdict would, for a test that is about
    /// what a loss does afterwards, not about finding one.
    #[cfg(test)]
    pub(crate) fn declare_lost_for_test(&mut self, wire_seqs: &[u32]) {
        for ws in wire_seqs {
            if let Some(tx) = self.loss.transmission_ledger.declare_lost_by_pto(*ws) {
                self.telemetry.instr.losses_declared += 1;
                self.report_loss(*ws, tx);
            }
        }
    }

    /// Run the probe timeout if it is due (see `loss_path::probe`).
    pub(super) fn poll_pto(&mut self, now: std::time::Instant) {
        let record_retx = self.trace_active_fast();
        let table = &self.fec.block_table;
        let Some(out) = crate::transport::loss_path::probe(
            &mut self.loss.transmission_ledger,
            &mut self.wire.reliable_emitter,
            now,
            |b| table.protected_block(b),
            record_retx,
        ) else {
            return;
        };
        self.fec.block_tx.protected_timer_suppressed += out.protected_suppressed;
        self.fec.block_tx.pto_repair_asks += out.repair_asks.len() as u64;
        let mut actions = Vec::new();
        for block in &out.repair_asks {
            actions.extend(self.fec.block_table.on_pto(*block));
        }
        self.fec.block_tx.pto_repair_rows += actions.len() as u64;
        self.fec.block_tx.cause = block_tx::RowCause::Pto;
        self.execute_block_actions(actions);
        self.fec.block_tx.cause = block_tx::RowCause::Other;
        self.telemetry.instr.pto_probes_requested += out.retx_queued;
        self.telemetry.instr.losses_declared += out.lost.len() as u64;
        self.h264.stats.tx_forgotten += out.forgotten_h264_records;
        self.note_h264_verdicts(&out.lost, now);
        if record_retx {
            for (wire_seq, tx, reason) in &out.lost {
                self.note_trace_loss_verdict(*wire_seq, tx, *reason);
            }
            self.note_trace_retx_events(&out.retx_events);
        }
        for (wire_seq, tx, _reason) in out.lost {
            self.report_loss(wire_seq, tx);
        }
        self.refresh_loss_rate(now);
    }

    /// Re-read the sender-side loss rate and, if it moved, push it to the
    /// classifier. Called once per loop turn, so it also runs while nothing
    /// is being sent, which is what lets a held measurement lapse.
    fn refresh_loss_rate(&mut self, now: std::time::Instant) {
        let rate = self
            .loss
            .loss_window
            .rate(self.wire.reliable_emitter.emit_us(now));
        if rate == self.mode.adaptation_context.loss_rate {
            return;
        }
        self.mode.adaptation_context.loss_rate = rate;
        self.mode.adaptation_context.last_update_seq =
            self.mode.adaptation_context.last_update_seq.wrapping_add(1);
        self.mode
            .classifier
            .set_adaptation_context(self.mode.adaptation_context);
    }

    /// Compute `bytes_per_us` from a `(cwnd_bytes, smoothed_rtt_us)` snapshot,
    /// mirror into `adaptation_context`, bump `last_update_seq`, push to
    /// classifier. Pure function of the two inputs — exposed for unit tests
    /// so `sample_all_path_stats` can stay thin. `rtt <= 0` is a no-op.
    /// Seed the transmission ledger so a test can acknowledge content by
    /// naming a transmission, the way the wire does.
    ///
    /// Production records these from `ReliableTileEmitter::take_transmissions`
    /// because `wire_seq` is allocated in there. A test that hand-builds an
    /// ACK has no emitter run behind it, so it declares the mapping directly.
    #[cfg(test)]
    pub(crate) fn seed_transmission_for_test(
        &mut self,
        wire_seq: u32,
        key: crate::transport::reliable_emitter::EmitKey,
    ) {
        self.loss.transmission_ledger.record(
            wire_seq,
            now_std(),
            crate::transport::transmission_ledger::Transmission {
                emit_us: 0,
                wire_bytes: 1200,
                records: smallvec::smallvec![(wire_seq, key.into())],
                depart_us: None,
                dep_idx: None,
                info_at: Default::default(),
            },
        );
    }

    /// quinn's measured path RTT for the HELLO'd connection. Gives the
    /// goog_cc estimator a plausibility reference.
    pub(super) fn live_path_rtt(&self) -> Option<std::time::Duration> {
        select_live_rtt(
            self.sessions.last_hello_from,
            self.server
                .connections
                .iter()
                .map(|(h, c)| (*h, c.stats().path.rtt)),
        )
    }

    /// Publish the classifier's view of the path from one smoothed RTT: the
    /// rate is the estimate (`model_rate_bytes_per_s`), which quinn's window
    /// is derived from, so `cwnd / srtt` would say nothing the estimate does
    /// not. Ignores a non-positive RTT.
    pub(crate) fn apply_path_stats_snapshot(&mut self, smoothed_rtt_us: f32) {
        if smoothed_rtt_us <= 0.0 {
            return;
        }
        let bytes_per_us = (self.rate.model_rate_bytes_per_s() / 1e6) as f32;
        // The raw estimate itself, not the probe-inclusive model rate. The
        // frame-mode rules and the headroom guard do not read it directly:
        // they read `capacity_bps` below (the capacity tracker's validated
        // rate, equal to this estimate until the first feedback).
        let snap = self.rate.bwe.snapshot();
        let bwe_estimate_bps = snap.bitrate_bps;
        // Capacity is the estimate until the first feedback has been seen.
        let capacity_bps = self
            .rate
            .model
            .capacity
            .capacity_bps()
            .unwrap_or(bwe_estimate_bps);
        // The estimate counts as measured once it has left its initial value
        // and a feedback sample has arrived since the session reset.
        #[cfg_attr(
            not(any(test, feature = "test-loss-injection")),
            allow(unused_mut, reason = "only the test-loss-injection build reassigns it")
        )]
        let mut estimate_known = snap.bitrate_bps != crate::transport::bwe::BweWrapper::INITIAL_BPS
            && snap.samples_seen > self.rate.bwe_samples_at_session_reset;
        // The test override replaces the *classifier's* view of the headroom.
        #[cfg(any(test, feature = "test-loss-injection"))]
        let (bytes_per_us, bwe_estimate_bps, capacity_bps) =
            match self.hooks.loss.test_force_bytes_per_us {
                Some(forced) => {
                    // A pinned rate stands for a measured one.
                    estimate_known = true;
                    let forced_bps = (f64::from(forced) * 8e6) as u64;
                    (forced, forced_bps, forced_bps)
                }
                None => (bytes_per_us, bwe_estimate_bps, capacity_bps),
            };
        self.mode.adaptation_context.bytes_per_us = bytes_per_us;
        self.mode.adaptation_context.bwe_estimate_bps = bwe_estimate_bps;
        self.mode.adaptation_context.capacity_bps = capacity_bps;
        self.mode.adaptation_context.restart_span = self.rate.model.capacity.in_restart_span();
        self.mode.adaptation_context.estimate_known = estimate_known;
        self.mode.adaptation_context.smoothed_rtt_us = smoothed_rtt_us;
        self.mode.adaptation_context.last_update_seq =
            self.mode.adaptation_context.last_update_seq.wrapping_add(1);
        self.mode
            .classifier
            .set_adaptation_context(self.mode.adaptation_context);
    }

    /// `at` in ms on the bridge's own clock (`bwe_epoch`).
    pub(super) fn bwe_ms(&self, at: std::time::Instant) -> u64 {
        at.saturating_duration_since(self.rate.bwe_epoch)
            .as_millis() as u64
    }

    /// Read the live smoothed RTT from the HELLO'd connection and feed it to
    /// `apply_path_stats_snapshot`. Called once per tick from `run()`.
    pub(super) fn sample_all_path_stats(&mut self) {
        // Only the HELLO'd session's path feeds the classifier: an
        // unauthenticated connection must not steer bandwidth estimates.
        let rtt_us = self
            .sessions
            .last_hello_from
            .and_then(|h| self.server.connections.get(&h))
            .map(|conn| conn.stats().path.rtt.as_secs_f32() * 1_000_000.0);
        if let Some(rtt_us) = rtt_us {
            self.apply_path_stats_snapshot(rtt_us);
        }
        self.refresh_suspension(now_std());
        self.rate.model_note_persistent_congestion();
        self.update_transport_probe();
    }
}
