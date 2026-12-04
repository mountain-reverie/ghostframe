// SPDX-License-Identifier: AGPL-3.0-or-later
//! The admission rate, the depth gate's inputs, and the pass that feeds quinn.
//!
//! Owns, as logic over `IoBridge` fields that stay in `io_bridge.rs`:
//! - the rate: the estimate, the probe override and `tick_budget_floor`,
//!   folded into one bytes-per-second figure by `admission_rate`;
//! - the admission pass `pump_admission`, which refills the bucket from that
//!   rate, serves the byte classes in strict priority against it and stops at
//!   the depth gate (the arithmetic is in `transport::admission`);
//! - `refill_after_drain`, which runs the pass again after quinn has emptied
//!   its queue, so that quinn is not left idle between turns;
//! - `emit_via_scheduler`, the frame-time entry into the pass;
//! - the stuck-entry sweep (`sweep_stuck_entries`, `STUCK_ENTRY_AGE`,
//!   `STUCK_SWEEP_EVERY_TICKS`);
//! - `priority_retry_after` and the harness setter `set_tick_budget_floor_bytes`.
//!
//! Boundary with `bwe_glue.rs`: this file consumes the estimator (the
//! `bwe.snapshot()` samples count and `pacer_rate_bps`) and the probe window
//! (`active_probe.target_rate_bps` replaces the rate while a window is open)
//! but does not manage the window. It hands the estimator one thing, at the
//! end of every pass: the bucket's cumulative grant and spend
//! (`bwe.note_admission`), which the estimate ceiling reads to tell a
//! rate-limited sender from one with nothing to send.
//! `emit_via_scheduler` straddles the two (it calls
//! `open_probe_window_for_burst`) and is left here whole.
//!
//! Must not: decode ACKs or feedback, update the loss signal, or decide session lifetime.

use super::*;

/// The rate side: the bandwidth estimator and its samples, the probes, the admission bucket and
/// the model controller glue. Moved out of `IoBridge` as it was (LD-1 P1d); the logic over it
/// stays in `pacing.rs`, `bwe_glue.rs` and `model_glue.rs`.
pub(super) struct RateCtl {
    /// Reference instant for `BweSample::server_emit_us`. Arbitrary but
    /// stable for the session — the estimator uses deltas only.
    pub(super) bwe_epoch: std::time::Instant,
    /// Lower bound applied to the admission rate; `None` derives it from the
    /// live MTU (`tick_budget_floor`).
    ///
    /// A field rather than a bare constant because a flat floor is not a
    /// neutral safety net: 256 KiB per 33.3 ms tick is 7.86 MB/s, so a floor
    /// that size dominates the estimate on every link this system serves.
    /// Varying the floor is how a test overdrives the path on purpose.
    pub(super) tick_budget_floor_bytes: Option<usize>,
    /// The one admission bucket every byte class is billed against. See
    /// `transport::admission`.
    pub(super) admission: crate::transport::admission::AdmissionBucket,
    /// The depth gate's parameters, set by each admission pass. `None` until
    /// the first pass, which leaves the gate open (a bridge driven directly,
    /// without a pass, sends as it always did).
    pub(super) gate: Option<GateParams>,
    /// When admission next has something it can do without any new input:
    /// the instant the bucket affords the datagram it is holding back. The
    /// loop's timer arm sleeps to the earliest of this and the QUIC timer.
    pub(super) admission_wake: Option<std::time::Instant>,
    /// The model controller's glue: the rate the window must carry, the
    /// idle-restart policy and the persistent-congestion notice.
    pub(super) model: model_glue::ModelGlue,
    /// The term that set the admission rate at the last pass: tags the next
    /// departures for the sampler (pacer-limited samples are not the path).
    pub(super) last_admission_term: BudgetTerm,
    /// Rolling buffer of one-way-delay samples derived from ACK
    /// envelopes (Phase 1 Task 5). Drained periodically into the Bwe
    /// estimator (Task 8) and into per-tier `TierLatencyStats` (BWE Stage
    /// 2.0). Bounded by `BWE_SAMPLES_BUFFER_CAPACITY`; under high ACK
    /// load excess samples are dropped (the consumer doesn't need
    /// every single sample for a useful estimate).
    pub(super) bwe_samples_buffer: Vec<BweSample>,
    /// `bwe` samples seen when the current session was reset; `estimate_known`
    /// needs one more.
    pub(super) bwe_samples_at_session_reset: u64,
    /// Bandwidth-estimator wrapper. Phase 1: runs in PASSIVE mode — we
    /// feed it ACK arrivals and read its estimate for the periodic log,
    /// but the estimate doesn't drive emission yet. Phase 2 will plug
    /// `bwe.snapshot().bitrate_bps` into the pacer.
    pub(super) bwe: crate::transport::bwe::BweWrapper,
    /// The probe cluster window currently open (BWE Stage 2.4), if any. See
    /// `ActiveProbe`'s doc comment and `poll_probe_window`.
    pub(super) active_probe: Option<ActiveProbe>,
    /// Cumulative count of probe windows that closed having met both
    /// `min_probes` and `min_bytes` (BWE Stage 2.4). Paired with
    /// `probes_abandoned` — exactly one of the two increments per closed
    /// window, in `poll_probe_window`'s `close_probe_window`.
    pub(super) probes_completed: u64,
    /// Cumulative count of probe windows that closed *without* meeting
    /// both thresholds. Per the design's "No padding" section, this is the
    /// **expected** outcome on an idle link — the server never generates
    /// filler to complete a probe, so an under-filled window is discarded
    /// by goog_cc's own estimator (`probe_bitrate_estimator.rs:137`) and
    /// silently means nothing without this counter. A non-zero rate here
    /// alongside genuine encoder/scheduler backlog (not just idle gaps)
    /// would indicate probing is broken rather than merely unexercised.
    pub(super) probes_abandoned: u64,
    /// Wall-clock instant of the previous periodic-log tick. None until
    /// the first log fires.
    pub(super) bwe_log_last_at: Option<std::time::Instant>,
}
use crate::transport::admission::{depth_target, pull_in_priority, AdmitClass};
use crate::transport::departure::fifo_bytes;
use crate::transport::instruments::BudgetTerm;

