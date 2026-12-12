// SPDX-License-Identifier: AGPL-3.0-or-later
//! The journal lines `log_cumulative_emit` writes, one struct per event.
//!
//! `stat_line!` generates, from ONE field list per event, the struct, its
//! constructor and the `tracing` event, so a field cannot be added to the log
//! and forgotten in the struct, or the other way round. The names, their order
//! and the values are what `emit_log_golden_tests` pins; AGENTS.md,
//! `docs/design/h264-transport.md` section 8 and the e2e read them.
//!
//! A field is `mode name: Type = expr`:
//! - `val`: logged as the value (`name = value`);
//! - `dbg`: logged with `Debug` (`name = ?value`);
//! - `disp`: a `String` logged with `Display`, unquoted (what `format_args!`
//!   produced).
//!
//! The expressions name the bridge as `this`. They are evaluated when the line
//! is built, not only when the event is enabled; none has a side effect.

use super::block_tx::BlockTxStats;
use super::h264_refs::RefsReport;
use super::h264_tx::H264Stats;
use super::transport_probe::FecAdaptProbe;
use super::*;
use crate::transport::instruments::InstrumentSummary;
use crate::transport::reliable_emitter::emitter::EmitterStats;

/// How a field is handed to `tracing`.
macro_rules! stat_value {
    (val, $e:expr_2021) => {
        $e
    };
    (dbg, $e:expr_2021) => {
        tracing::field::debug(&$e)
    };
    (disp, $e:expr_2021) => {
        tracing::field::display(&$e)
    };
}