// ---------------------------------------------------------------------------
// The admission rate
// ---------------------------------------------------------------------------
// The rate was a budget per scheduler tick, spent once per call, with a
// fixed 33 ms slice whatever the call interval, a multiplier that backed off
// when quinn refused a datagram (it never does: the send buffer is 16 MiB),
// and a give-back that billed retransmission at half price. It is now a
// rate: bytes per second, refilled by elapsed time into one bucket that every
// byte class is billed against. The numbers it is built from are unchanged.

/// The tick the rate is expressed over. The scheduler's own cadence is a 30 fps
/// capture; the rate is `per-tick bytes / tick`.
pub(crate) const SCHEDULER_TICK_INTERVAL_US: f64 = 33_333.0;

/// Rate floor, in datagrams per tick rather than bytes.
///
/// This was a flat 256 KiB, which is 7.86 MB/s at a 33.3 ms tick: the
/// bandwidth-derived term only overtook the floor above ~70 Mbit/s -- above
/// every link this system serves. The rate was therefore a constant, and slow
/// links were overdriven by up to ~12x. Measured cost of that on a saturating
/// 60x34 scene: 511,473 retransmit attempts and an emitter queue 389,053 deep
/// at 5 Mbit, and 1,213,785 retransmits on a 5 -> 50 Mbit step-up.
///
/// The floor's only legitimate job is to keep the rate above a single
/// datagram per tick, so a tile can always make progress even when the
/// estimate is pessimistic or not yet established. Everything above that
/// belongs to the estimate. See `docs/specs/blocked-path-redesign.md`.
const SCHEDULER_TICK_BUDGET_FLOOR_DATAGRAMS: usize = 1;

/// Datagram size assumed when no session is connected yet, so the floor is
/// defined before `compute_max_datagram_size` has a live connection to read.
const SCHEDULER_TICK_BUDGET_FLOOR_FALLBACK_BYTES: usize = 1_200;

/// Fewest tokens an admission pass will start pulling new work with: about a
/// quarter of a datagram. A pass that pulled with less would only build a
/// datagram it could not yet afford and hold it, with its timer running.
const MIN_PULL_BYTES: usize = 300;

/// The fixed part of a tile datagram's wire size beyond its payload: the
/// datagram header and the tile header. The WebTransport framing is added on
/// top, per session.
const TILE_DATAGRAM_HEADERS: usize =
    crate::transport::protocol::DATAGRAM_HEADER_SIZE + crate::transport::protocol::TILE_HEADER_SIZE;

/// Most passes one `pump_admission` call makes before it stops. Each pass
/// admits up to `D_target` and the bucket holds a few passes' worth, so this
/// is a backstop against a livelock, not a limit anything reaches.
const MAX_PASSES_PER_PUMP: usize = 64;

/// Most pump/drain rounds `refill_after_drain` makes in one turn. A round
/// spends tokens, and the bucket never holds more than a burst.
const MAX_REFILL_ROUNDS: usize = 256;

/// How long an entry may keep retransmitting before it is retired and its
/// content re-sent fresh instead.
///
/// The retransmit cache is unbounded and 0aa97de deliberately removed the
/// attempt cap, because a cap of 4 firings abandoned passes that were still
/// legitimately in flight. That was the right call, but it left no aggregate
/// bound at all: with backoff capped at `RTO_BACKOFF_MAX` (5 s), every entry
/// that never gets acknowledged costs one retransmit every 5 s forever.
/// Measured in the field on a daemon up two hours: 2697 pending entries
/// producing 549 retransmits/s, which is what `cache_pending / 5 s` predicts to
/// within 2%. That traffic exceeded the whole send budget, and since the
/// scheduler admits by cost (solid 0.05 us, palRLE 8 us, CDF 5/3 90 us) the
/// cheap codecs still fit while CDF 5/3 emitted nothing at all — the client
/// received flat-colour tiles and no detail, indefinitely.
///
/// 30 s is chosen to be unambiguous rather than tight. The cache legitimately
/// holds tens of thousands of entries during a first-paint burst over a
/// high-RTT link, so a size threshold would fire on healthy traffic; an age
/// threshold does not. Nothing that is still plausibly in flight is 30 s old,
/// and a payload that age is a stale snapshot regardless — re-encoding beats
/// retransmitting it.
const STUCK_ENTRY_AGE: std::time::Duration = std::time::Duration::from_secs(30);

/// Ticks between stuck-entry sweeps. The sweep scans the whole cache, which is
/// large exactly when it matters, so it does not belong on every tick.
const STUCK_SWEEP_EVERY_TICKS: u32 = 30;

/// The token rate that carries `countable_bps` of the bytes goog_cc counts,
/// given the payload fraction (countable bytes per token billed). The fraction
/// is clamped to `[0.5, 1.0]`: a reading outside it is a window that straddled
/// a burst of control traffic, and more than every token carrying payload is
/// not possible.
pub(super) fn countable_to_token_bps(countable_bps: u64, payload_fraction: f64) -> u64 {
    (countable_bps as f64 / payload_fraction.clamp(0.5, 1.0)) as u64
}

/// Why a drain of the emission queue stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    /// Everything built has been handed to quinn.
    Empty,
    /// quinn's FIFO already holds `D_target`.
    Depth,
    /// The bucket cannot afford the next datagram.
    Tokens,
    /// quinn refused a datagram: its buffer is full.
    Rejected,
}

/// What the depth gate is checked against, set by each admission pass.
#[derive(Debug, Clone, Copy)]
pub(super) struct GateParams {
    /// `D_target`, bytes.
    pub(super) d_target: usize,
}

/// The shortest wait the loop is woken for when the bucket is empty:
/// `max(1 ms, one datagram at the rate)`. A wake for less than a datagram's
/// worth of tokens finds the pass unable to send, sets the same wake again,
/// and spins the loop; at 1 ms the loop does at most 1,000 passes a second
/// however high the rate.
pub(super) fn token_wake_floor(mtu: usize, rate: f64) -> std::time::Duration {
    let datagram = if rate > 0.0 {
        std::time::Duration::try_from_secs_f64(mtu as f64 / rate).unwrap_or_default()
    } else {
        std::time::Duration::ZERO
    };
    datagram.max(std::time::Duration::from_millis(1))
}