macro_rules! stat_line {
    (
        $(#[$meta:meta])*
        $name:ident, target: $target:expr_2021,
        $msg:literal,
        new($($arg:ident : $argty:ty),* $(,)?) {
            $( $mode:ident $f:ident : $t:ty = $e:expr_2021 ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        pub(super) struct $name {
            $( pub(super) $f: $t, )*
        }

        impl $name {
            pub(super) fn new($($arg: $argty),*) -> Self {
                Self { $( $f: $e, )* }
            }

            /// Write the event: the same fields, in the same order, as `new` built them.
            pub(super) fn log(&self) {
                tracing::info!(
                    target: $target,
                    $( $f = stat_value!($mode, self.$f), )*
                    $msg
                );
            }
        }
    };

    // One field name logged twice (`ledger_unknown_acks` on `cumulative emit`):
    // a struct cannot hold it twice, so the second goes in its own group with
    // the name it is logged under, between the fields before and after it.
    (
        $(#[$meta:meta])*
        $name:ident, target: $target:expr_2021,
        $msg:literal,
        new($($arg:ident : $argty:ty),* $(,)?) {
            $( $mode:ident $f:ident : $t:ty = $e:expr_2021 ),* $(,)?
        } repeat $logname:literal {
            $rmode:ident $rf:ident : $rt:ty = $re:expr_2021 $(,)?
        } {
            $( $mode2:ident $f2:ident : $t2:ty = $e2:expr_2021 ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        pub(super) struct $name {
            $( pub(super) $f: $t, )*
            pub(super) $rf: $rt,
            $( pub(super) $f2: $t2, )*
        }

        impl $name {
            pub(super) fn new($($arg: $argty),*) -> Self {
                Self { $( $f: $e, )* $rf: $re, $( $f2: $e2, )* }
            }

            /// Write the event: the same fields, in the same order, as `new` built them.
            pub(super) fn log(&self) {
                tracing::info!(
                    target: $target,
                    $( $f = stat_value!($mode, self.$f), )*
                    $logname = stat_value!($rmode, self.$rf),
                    $( $f2 = stat_value!($mode2, self.$f2), )*
                    $msg
                );
            }
        }
    };
}

stat_line! {
    /// The `cumulative emit` event: datagrams handed to quinn since startup, per codec, with the reliable emitter, the transport probe and the instruments.
    #[allow(
        non_snake_case,
        reason = "the journal names the byte fields `..._B` and `..._Bps`; the field names are the log names"
    )]
    CumulativeEmitLine, target: LOG_TARGET,
    "cumulative emit (datagrams handed to quinn since startup, per codec)",
    new(this: &IoBridge, seq: u32, c: CumulativeEmitCounters, es: EmitterStats, tp: TransportProbe, ins: &InstrumentSummary) {
        val frame_seq: u32 = seq,
        val frames_refused_grid: u64 = this.frame_path.frames_refused_grid,
        val unchanged_ticks: u64 = this.frame_path.unchanged_ticks,
        val unchanged_ticks_refused: u64 = this.frame_path.unchanged_ticks_refused,
        val unchanged_ticks_no_screen: u64 = this.frame_path.unchanged_ticks_no_screen,
        val screen_held_frames: u64 = this.frame_path.screen_held_frames,
        val screen_releases: u64 = this.frame_path.screen_releases,
        val emitted_solid: u64 = c.solid,
        val emitted_palrle: u64 = c.palrle,
        val emitted_cdf53: u64 = c.cdf53,
        val emitted_h264: u64 = c.h264,
        val send_datagram_errs_total: u64 = this.wire.datagram_send_errs,
        val loss_path_resends: u64 = es.loss_path_resends,
        // Split, not summed. This was logged as a single
        // `nack_received = nack_hit + nack_miss`, which cannot
        // distinguish "the client asked and we resent" from
        // "the client asked and we had nothing to send" --
        // and the second is the one that leaves a tile stuck
        // at a partial pass set for the rest of the session.
        //
        // `on_nack` treats a cache miss as `nack_miss += 1;
        // continue`, i.e. the request is dropped silently. A
        // client that keeps sweeping for the same pass and a
        // server whose cache no longer holds it will sit in
        // that loop until the client gives up, with nothing
        // in the log to say so.
        val nack_received: u64 = es.nack_hit + es.nack_miss,
        val nack_hit: u64 = es.nack_hit,
        val nack_miss: u64 = es.nack_miss,
        // How many of those hits only landed because the
        // cache was searched by tile-pass instead of by the
        // `frame_seq` the client sent. A coverage NACK names
        // a pass the client never received, so it has no
        // frame to echo; on a refinement-heavy session this
        // should be most of `nack_hit`. Reading zero while
        // `nack_miss` climbs means the content index is not
        // being maintained, which is the shape that left
        // tiles stranded without their finest bit-planes.
        val nack_resolved_by_content: u64 = es.nack_resolved_by_content,
        val nack_deduped: u64 = es.nack_deduped,
        // Step A's counter: datagrams quinn refused. Never
        // surfaced before, and it is the difference between
        // "we never sent it" and "we sent it and it was lost".
        val send_rejected: u64 = es.send_rejected,
        // Retransmission cause and the RTO's hit rate. Of
        // `retransmit_attempts_total`, `retx_nack` were asked for by
        // the client and `loss_path_resends` were the timer's. A fire whose
        // pass was then acknowledged by an earlier transmission is
        // `loss_path_resends_spurious`; one repaired by its retransmission is
        // `loss_path_resends_useful`.
        val retx_nack: u64 = es.retransmit_by_nack,
        val loss_path_resends_spurious: u64 = es.loss_path_resends_spurious,
        val loss_path_resends_useful: u64 = es.loss_path_resends_useful,
        // Superseded content: tile generations replaced (the premise),
        // and RTO fires for a pass whose tile had moved on (expect 0).
        val generation_replacements: u64 = es.generation_replacements,
        val loss_path_resends_superseded: u64 = es.loss_path_resends_superseded,
        // quinn's view of the path and the depth of its datagram
        // send queue. A queue that only grows while `quinn_cwnd`
        // stays cut is the standing queue behind the RTO cascade.
        val quinn_cwnd: u64 = tp.cwnd,
        val quinn_lost_packets: u64 = tp.lost_packets,
        val quinn_sent_packets: u64 = tp.sent_packets,
        val quinn_congestion_events: u64 = tp.congestion_events,
        val quinn_queue_bytes: usize = tp.queue_bytes,
        val quinn_queue_bytes_max: usize = tp.max_queue_bytes,
        // `emitter_` prefix so `e2e_ack_telemetry_no_waste`'s
        // `ack_miss` log-line filter doesn't false-match this
        // structured field — the test counts per-ACK debug
        // events, not the aggregate counter.
        val emitter_ack_hits: u64 = es.ack_hit,
        val emitter_ack_misses: u64 = es.ack_miss,
        val cache_lru_eviction: u64 = this.wire.reliable_emitter.cache.stats.lru_eviction,
        val retransmit_attempts_total: u64 = es.retransmit_attempts_total,
        // Per-window snapshot of un-ACKed tile-passes still in
        // the emitter cache awaiting RTO retry. Steady-state
        // ~0 when the link is healthy; persistent >0 means
        // the long-tail un-deliverable passes that the
        // client should be NACKing.
        val cache_pending_entries: usize = this.wire.reliable_emitter.pending_cache_entries(),
        // Sustained growth here means acknowledgements are not
        // retiring content the normal way -- the sweep is a
        // backstop, not the intended mechanism.
        val stuck_entries_retired: u64 = es.stuck_entries_retired,
        // Ledger stats. These existed but were never logged,
        // which left the field unable to tell the two halves
        // of an ACK failure apart: `emitter_ack_hits` frozen
        // could mean no ACK datagrams are arriving at all, or
        // that they arrive and resolve to nothing. An ACK that
        // fails to resolve is filtered out before `on_ack`, so
        // it lands in `ledger_unknown_acks` and in NEITHER
        // emitter counter -- invisible without this line.
        //
        // ledger_capacity_evictions > 0 means transmissions
        // outran acknowledgements badly enough that the cap,
        // not the horizon, bound the ledger; every evicted
        // record is an ACK that can no longer land, which
        // strands its cache entry permanently.
        val ledger_records: usize = this.loss.transmission_ledger.len(),
        val ledger_unknown_acks: u64 = this.loss.transmission_ledger.stats().unknown_acks,
        val ledger_capacity_evictions: u64 = this.loss.transmission_ledger.stats().capacity_evictions,
        val ledger_acked_after_declared_lost: u64 = this.loss.transmission_ledger.stats().acked_after_declared_lost,
        val ledger_tombstones: usize = this.loss.transmission_ledger.tombstone_len(),
        // Per-tier ACK round-trip latency
        // (emit -> ACK receipt, server clock only — see
        // `TierLatencyStats`'s doc comment). Cumulative
        // since startup, same semantics as the byte
        // counters above. This is the baseline the pacer
        // is measured against: pass 0-3 latency
        // should drop without pass 4-13 throughput
        // regressing.
        val critical_latency_count: u64 = this.telemetry.critical_latency_stats.count,
        val critical_latency_mean_us: u64 = this.telemetry.critical_latency_stats.mean_us(),
        val critical_latency_max_us: u64 = this.telemetry.critical_latency_stats.max_us,
        // Bucket counts for `[0-5, 5-10, 10-20, 20-50,
        // 50-100, 100-200, 200-500, 500+]` ms (see
        // `LATENCY_BUCKET_BOUNDS_MS`), populated since
        // startup and logged here: a mean alone hides the
        // distribution shape, which is what a retransmission
        // deadline depends on.
        dbg critical_latency_buckets: [u64; 8] = this.telemetry.critical_latency_stats.buckets,
        val refinement_latency_count: u64 = this.telemetry.refinement_latency_stats.count,
        val refinement_latency_mean_us: u64 = this.telemetry.refinement_latency_stats.mean_us(),
        val refinement_latency_max_us: u64 = this.telemetry.refinement_latency_stats.max_us,
        dbg refinement_latency_buckets: [u64; 8] = this.telemetry.refinement_latency_stats.buckets,
        // The retransmission deadline's inputs and output (RFC 9002
        // estimator, `pto::pto_for_attempt`): smoothed RTT, its
        // variance and the minimum, all from departure-based
        // samples, and the first-attempt probe timeout they give.
        // `rto_ack_latency_p95_us` is the enqueue -> ACK p95, logged
        // as a statistic only; -1 means no measurement yet.
        disp rtt_est: String = format!(
                    "n={} srtt_us={} rttvar_us={} min_us={}",
                    this.wire.reliable_emitter.rtt.samples(),
                    this.wire.reliable_emitter.rtt.srtt().as_micros(),
                    this.wire.reliable_emitter.rtt.rttvar().as_micros(),
                    this.wire.reliable_emitter
                        .rtt
                        .min_rtt()
                        .map_or(-1, crate::narrow::us_i64),
                ),
        val rto_ack_latency_p95_us: i64 = this
                    .telemetry.ack_latency_tracker
                    .p95()
                    .map(crate::narrow::us_i64)
                    .unwrap_or(-1),
        val pto_us: u64 = crate::narrow::us(this.wire.reliable_emitter.pto()),
        // Same population, measured from
        // `queued_at` (when the work became available to
        // the scheduler) instead of `last_sent_at`. This is
        // the interval scheduler prioritisation actually
        // shortens; always >= the corresponding
        // `*_latency_*_us` field above for the same sample.
        val queued_critical_latency_count: u64 = this.telemetry.queued_critical_latency_stats.count,
        val queued_critical_latency_mean_us: u64 = this.telemetry.queued_critical_latency_stats.mean_us(),
        val queued_critical_latency_max_us: u64 = this.telemetry.queued_critical_latency_stats.max_us,
        val queued_refinement_latency_count: u64 = this.telemetry.queued_refinement_latency_stats.count,
        val queued_refinement_latency_mean_us: u64 = this.telemetry.queued_refinement_latency_stats.mean_us(),
        val queued_refinement_latency_max_us: u64 = this.telemetry.queued_refinement_latency_stats.max_us,
        // The floor under the admission rate (a datagram a tick,
        // unless a test pinned it). Logged on the existing 60-frame
        // cadence rather than per frame: journald's RateLimitBurst
        // drops a burst wholesale and leaves a hole that reads as a
        // stalled loop, which has already cost one misdiagnosis here.
        val tick_budget_floor_bytes: usize = this.tick_budget_floor(),
        val bytes_per_us: f32 = this.mode.adaptation_context.bytes_per_us,
        val smoothed_rtt_us: f32 = this.mode.adaptation_context.smoothed_rtt_us,
        val pending_losses_retracted: u64 = this.loss.pending_losses_retracted,
        // Held (declared lost, no LOSS_REPORT gap yet), confirmed, dropped
        // unconfirmed, withdrawn by a late ack, and gaps no verdict took.
        val loss_confirm_held: usize = this.loss.loss_confirm.held_len(),
        dbg loss_confirm: crate::transport::fec_tx::loss_confirm::LossConfirmStats = this.loss.loss_confirm.stats(),
        // Transport instruments (measurement only; see `transport::instruments`).
        // The offered-load, FIFO, departure-lag and quinn byte fields
        // cover the LIVE SESSION only (reset when another connection
        // becomes live); the budget, ECN and ledger fields run for the
        // bridge's life. Offered bytes are wire bytes handed to quinn
        // by that session, by class; divide by `instr_window_ms` for a
        // rate. `offered_total_B` equals `quinn_bytes_enqueued`, and
        // `quinn_bytes_departed` is what has left quinn's FIFO into
        // packets.
        val instr_window_ms: u64 = ins.window_us / 1000,
        val fifo_samples: u64 = ins.fifo_samples,
        val fifo_depth_max_B: u64 = ins.fifo_depth_max,
        val fifo_depth_peak_at_enqueue_B: u64 = ins.fifo_depth_peak_at_enqueue,
        val fifo_depth_mean_B: u64 = ins.fifo_depth_mean,
        val fifo_depth_slope_last_quarter_Bps: i64 = ins.fifo_depth_slope_last_quarter_bps,
        // Non-empty FIFO at the end of a turn: cwnd-limited OR held by
        // quinn's own pacer (indistinguishable). The `_us` form is the
        // time the FIFO stood non-empty.
        val quinn_limited_turns: u64 = ins.quinn_limited_turns,
        val quinn_limited_us: u64 = ins.quinn_limited_us,
        val offered_critical_B: u64 = ins.offered.of(WireClass::Critical),
        val offered_refinement_B: u64 = ins.offered.of(WireClass::Refinement),
        val offered_nack_repair_B: u64 = ins.offered.of(WireClass::NackRepair),
        val offered_loss_retransmit_B: u64 = ins.offered.of(WireClass::LossRetransmit),
        val offered_scheduler_retry_B: u64 = ins.offered.of(WireClass::SchedulerRetry),
        val offered_h264_B: u64 = ins.offered.of(WireClass::H264),
        val offered_control_B: u64 = ins.offered.of(WireClass::Control),
        val offered_repair_B: u64 = ins.offered.of(WireClass::Repair),
        val offered_overhead_B: u64 = ins.offered.overhead,
        val offered_total_B: u64 = ins.offered.total(),
        val quinn_bytes_enqueued: u64 = ins.quinn_bytes_enqueued,
        val quinn_bytes_departed: u64 = ins.quinn_bytes_departed,
        val depart_lag_samples: u64 = ins.lag_samples,
        val depart_lag_p50_us: u64 = ins.lag_p50_us,
        val depart_lag_p95_us: u64 = ins.lag_p95_us,
        val depart_lag_max_us: u64 = ins.lag_max_us,
        val depart_mirror_len: u64 = ins.mirror_len,
        val depart_mirror_overflowed: u64 = ins.mirror_overflowed,
        val budget_term_pacer: u64 = ins.budget.pacer,
        val budget_term_floor: u64 = ins.budget.floor,
        val budget_term_probe: u64 = ins.budget.probe,
        val budget_gate_depth: u64 = ins.budget.gate_depth,
        val budget_gate_tokens: u64 = ins.budget.gate_tokens,
        val budget_gate_rejected: u64 = ins.budget.gate_rejected,
        val admit_pumps: u64 = ins.admission.pumps,
        val admit_datagrams: u64 = ins.admission.datagrams_admitted,
        val admit_d_target_max: u64 = ins.admission.d_target_max,
        val admit_depth_violations: u64 = ins.admission.depth_violations,
        val admit_backlog_turns: u64 = ins.admission.backlog_turns,
        val admit_starved_turns: u64 = ins.admission.starved_turns,
        val admit_charged_bytes: u64 = ins.admission.charged_bytes,
        val admit_soft_charged_bytes: u64 = ins.admission.soft_charged_bytes,
        val admit_ungated_at_depth: u64 = ins.admission.ungated_at_depth,
        val admit_short_bundle_shared_risk: u64 = ins.admission.short_bundle_shared_risk,
        val ledger_losses_declared: u64 = ins.ledger_losses_declared,
        val ledger_losses_flushed: u64 = ins.ledger_losses_flushed,
        dbg loss_class_confirmed: [u64; 3] = ins.ledger_loss_class_confirmed,
        dbg loss_class_unconfirmed: [u64; 3] = ins.ledger_loss_class_unconfirmed,
        val ledger_losses_overflowed: u64 = ins.ledger_losses_overflowed,
        val late_acked_before_flush: u64 = ins.late_acked_before_flush,
        val late_acked_after_flush: u64 = ins.late_acked_after_flush,
        // Lower bound: a late ack for a tombstone the ring has since
        // evicted lands in `ledger_unknown_acks` instead.
        val late_acked_unreported: u64 = ins.late_acked_unreported,
        val ledger_expired_before_departure: u64 = ins.ledger_expired_before_departure,
        val ledger_departures_stamped: u64 = ins.ledger_departures_stamped,
        val ledger_evicted_before_departure: u64 = ins.ledger_evicted_before_departure,
    } repeat "ledger_unknown_acks" {
        val ledger_unknown_acks_again: u64 = ins.ledger_unknown_acks,
    } {
        val ledger_tombstone_evictions: u64 = ins.ledger_tombstone_evictions,
        val ecn_ect0_tx: u64 = ins.ecn.ect0_tx,
        val ecn_unmarked_tx: u64 = ins.ecn.unmarked_tx,
        val ecn_last_tx_marked: bool = ins.ecn.last_marked,
    }
}

stat_line! {
    /// The `delivery rate` event (observability only).
    ///
    /// Its own event: `cumulative emit` had reached tracing's macro recursion limit.
    DeliveryRateLine, target: LOG_TARGET,
    "delivery rate (per-transmission samples, bits/s; observability only)",
    new(seq: u32, ins: &InstrumentSummary) {
        val frame_seq: u32 = seq,
        val delivery_marked: u64 = ins.delivery.marked,
        val delivery_samples: u64 = ins.delivery.samples,
        val delivery_app_limited_samples: u64 = ins.delivery.app_limited_samples,
        val delivery_latest_bps: u64 = ins.delivery.latest_bps,
        val delivery_latest_app_limited: bool = ins.delivery.latest_app_limited,
        val delivery_max_bps: u64 = ins.delivery.max_bps,
    }
}

stat_line! {
    /// The `h264 client feedback` event: frame acks and reset requests.
    ///
    /// H.264 wire v2 client feedback (frame acks 0x05, reset requests
    /// 0x09), a separate event at the same cadence.
    H264FeedbackLine, target: LOG_TARGET,
    "h264 client feedback (frame acks and reset requests; cumulative)",
    new(this: &IoBridge, seq: u32) {
        val frame_seq: u32 = seq,
        val frame_acks_received: u64 = this.h264.frame_acks_received,
        val frame_acks_malformed: u64 = this.h264.frame_acks_malformed,
        val reset_requests_received: u64 = this.h264.reset_requests_received,
        val reset_requests_honoured: u64 = this.h264.reset_requests_honoured,
        val reset_requests_rate_limited: u64 = this.h264.reset_requests_rate_limited,
    }
}

stat_line! {
    /// The `fec v2 inbound` event: the client's repair-status, REPAIR_REQUEST and LOSS_REPORT counts,
    /// and what the stream framing skipped or refused (unknown feedback types,
    /// malformed bodies, failed feedback streams, unknown stream kinds).
    ///
    /// FEC v2 rev 6 inbound feedback (repair-status stream, REPAIR_REQUEST,
    /// LOSS_REPORT). A separate event at the `cumulative emit` cadence: that
    /// statement had reached tracing's macro recursion limit. `client_*` are the last
    /// LOSS_REPORT's counts (datagrams lost before repair, rebuilt, lost after).
    FecInboundLine, target: LOG_TARGET,
    "fec v2 inbound (status stream, repair requests, last loss report; cumulative)",
    new(this: &IoBridge, seq: u32, tp: TransportProbe) {
        val frame_seq: u32 = seq,
        val content_rejected_rx: u64 = this.fec.fec_in.content_rejected_rx,
        val content_rejected_unknown: u64 = this.fec.fec_in.content_rejected_unknown,
        val recovered_rx: u64 = this.fec.fec_in.recovered_rx,
        val declined_rx: u64 = this.fec.fec_in.declined_rx,
        val repair_requests_rx: u64 = this.fec.fec_in.repair_requests_rx,
        val repair_status_malformed: u64 = this.fec.fec_in.repair_status_malformed,
        val repair_status_skipped: u64 = this.fec.fec_in.repair_status_skipped,
        val unknown_feedback_types: u64 = this.inbound_diag.unknown_feedback_types,
        val feedback_malformed: u64 = this.inbound_diag.feedback_malformed,
        val feedback_stream_failed: u64 = this.inbound_diag.feedback_stream_failed,
        val unknown_stream_kinds: u64 = this.inbound_diag.unknown_stream_kinds,
        val nack_entries_out_of_grid: u64 = this.inbound_diag.nack_entries_out_of_grid,
        val loss_reports_rx: u64 = this.fec.fec_in.loss_reports_rx,
        val client_lost_pre_fec: u16 = tp.report_lost_pre_fec,
        val client_recovered: u16 = tp.report_recovered,
        val client_residual: u16 = tp.report_residual,
    }
}

stat_line! {
    /// The `fec v2 blocks` event: the send side's block closes by cause and repairs.
    ///
    /// FEC v2 block send side: closes by cause, repairs.
    FecBlocksLine, target: LOG_TARGET,
    "fec v2 blocks (closes by cause, repairs sent; cumulative)",
    new(this: &IoBridge, seq: u32, bt: BlockTxStats, closed: u64) {
        val frame_seq: u32 = seq,
        val blocks_closed_kmax: u64 = bt.closed_kmax,
        val blocks_closed_time: u64 = bt.closed_time,
        val blocks_closed_empty: u64 = bt.closed_empty,
        val blocks_closed_mtu: u64 = bt.closed_mtu,
        val block_k_mean: f64 = if closed > 0 { bt.k_sum as f64 / closed as f64 } else { 0.0 },
        val repairs_sent: u64 = bt.repairs_sent,
        val repair_bytes: u64 = bt.repair_bytes,
        val repairs_queued_peak: u64 = bt.repairs_queued_peak,
        val repairs_dropped_mtu: u64 = bt.repairs_dropped_mtu,
        val repair_encode_failed: u64 = bt.encode_failed,
        val blocks_open: usize = this.fec.block_table.open_blocks(),
        val block_evicted: u64 = this.fec.block_table.stats().block_evicted,
        val frame_info_dropped: u64 = this.wire.packer.infos_dropped(),
        val frame_info_rode_late: u64 = this.wire.packer.infos_rode_late(),
        val blocks_closed_declined: u64 = bt.closed_declined,
        val closed_declined: u64 = this.fec.block_table.stats().closed_declined,
        val closed_declined_late: u64 = this.fec.block_table.stats().closed_declined_late,
        val block_content_lost_h264: u64 = bt.content_lost_h264,
        val block_handoffs: u64 = bt.handoffs,
        val block_handoff_queued: u64 = bt.handoff_queued,
        val block_requests_served: u64 = bt.requests_served,
        val block_request_rows_sent: u64 = bt.request_rows_sent,
        val block_declined_handled: u64 = bt.declined_handled,
        val protected_timer_suppressed: u64 = bt.protected_timer_suppressed,
        val pto_repair_rows: u64 = bt.pto_repair_rows,
        val nack_on_protected: u64 = bt.nack_on_protected,
        val block_alarms: u64 = bt.alarms,
        val block_t_lr_fired: u64 = this.fec.block_table.stats().t_lr_fired,
        val block_deferral_timeout: u64 = this.fec.block_table.stats().deferral_alarm_h264,
        val block_closed_late_trigger: u64 = this.fec.block_table.stats().block_closed_late_trigger,
        val block_request_unknown: u64 = this.fec.block_table.stats().request_unknown,
        val block_request_over_cap: u64 = this.fec.block_table.stats().request_over_cap,
        val block_have_mismatch: u64 = this.fec.block_table.stats().have_mismatch,
        val block_declined_k_mismatch: u64 = this.fec.block_table.stats().declined_k_mismatch,
    }
}

stat_line! {
    /// The `fec v2 adapt` event: the adaptive controller's state and sizing.
    FecAdaptLine, target: LOG_TARGET,
    "fec v2 adapt (controller state and sizing; cumulative)",
    new(seq: u32, a: &FecAdaptProbe) {
        val frame_seq: u32 = seq,
        val adapt_state: &'static str = if a.engaged { "engaged" } else { "clean" },
        val adapt_p_hat_ppm: u64 = a.p_hat_ppm,
        val adapt_b_hat_x100: u64 = a.b_hat_x100,
        val adapt_k_max: u8 = a.k_max,
        val adapt_t_ms: u8 = a.t_ms,
        val adapt_frame_notch: bool = a.frame,
        val adapt_notch_changes: u64 = a.notch_changes,
        val adapt_frame_entries: u64 = a.frame_entries,
        val adapt_r_at_k8: u8 = a.r_at_k8,
        val adapt_r_at_k64: u8 = a.r_at_k64,
        val adapt_changes: u64 = a.changes,
        val adapt_congestion_skips: u64 = a.congestion_skips,
        val adapt_runs_unrepairable: u64 = a.runs_unrepairable,
        val adapt_losses_unrepairable: u64 = a.losses_unrepairable,
        val adapt_run_limit: u64 = a.run_limit,
        val adapt_trim_steps: u64 = a.trim_steps,
        val adapt_blocks_sized: u64 = a.blocks_sized,
        val adapt_saturated: u64 = a.saturated,
        val adapt_queue_losses: u64 = a.queue_losses,
        val adapt_local_discards: u64 = a.local_discards,
        val adapt_black_holes: u64 = a.black_holes,
        val adapt_losses_excused: u64 = a.losses_excused,
    }
}

stat_line! {
    /// The `h264 stats` event (target `ghostframe::h264`): IDR causes, verdicts, skips, ledger accounting.
    ///
    /// The H.264 transport: IDRs by cause, how the loss path treated
    /// H.264 fragments, what the backpressure skip held back, and
    /// the ledger accounting (`tx_recorded` = acked live + judged lost
    /// + forgotten + still outstanding). A cumulative line at the
    /// `cumulative emit` cadence.
    H264StatsLine, target: "ghostframe::h264",
    "h264 stats (IDR causes, verdicts, frame skips, ledger accounting; cumulative)",
    new(this: &IoBridge, seq: u32, h: &H264Stats, em: &EmitterStats, refs: &RefsReport) {
        val frame_seq: u32 = seq,
        val backend: &'static str = refs.backend,
        val h264_unavailable: &'static str = this.h264.availability.label(),
        val idr_backend_fallback: u64 = refs.idr_backend_fallback,
        val marks_observed: u64 = refs.marks_observed,
        val openh264_rate_refused: u64 = crate::encoder::h264::openh264::rate_refusals(),
        val mark_unrepresentable: u64 = refs.mark_unrepresentable,
        val ltr_recoveries_requested: u64 = refs.ltr_recoveries_requested,
        val ltr_mark_failed_sent: u64 = refs.ltr_mark_failed_sent,
        val backend_demotions: u64 = refs.backend_demotions,
        val frames_sent: u64 = h.frames_sent,
        val frames_idr: u64 = h.frames_idr,
        val frames_acked: u64 = h.frames_acked,
        val frames_suspect: u64 = h.frames_suspect,
        val idr_session: u64 = h.idr_by_cause[IdrCause::Session.index()],
        val idr_client_reset: u64 = h.idr_by_cause[IdrCause::ClientReset.index()],
        val idr_resolution: u64 = h.idr_by_cause[IdrCause::Resolution.index()],
        val idr_reentry: u64 = h.idr_by_cause[IdrCause::Reentry.index()],
        val idr_mtu_shrink: u64 = h.idr_by_cause[IdrCause::MtuShrink.index()],
        val idr_encoder_fault: u64 = h.idr_by_cause[IdrCause::EncoderFault.index()],
        val idr_content_rejected: u64 = h.idr_by_cause[IdrCause::ContentRejected.index()],
        val send_too_large: u64 = h.send_too_large,
        val oversize_h264: u64 = h.oversize_h264,
        val oversize_tile: u64 = h.oversize_tile,
        val oversize_pad: u64 = h.oversize_pad,
        val oversize_untracked: u64 = h.oversize_untracked,
        val rate_target_bps: u32 = h.rate_target_bps,
        val frame_cap_bytes: u32 = h.frame_cap_bytes,
        val idr_cap_bytes: u32 = h.idr_cap_bytes,
        val frames_over_cap: u64 = h.frames_over_cap,
        val max_cap_ratio_pct: u32 = h.max_cap_ratio_pct,
        val app_probes: u64 = h.app_probes,
        val frames_skipped_pad: u64 = h.frames_skipped_pad,
        val probe_padding_windows: u64 = h.probe_padding_windows,
        val probe_padding_bytes: u64 = h.probe_padding_bytes,
        val pads_lost: u64 = h.pads_lost,
        val verdicts_idr_frag: u64 = h.verdicts_idr_frag,
        val verdicts_p_frag: u64 = h.verdicts_p_frag,
        val verdicts_already_acked: u64 = h.verdicts_already_acked,
        val verdicts_parked_by_fec: u64 = h.verdicts_parked_by_fec,
        val content_lost_decline: u64 = h.content_lost_decline,
        val content_lost_deadline: u64 = h.content_lost_deadline,
        val idr_fragments_resent: u64 = em.h264_idr_resends,
        val probe_fragments_resent: u64 = em.h264_probe_resends,
        val frames_skipped_hold: u64 = h.frames_skipped_hold,
        val frames_unfragmentable: u64 = h.frames_unfragmentable,
        val frames_skipped_backpressure: u64 = h.frames_skipped_backpressure,
        val queue_purged: u64 = h.queue_purged,
        val h264_stalled_ms: u64 = h.h264_stalled_ms,
        val stalls_inflight: u64 = h.stalls_inflight,
        val stalls_no_progress: u64 = h.stalls_no_progress,
        val stalls_reset: u64 = h.stalls_reset,
        val queued_bytes: usize = this.wire.reliable_emitter.queued_h264_bytes(),
        val cache_fragments: usize = this.wire.reliable_emitter.h264.len(),
        val tx_recorded: u64 = h.tx_recorded,
        val tx_acked_live: u64 = h.tx_acked_live,
        val tx_judged_lost: u64 = h.tx_judged_lost,
        val tx_forgotten: u64 = h.tx_forgotten,
        val tx_acked_late: u64 = h.tx_acked_late,
        val bwe_samples_seen: u64 = this.rate.bwe.snapshot().samples_seen,
    }
}

stat_line! {
    /// The `h264 refs` event (target `ghostframe::h264`): the acked-reference manager.
    ///
    /// Acked-reference recovery (encode step): what the manager planned and
    /// learned, and what the first frame back from the tile codec cost.
    H264RefsLine, target: "ghostframe::h264",
    "h264 refs (acked-reference recovery; cumulative)",
    new(seq: u32, r: &RefsReport) {
        val frame_seq: u32 = seq,
        val backend: &'static str = r.backend,
        val plans: u64 = r.plans,
        val holds: u64 = r.holds,
        val p_healthy: u64 = r.p_healthy,
        val p_recovery: u64 = r.p_recovery,
        val recoveries: u64 = r.recoveries,
        val recovered: u64 = r.recovered,
        val reroots: u64 = r.reroots,
        val candidates_marked: u64 = r.candidates_marked,
        val anchors_confirmed: u64 = r.anchors_confirmed,
        val late_confirm_ignored: u64 = r.late_confirm_ignored,
        val plan_mismatch: u64 = r.plan_mismatch,
        val deadline_suspects: u64 = r.deadline_suspects,
        val idr_session: u64 = r.idr_session,
        val idr_resolution: u64 = r.idr_resolution,
        val idr_client_reset: u64 = r.idr_client_reset,
        val idr_encoder_fault: u64 = r.idr_encoder_fault,
        val idr_content_rejected: u64 = r.idr_content_rejected,
        val idr_mtu_shrink: u64 = r.idr_mtu_shrink,
        val mtu_retired: u64 = r.mtu_retired,
        val mtu_retired_idr: u64 = r.mtu_retired_idr,
        val idr_reissued: u64 = r.idr_reissued,
        val idr_probes: u64 = r.idr_probes,
        val client_resets: u64 = r.client_resets,
        val frame_acks_applied: u64 = r.frame_acks_applied,
        val frames_decoded_acked: u64 = r.frames_decoded_acked,
        val frames_refused: u64 = r.frames_refused,
        val suspect_overridden: u64 = r.suspect_overridden,
        val verdicts: u64 = r.verdicts,
        val epoch_dropped: u64 = r.epoch_dropped,
        val backend_failures: u64 = r.backend_failures,
        val reentries: u64 = r.reentries,
        val exits_no_repaint: u64 = r.exits_no_repaint,
        val exits_marked: u64 = r.exits_marked,
        val exits_unmarked: u64 = r.exits_unmarked,
        val exits_late_marked: u64 = r.exits_late_marked,
        val reentry_bytes: u64 = r.reentry_bytes,
        val anchor_age_ms: u64 = r.anchor_age_ms,
        val frames_dead: u64 = r.frames_dead,
        val dead_chain_ms_max: u64 = r.dead_chain_ms_max,
        val mark_to_ack_ms_p50: u64 = r.mark_to_ack_ms_p50,
        val mark_to_ack_ms_p95: u64 = r.mark_to_ack_ms_p95,
        val encode_us_p50: u64 = r.encode_us_p50,
        val encode_us_p99: u64 = r.encode_us_p99,
        val rate_updates: u64 = r.rate_updates,
        val rate_applies_up: u64 = r.rate_applies_up,
        val rate_applies_down: u64 = r.rate_applies_down,
        val rate_sends: u64 = r.rate_sends,
        val rate_sends_10s: u64 = r.rate_sends_10s,
        val probe_raise_windows: u64 = r.probe_raise_windows,
        val probe_raise_frames: u64 = r.probe_raise_frames,
        val probe_raise_bytes: u64 = r.probe_raise_bytes,
        val raised_frame_lost: u64 = r.raised_frame_lost,
        val raised_frames_acked: u64 = r.raised_frames_acked,
        val raised_delivery_us_max: u64 = r.raised_delivery_us_max,
        val raised_delivery_us_mean: u64 = r.raised_delivery_us_sum / r.raised_frames_acked.max(1),
    }
}

stat_line! {
    /// The `loss path` event: threshold loss, probe timeout, spurious undo.
    ///
    /// The loss path, a separate event at the same
    /// cadence: the `cumulative emit` line above is at the tracing
    /// macro's recursion limit. These are what a native validation run
    /// reads from the journal: the packet threshold, how many verdicts
    /// and by which rule, how many were contradicted (and how many of
    /// those could have been FEC recoveries), and what the probe did.
    LossPathLine, target: LOG_TARGET,
    "loss path (threshold loss, probe timeout, spurious undo; cumulative)",
    new(seq: u32, ins: &InstrumentSummary) {
        val frame_seq: u32 = seq,
        val k_pkt: u64 = ins.k_pkt,
        val k_pkt_raises: u64 = ins.k_pkt_raises,
        val reo_wnd_us: u64 = ins.reo_wnd_us,
        val reo_wnd_raises: u64 = ins.reo_wnd_raises,
        val reo_learned_packet: u64 = ins.reo_learned_packet,
        val reo_learned_time: u64 = ins.reo_learned_time,
        val spurious_gap_us_max: u64 = ins.spurious_gap_us_max,
        val spurious_disp_max: u64 = ins.spurious_disp_max,
        val reo_depth: u64 = ins.reo_depth,
        val reo_stall_skips: u64 = ins.reo_stall_skips,
        val reo_judged_depth: u64 = ins.reo_judged_depth,
        val reo_judged_quiet: u64 = ins.reo_judged_quiet,
        val lost_by_packet: u64 = ins.loss_by_packet_threshold,
        val lost_by_time: u64 = ins.loss_by_time_threshold,
        val lost_by_pto: u64 = ins.loss_by_pto,
        val spurious_loss: u64 = ins.spurious_loss,
        val spurious_pto: u64 = ins.spurious_pto,
        val spurious_ledger: u64 = ins.ledger_spurious_losses,
        val loss_retransmits: u64 = ins.loss_retransmits,
        val pto_fires: u64 = ins.pto_fires,
        val pto_probe_retransmits: u64 = ins.pto_probe_retransmits,
        val verdict_content_gone: u64 = ins.verdict_content_gone,
        val verdict_newer_in_flight: u64 = ins.verdict_newer_in_flight,
        val verdict_deferred_to_pto: u64 = ins.verdict_deferred_to_pto,
        val nack_miss_pending: u64 = ins.nack_miss_pending,
        val nack_miss_not_owed: u64 = ins.nack_miss_not_owed,
    }
}

stat_line! {
    /// The `bump counts` event: since the last cumulative log, with the refinement queue depth.
    ///
    /// Per-window bump counts. Each bump_generation supersedes
    /// the prior gen's still-Pending refinement passes. If
    /// these stay non-zero after the initial burst, repeated
    /// bumping explains the client-side "no tile reaches 14
    /// passes" plateau — the refinement queue empties to
    /// ALL Superseded entries before any single gen's
    /// 14-pass burst finishes draining.
    BumpCountsLine, target: LOG_TARGET,
    "bump counts (since last cumulative log) + scheduler refinement queue depth",
    new(seq: u32, b: BumpCountAccumulator, refinement_queue_len: usize) {
        val frame_seq: u32 = seq,
        val bumps_priority_path: u32 = b.priority_path,
        val bumps_cdf53_dirty_path: u32 = b.cdf53_dirty_path,
        val bumps_cdf53_escalation_path: u32 = b.cdf53_escalation_path,
        val refinement_queue_len: usize = refinement_queue_len,
    }
}

stat_line! {
    /// The `unique-colors histogram` event.
    ColorHistogramLine, target: LOG_TARGET,
    "unique-colors histogram over dirty tiles \
                     since last cumulative log (1=Solid eligible, \
                     2..16=PalRle eligible, 17=Cdf53 forced)",
    new(seq: u32, h: UniqueColorHistogram) {
        val frame_seq: u32 = seq,
        val colors_1: u32 = h.bucket_1,
        val colors_2_to_4: u32 = h.bucket_2_4,
        val colors_5_to_16: u32 = h.bucket_5_16,
        val colors_overflow_17plus: u32 = h.bucket_overflow,
        val colors_unknown_sentinel: u32 = h.bucket_unknown,
    }
}