/// The rate admission runs at and the term that set it.
pub(super) struct AdmissionRate {
    pub(super) bytes_per_sec: f64,
    pub(super) term: BudgetTerm,
}

/// What one admission pass did.
#[derive(Default)]
pub(super) struct PumpOutcome {
    pub(super) stats: FrameSendStats,
    /// Wire bytes and tile count the scheduler gave this pass.
    pub(super) scheduler_bytes: usize,
    pub(super) scheduler_count: usize,
    /// Datagrams quinn accepted during the pass, whatever their class.
    pub(super) admitted: usize,
}

impl IoBridge {
    /// Payload bytes quinn's datagram queue holds for the live session, or
    /// `None` with no live session: quinn's own reading ([`fifo_bytes`])
    /// less its per-datagram overhead for the datagrams the departure
    /// tracker mirrors (quinn `datagrams.rs`).
    pub(super) fn live_fifo_depth(&mut self) -> Option<usize> {
        #[cfg(test)]
        if let Some(d) = self.hooks.test.forced_fifo_depth_for_test {
            return Some(d);
        }
        let capacity = self.server.datagram_send_buffer();
        let handle = self.live_send_handle()?;
        let conn = self.server.connections.get_mut(&handle)?;
        let held = fifo_bytes(capacity, conn.datagrams().send_buffer_space()) as u64;
        Some(self.fifo_payload(handle, held) as usize)
    }

    /// The payload bytes in a FIFO of `held` memory ([`fifo_bytes`]) on
    /// `handle`'s connection: quinn's overhead for each datagram the departure
    /// tracker mirrors is taken off. A tracker that describes another
    /// connection says nothing about this one. A datagram quinn holds that the
    /// tracker does not (the eviction notice sent just before a session is
    /// forgotten) reads as its overhead too many, never too few.
    pub(super) fn fifo_payload(&self, handle: ConnectionHandle, held: u64) -> u64 {
        if self.loss.departures_handle == Some(handle) {
            self.loss.departures.queued_payload(held)
        } else {
            held
        }
    }

    /// The WebTransport framing the live session adds to every datagram.
    pub(super) fn live_framing_len(&self) -> usize {
        self.live_send_handle()
            .and_then(|h| self.sessions.wt_sessions.get(&h))
            .map_or(1, |wt| wt.datagram_framing_len())
    }

    /// One datagram on the wire, framing included: the floor of `D_target`
    /// and the size the bucket is sized for.
    fn wire_mtu(&self) -> usize {
        self.wire
            .last_max_datagram_size
            .unwrap_or(SCHEDULER_TICK_BUDGET_FLOOR_FALLBACK_BYTES)
            + Self::WT_VARINT_OVERHEAD
    }

    /// The rate admission runs at, bytes per second, and which input set it
    /// (D1 design A, the model controller):
    ///
    /// ```text
    /// R = max( probe_target / f, E / f, one datagram per tick )
    /// ```
    ///
    /// * `E` is the estimate (goog_cc's loss-based target, bounded by the
    ///   estimate ceiling while the sender is saturated) and `probe_target` a
    ///   probe window's rate while one is open, zero otherwise.
    /// * `f` is the payload fraction (`BweSnapshot::payload_fraction`, 0.8 to
    ///   0.9 here): the countable share of the bytes the bucket bills. `E` and
    ///   `probe_target` are rates of the bytes goog_cc counts; the bucket
    ///   bills framing and control datagrams too, so the token rate
    ///   that carries a countable rate is that rate over `f`.
    ///
    /// There is no `cwnd / srtt` term: quinn's window is derived from this
    /// same `R`, so it cannot disagree with it. The floor is the one thing
    /// under it, a datagram a tick, so a tile can always make progress.
    pub(super) fn admission_rate(&self) -> AdmissionRate {
        let tick_s = SCHEDULER_TICK_INTERVAL_US / 1_000_000.0;
        let snap = self.rate.bwe.snapshot();
        let est = countable_to_token_bps(snap.bitrate_bps, snap.payload_fraction) as f64 / 8.0;
        let probe = self.rate.active_probe.as_ref().map_or(0.0, |p| {
            countable_to_token_bps(p.target_rate_bps, snap.payload_fraction) as f64 / 8.0
        });
        let floor = self.tick_budget_floor() as f64 / tick_s;
        let term = if probe > est && probe >= floor {
            BudgetTerm::Probe
        } else if floor > est.max(probe) {
            BudgetTerm::Floor
        } else {
            // The estimate sets the rate (`Pacer`: goog_cc's).
            BudgetTerm::Pacer
        };
        AdmissionRate {
            bytes_per_sec: est.max(probe).max(floor),
            term,
        }
    }

    /// Whether admission is holding work it has not been able to send: a
    /// datagram built and waiting, a client request or a timer due, or tiles
    /// in the scheduler. A scheduler with no frame identity to tag its work
    /// with has nothing it can send.
    pub(super) fn admission_backlog(&self, now: std::time::Instant) -> bool {
        self.wire.reliable_emitter.emission_queue_len() > 0
            || self.wire.reliable_emitter.pending_nack_count() > 0
            || self.wire.reliable_emitter.pending_loss_count() > 0
            || self.wire.reliable_emitter.pto_due(now)
            || !self.fec.pending_repairs.is_empty()
            || (self.tile.last_drain_frame_context.is_some()
                && self.tile.scheduler.has_pending_work())
    }

    /// One admission pass: refill the bucket, then serve the classes in
    /// strict priority until the depth gate, the bucket or the work runs out.
    ///
    /// The order inside a pass is the priority order: NACK repair, then the
    /// timer's retransmissions, then the scheduler (critical tier before
    /// refinement), each against what the ones before left.
    ///
    /// Work that cannot be admitted stays where it was built: in the
    /// scheduler (where a newer frame supersedes it), in the NACK list or in
    /// the timer wheel. Nothing is built that cannot be sent in the same
    /// pass, bar the datagram that crosses the bound, because a built
    /// datagram has a wire_seq and a running timer.
    pub(super) fn pump_admission(&mut self) -> PumpOutcome {
        let now = now_std();
        let mut out = PumpOutcome::default();
        self.model_before_admission(now);
        let rate = self.admission_rate();
        let mtu = self.wire_mtu();
        let framing = self.live_framing_len();
        self.rate.admission.refill(now, rate.bytes_per_sec, mtu);
        let d_target = depth_target(rate.bytes_per_sec, mtu);
        self.rate.gate = Some(GateParams { d_target });
        {
            let a = &mut self.telemetry.instr.admission;
            a.pumps += 1;
            a.d_target_last = d_target as u64;
            a.mtu = mtu as u64;
            a.d_target_max = a.d_target_max.max(d_target as u64);
        }
        self.telemetry.instr.budget.note_rate(rate.term);
        self.rate.last_admission_term = rate.term;
        self.tile
            .scheduler
            .set_item_overhead(TILE_DATAGRAM_HEADERS + framing);
        self.wire.reliable_emitter.set_wire_overhead(framing);

        let admitted_before = self.telemetry.instr.admission.datagrams_admitted;
        // What an earlier pass built and could not send goes first.
        let mut stop = self.drain_reliable_emitter(now);
        let mut passes = 0;
        while stop == Stop::Empty && passes < MAX_PASSES_PER_PUMP {
            passes += 1;
            // The FIFO as it will stand once the bundles still waiting for
            // quinn are in it: the same reading the per-datagram gate uses.
            let depth = self.live_fifo_depth().unwrap_or(0) + self.unsent_bundle_bytes();
            if depth >= d_target {
                stop = Stop::Depth;
                break;
            }
            let tokens = self.rate.admission.available();
            if tokens < MIN_PULL_BYTES {
                stop = Stop::Tokens;
                break;
            }
            // Room under the gate, at least one datagram so a refinement pass
            // (which the scheduler admits whole) is never starved by a small
            // remainder.
            let room = (d_target - depth).max(mtu);
            let budget = tokens.min(room);
            let pulled =
                pull_in_priority(
                    budget,
                    &AdmitClass::PRIORITY,
                    |class, remaining| match class {
                        AdmitClass::NackRepair => {
                            let mut n = 0;
                            self.wire.reliable_emitter.tick_nacks_budgeted(
                                now,
                                usize::MAX,
                                remaining,
                                &mut n,
                            )
                        }
                        AdmitClass::Retransmit => {
                            let mut n = 0;
                            self.wire.reliable_emitter.tick_loss_budgeted(
                                now,
                                usize::MAX,
                                remaining,
                                &mut n,
                            )
                        }
                        // The scheduler serves its critical tier before its
                        // refinement tier inside one call, so the two classes are
                        // one pull and `Refinement` has nothing of its own.
                        AdmitClass::Critical => match self.tile.last_drain_frame_context {
                            Some(ctx) => {
                                let (stats, bytes, count) = self.drain_scheduler_into_quinn(
                                    ctx.seq,
                                    ctx.timestamp_us,
                                    ctx.max_frag,
                                    remaining,
                                );
                                out.stats.accumulate(&stats);
                                out.scheduler_bytes += bytes;
                                out.scheduler_count += count;
                                bytes + count * framing
                            }
                            None => 0,
                        },
                        AdmitClass::Refinement => 0,
                    },
                );
            stop = self.drain_reliable_emitter(now);
            if pulled == 0 && stop == Stop::Empty {
                break;
            }
        }
        // Rev 6 framing: every pump ends with no open bundle. With blocks on,
        // a pump that ran dry (nothing built, held back or queued) closes the
        // open block: its last bundle is LAST and the repairs follow.
        let repairs_before = self.fec.block_tx.repairs_sent;
        // The Empty close follows the live parameters; the repair service
        // follows the machinery (a repair queued before a switch to PLAIN
        // must still leave).
        if self.fec.fec_live.is_some() {
            let dry = stop == Stop::Empty
                && !self.admission_backlog(now)
                && self.wire.pending_bundles.is_empty();
            if dry {
                self.close_block_on_empty();
            } else {
                self.flush_bundles();
            }
        } else {
            self.flush_bundles();
        }
        if self.fec.fec_machinery() {
            // Refused for Tokens or Depth after an Empty pump, that is why
            // this pump stopped, and the wake below is sized to the repair.
            let s = self.service_pending_repairs();
            if s != Stop::Empty {
                stop = s;
            }
        }
        out.admitted = (self.telemetry.instr.admission.datagrams_admitted - admitted_before)
            as usize
            + (self.fec.block_tx.repairs_sent - repairs_before) as usize;
        // A pass that ran out of work before the cluster was full: the frame
        // was smaller than the probe, and a short fill says nothing about the
        // rate.
        if stop == Stop::Empty {
            if let Some(p) = self.rate.active_probe.as_mut() {
                p.starved |= p.bytes_sent < p.min_bytes;
            }
        }
        // The ceiling's queue test reads quinn's round trip: refreshed here,
        // before the forfeit decision below and not only when feedback drains,
        // or it is stale for a whole gap.
        if let Some(rtt) = self.live_path_rtt() {
            self.rate.bwe.note_path_rtt(rtt);
        }
        // What the bucket granted and what was spent of it, for the estimate
        // ceiling: it applies only to a sender that used its grant. A pass the
        // window stopped forfeits its bank; it counts as spent only with a
        // queue on the path.
        if stop == Stop::Depth
            && self.admission_backlog(now)
            && self.rate.model_window_limit_is_load()
        {
            let dropped = self.rate.admission.forfeit_bank();
            if self.rate.bwe.standing_queue() {
                self.rate.model_note_gated_pass(dropped);
            }
        }
        self.rate.bwe.note_admission(
            now,
            self.rate.admission.granted_total(),
            self.rate.admission.spent_total() + self.rate.model_forfeited(),
        );

        // What held the rest back, and when to look again.
        self.rate.admission_wake = None;
        // Only a pass that stopped early has anything to account for.
        if stop != Stop::Empty && self.admission_backlog(now) {
            match stop {
                Stop::Depth => self.telemetry.instr.budget.gate_depth += 1,
                Stop::Rejected => self.telemetry.instr.budget.gate_rejected += 1,
                Stop::Tokens => {
                    self.telemetry.instr.budget.gate_tokens += 1;
                    // The bucket refills by time alone; nothing else will
                    // wake the loop for it.
                    let need = if let Some(j) = self.fec.pending_repairs.front() {
                        j.len() + framing
                    } else if self.wire.reliable_emitter.emission_queue_len() > 0 {
                        mtu
                    } else {
                        MIN_PULL_BYTES
                    };
                    let wait = self
                        .rate
                        .admission
                        .time_until(need, rate.bytes_per_sec)
                        .unwrap_or(std::time::Duration::from_millis(33))
                        .max(token_wake_floor(mtu, rate.bytes_per_sec));
                    self.rate.admission_wake = Some(now + wait);
                }
                Stop::Empty => {}
            }
        }
        out
    }

    /// Run the admission pass again after quinn has written packets, and
    /// again after each of those drains, until it admits nothing.
    ///
    /// quinn empties its FIFO inside `drain_outbound`. A pass made only
    /// before that drain leaves quinn idle until the next turn, however much
    /// the bucket holds: the FIFO stands at `D_target` (10 ms of the rate)
    /// and one drain can write all of it. So the pass follows every drain.
    pub(super) async fn refill_after_drain(&mut self) -> io::Result<()> {
        for _ in 0..MAX_REFILL_ROUNDS {
            if self.pump_admission().admitted == 0 {
                break;
            }
            self.drain_outbound().await?;
        }
        self.note_turn_end_admission();
        Ok(())
    }

    /// Count the turn as backlogged, and as starved if quinn was left with
    /// nothing, when admission ended the turn holding work and the tokens to
    /// send it. `starved_turns` is the number refill-after-drain exists to
    /// keep at zero.
    fn note_turn_end_admission(&mut self) {
        let Some(depth) = self.live_fifo_depth() else {
            return;
        };
        if self.rate.admission.available() < self.wire_mtu() {
            return;
        }
        if !self.admission_backlog(now_std()) {
            return;
        }
        self.telemetry.instr.admission.backlog_turns += 1;
        if depth == 0 {
            self.telemetry.instr.admission.starved_turns += 1;
        }
    }

    /// Retire cache entries that have been retransmitting for longer than
    /// anything in flight plausibly is, and re-dirty their tiles. A sweep of
    /// the whole cache, so every `STUCK_SWEEP_EVERY_TICKS` calls.
    pub(super) fn sweep_stuck_entries(&mut self) {
        let tick_now = now_std();
        self.tile.stuck_sweep_counter = self.tile.stuck_sweep_counter.wrapping_add(1);
        if !self
            .tile
            .stuck_sweep_counter
            .is_multiple_of(STUCK_SWEEP_EVERY_TICKS)
        {
            return;
        }
        let retired = self
            .wire
            .reliable_emitter
            .retire_stuck(tick_now, STUCK_ENTRY_AGE);
        if !retired.is_empty() {
            // Not a drop. Forcing the tiles dirty re-encodes them at a
            // current frame_seq and sends them again, so the client ends up
            // with newer content than the retired payload carried. This is
            // the same mechanism a screen change uses; we are only
            // asserting that a tile stuck this long counts as changed.
            //
            // Deliberately the existing whole-frame force rather than a
            // per-tile one: there is no per-tile re-dirty hook, and a
            // cache in this state is not a one-tile problem.
            tracing::warn!(
                target: LOG_TARGET,
                retired = retired.len(),
                pending_after = self.wire.reliable_emitter.pending_cache_entries(),
                age_s = STUCK_ENTRY_AGE.as_secs(),
                "retired stuck retransmit entries and forced a re-dirty; \
                 each was costing a retransmit every RTO_BACKOFF_MAX forever. \
                 Sustained non-zero here means acknowledgements are not \
                 retiring content the normal way — check ledger_unknown_acks."
            );
            self.frame_path.force_dirty_frames = self.frame_path.force_dirty_frames.max(2);
            self.backend_apply(Control::InvalidateBaseline(2));
            // The forced repaint is not demand.
            let now_us = tick_now.duration_since(self.epoch).as_micros() as u64;
            self.mode.classifier.note_repaint(now_us);
        }
    }

    /// Lower bound for the rate: one datagram at the live MTU,
    /// unless a test has pinned it. Sized in datagrams so it scales with the
    /// path rather than with a constant chosen for a link speed we do not
    /// serve -- see `SCHEDULER_TICK_BUDGET_FLOOR_DATAGRAMS`.
    pub(super) fn tick_budget_floor(&self) -> usize {
        if let Some(explicit) = self.rate.tick_budget_floor_bytes {
            return explicit;
        }
        self.wire
            .last_max_datagram_size
            .unwrap_or(SCHEDULER_TICK_BUDGET_FLOOR_FALLBACK_BYTES)
            .saturating_mul(SCHEDULER_TICK_BUDGET_FLOOR_DATAGRAMS)
    }

    /// How long the scheduler waits for a priority tile's acknowledgement
    /// before sending it again: the reliable emitter's first-attempt
    /// deadline (the probe timeout from the same RTT estimator), so the two
    /// retry mechanisms race the same clock.
    ///
    /// Not a function of QUIC RTT: the estimator measures application
    /// acknowledgements and is not seeded from the transport. See
    /// `Scheduler::set_retry_after`.
    pub(super) fn priority_retry_after(&self) -> std::time::Duration {
        self.wire.reliable_emitter.pto()
    }

    /// The frame-time entry into the admission pass: tell it which frame the
    /// work it pulls belongs to, then run it.
    ///
    /// Both the capture path (`dispatch_dirty_tiles_via_scheduler`) and the
    /// harness injection path (`apply_injected_frame`) call this, so they
    /// cannot drift. Anything that must differ between the two callers
    /// belongs *before* this call, in how their work is produced and
    /// enqueued, never in how it is emitted.
    ///
    /// BWE burst discovery: a pending probe window is claimed *here*, at the
    /// one moment we know datagrams are about to be emitted. See
    /// `open_probe_window_for_burst`. While a window is open the rate is the
    /// probe's (see `admission_rate`).
    pub(super) fn emit_via_scheduler(
        &mut self,
        seq: u32,
        timestamp_us: u32,
        max_frag: usize,
    ) -> (FrameSendStats, usize, usize) {
        self.open_probe_window_for_burst(now_std());
        // The scheduler re-sends an un-acknowledged priority tile once this
        // has elapsed. Set here, on the path every emission shares, so the
        // capture and injected paths cannot disagree about it.
        self.tile
            .scheduler
            .set_retry_after(self.priority_retry_after());
        // Later passes, with no frame of their own, tag the work they pull
        // with this one's identity.
        self.tile.last_drain_frame_context = Some(DrainFrameContext {
            seq,
            timestamp_us,
            max_frag,
        });
        let out = self.pump_admission();
        (out.stats, out.scheduler_bytes, out.scheduler_count)
    }

    /// Override the rate floor. See `tick_budget_floor_bytes`
    /// for why this is worth varying: the default sits above every link the
    /// system actually serves, so without lowering it a test cannot observe
    /// the bandwidth-derived budget binding at all.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn set_tick_budget_floor_bytes(&mut self, bytes: usize) {
        self.rate.tick_budget_floor_bytes = Some(bytes);
    }
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn a_countable_rate_is_carried_by_that_rate_over_the_payload_fraction() {
        // 8.4 Mbit of countable bytes at 0.84 countable per token billed
        // needs 10 Mbit of tokens.
        assert_eq!(countable_to_token_bps(8_400_000, 0.84), 10_000_000);
        // No overhead measured yet: the rate passes through.
        assert_eq!(countable_to_token_bps(8_400_000, 1.0), 8_400_000);
    }

    #[test]
    fn the_payload_fraction_is_clamped_to_what_is_possible() {
        // Above 1 would bill less than the payload; below 0.5 is a window of
        // control traffic, not the sender's overhead.
        assert_eq!(countable_to_token_bps(1_000_000, 1.7), 1_000_000);
        assert_eq!(countable_to_token_bps(1_000_000, 0.1), 2_000_000);
    }
}
