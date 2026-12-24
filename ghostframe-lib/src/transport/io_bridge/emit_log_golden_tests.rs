// SPDX-License-Identifier: AGPL-3.0-or-later
//! The journal lines `log_cumulative_emit` writes are an interface: AGENTS.md,
//! `docs/design/h264-transport.md` section 8 and `ghostframe-e2e/tests/e2e.rs`
//! parse their field names, and an operator reads them in order. This pins them:
//! one fixed bridge state, one call, and the text of every event it logs
//! compared with a golden file, field names, order and values.
//!
//! A refactor of `log_cumulative_emit` (the `stat_line!` structs of the next
//! PR) must leave the golden untouched. A change that is meant to alter a line
//! regenerates it on purpose:
//! `cargo test -p ghostframe-lib --lib -- --ignored regenerate_the_cumulative_emit_golden`.
//!
//! (characterization test, before the split).

use super::*;
use tokio::net::UnixStream;

const GOLDEN: &str = include_str!("emit_log_golden.txt");

fn bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    IoBridge::new_with_stream_for_test(ours, server)
}

/// The text of the events of one `log_cumulative_emit` call on the fixed state.
fn logged() -> String {
    logged_with_values().0
}

/// The text, and the values `set_distinct_counters` wrote.
fn logged_with_values() -> (String, Vec<u64>) {
    let mut b = bridge();
    b.diagnostics_config.diagnose_color_hist = true;
    let set_values = set_distinct_counters(&mut b);
    let text =
        crate::tracing_test_support::captured_text("ghostframe_lib=info,ghostframe=info", || {
            b.log_cumulative_emit(CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES)
        });
    // A process-wide counter that tests running in parallel (the openh264
    // ones) move: not a function of this bridge.
    let mut out = String::new();
    for line in text.lines() {
        out.push_str(&mask_global(line));
        out.push('\n');
    }
    (out, set_values)
}

/// Replace the value of `openh264_rate_refused=<digits>` (a process-global).
fn mask_global(line: &str) -> String {
    const KEY: &str = "openh264_rate_refused=";
    match line.find(KEY) {
        Some(i) => {
            let start = i + KEY.len();
            let end = line[start..]
                .find(|c: char| !c.is_ascii_digit())
                .map_or(line.len(), |n| start + n);
            format!("{}<process-global>{}", &line[..start], &line[end..])
        }
        None => line.to_owned(),
    }
}

/// A distinct non-zero value in every counter the lines read straight from a
/// field, so a field wired to the wrong source (or two swapped) shows in the
/// golden. Counters derived from richer state (the ledger, the instruments,
/// the FEC block table) keep their fresh-bridge values.
fn set_distinct_counters(b: &mut IoBridge) -> Vec<u64> {
    let mut n: u64 = 1000;
    let mut set_values: Vec<u64> = Vec::new();
    macro_rules! set {
        ($($place:expr_2021),+ $(,)?) => {$(
            n += 1;
            set_values.push(n);
            $place = n as _;
        )+};
    }
    set!(b.telemetry.cumulative_datagrams_emitted.cdf53);
    set!(b.telemetry.cumulative_datagrams_emitted.h264);
    set!(b.telemetry.cumulative_datagrams_emitted.palrle);
    set!(b.telemetry.cumulative_datagrams_emitted.solid);
    set!(b.wire.reliable_emitter.stats.ack_hit);
    set!(b.wire.reliable_emitter.stats.ack_miss);
    set!(b.wire.reliable_emitter.stats.generation_replacements);
    set!(b.wire.reliable_emitter.stats.loss_path_resends);
    set!(b.wire.reliable_emitter.stats.loss_path_resends_spurious);
    set!(b.wire.reliable_emitter.stats.loss_path_resends_superseded);
    set!(b.wire.reliable_emitter.stats.loss_path_resends_useful);
    set!(b.wire.reliable_emitter.stats.nack_deduped);
    set!(b.wire.reliable_emitter.stats.nack_hit);
    set!(b.wire.reliable_emitter.stats.nack_miss);
    set!(b.wire.reliable_emitter.stats.nack_resolved_by_content);
    set!(b.wire.reliable_emitter.stats.retransmit_attempts_total);
    set!(b.wire.reliable_emitter.stats.retransmit_by_nack);
    set!(b.wire.reliable_emitter.stats.send_rejected);
    set!(b.wire.reliable_emitter.stats.stuck_entries_retired);
    set!(b.wire.reliable_emitter.stats.h264_idr_resends);
    set!(b.wire.reliable_emitter.stats.h264_probe_resends);
    set!(b.telemetry.transport_probe.congestion_events);
    set!(b.telemetry.transport_probe.cwnd);
    set!(b.telemetry.transport_probe.lost_packets);
    set!(b.telemetry.transport_probe.max_queue_bytes);
    set!(b.telemetry.transport_probe.queue_bytes);
    set!(b.telemetry.transport_probe.report_lost_pre_fec);
    set!(b.telemetry.transport_probe.report_recovered);
    set!(b.telemetry.transport_probe.report_residual);
    set!(b.telemetry.transport_probe.sent_packets);
    set!(b.fec.block_tx.alarms);
    set!(b.fec.block_tx.closed_declined);
    set!(b.fec.block_tx.closed_empty);
    set!(b.fec.block_tx.closed_kmax);
    set!(b.fec.block_tx.closed_mtu);
    set!(b.fec.block_tx.closed_time);
    set!(b.fec.block_tx.content_lost_h264);
    set!(b.fec.block_tx.declined_handled);
    set!(b.fec.block_tx.encode_failed);
    set!(b.fec.block_tx.handoff_queued);
    set!(b.fec.block_tx.handoffs);
    set!(b.fec.block_tx.k_sum);
    set!(b.fec.block_tx.nack_on_protected);
    set!(b.fec.block_tx.protected_timer_suppressed);
    set!(b.fec.block_tx.pto_repair_rows);
    set!(b.fec.block_tx.repair_bytes);
    set!(b.fec.block_tx.repairs_dropped_mtu);
    set!(b.fec.block_tx.repairs_queued_peak);
    set!(b.fec.block_tx.repairs_sent);
    set!(b.fec.block_tx.request_rows_sent);
    set!(b.fec.block_tx.requests_served);
    set!(b.h264.stats.app_probes);
    set!(b.telemetry.color_histogram_accumulator.bucket_1);
    set!(b.telemetry.color_histogram_accumulator.bucket_2_4);
    set!(b.telemetry.color_histogram_accumulator.bucket_5_16);
    set!(b.telemetry.color_histogram_accumulator.bucket_overflow);
    set!(b.telemetry.color_histogram_accumulator.bucket_unknown);
    set!(b.h264.stats.content_lost_deadline);
    set!(b.h264.stats.content_lost_decline);
    set!(b.h264.stats.frame_cap_bytes);
    set!(b.h264.stats.frames_acked);
    set!(b.h264.stats.frames_idr);
    set!(b.h264.stats.frames_over_cap);
    set!(b.h264.stats.frames_sent);
    set!(b.h264.stats.frames_skipped_backpressure);
    set!(b.h264.stats.frames_skipped_hold);
    set!(b.h264.stats.frames_skipped_pad);
    set!(b.h264.stats.frames_suspect);
    set!(b.h264.stats.frames_unfragmentable);
    set!(b.h264.stats.h264_stalled_ms);
    set!(b.h264.stats.idr_cap_bytes);
    set!(b.h264.stats.max_cap_ratio_pct);
    set!(b.h264.stats.oversize_h264);
    set!(b.h264.stats.oversize_pad);
    set!(b.h264.stats.oversize_tile);
    set!(b.h264.stats.oversize_untracked);
    set!(b.h264.stats.pads_lost);
    set!(b.h264.stats.probe_padding_bytes);
    set!(b.h264.stats.probe_padding_windows);
    set!(b.h264.stats.queue_purged);
    set!(b.h264.stats.rate_target_bps);
    set!(b.h264.stats.send_too_large);
    set!(b.h264.stats.stalls_inflight);
    set!(b.h264.stats.stalls_no_progress);
    set!(b.h264.stats.stalls_reset);
    set!(b.h264.stats.tx_acked_late);
    set!(b.h264.stats.tx_acked_live);
    set!(b.h264.stats.tx_forgotten);
    set!(b.h264.stats.tx_judged_lost);
    set!(b.h264.stats.tx_recorded);
    set!(b.h264.stats.verdicts_already_acked);
    set!(b.h264.stats.verdicts_idr_frag);
    set!(b.h264.stats.verdicts_p_frag);
    set!(b.h264.stats.verdicts_parked_by_fec);
    set!(b.wire.datagram_send_errs);
    set!(b.h264.frame_acks_malformed);
    set!(b.h264.frame_acks_received);
    set!(b.frame_path.frames_refused_grid);
    set!(b.loss.pending_losses_retracted);
    set!(b.h264.reset_requests_honoured);
    set!(b.h264.reset_requests_rate_limited);
    set!(b.h264.reset_requests_received);
    set!(b.fec.fec_in.content_rejected_rx);
    set!(b.fec.fec_in.content_rejected_unknown);
    set!(b.fec.fec_in.recovered_rx);
    set!(b.fec.fec_in.declined_rx);
    set!(b.fec.fec_in.repair_requests_rx);
    set!(b.fec.fec_in.repair_status_malformed);
    set!(b.fec.fec_in.repair_status_skipped);
    set!(b.inbound_diag.unknown_feedback_types);
    set!(b.inbound_diag.feedback_malformed);
    set!(b.inbound_diag.feedback_stream_failed);
    set!(b.inbound_diag.unknown_stream_kinds);
    set!(b.inbound_diag.nack_entries_out_of_grid);
    set!(b.fec.fec_in.loss_reports_rx);
    set!(b.loss.transmission_ledger.stats_mut().unknown_acks);
    set!(b.loss.transmission_ledger.stats_mut().capacity_evictions);
    set!(
        b.loss
            .transmission_ledger
            .stats_mut()
            .acked_after_declared_lost
    );
    set!(b.loss.transmission_ledger.stats_mut().tombstone_evictions);
    set!(
        b.loss
            .transmission_ledger
            .stats_mut()
            .expired_before_departure
    );
    set!(b.loss.transmission_ledger.stats_mut().departures_stamped);
    set!(
        b.loss
            .transmission_ledger
            .stats_mut()
            .evicted_before_departure
    );
    set!(
        b.loss
            .transmission_ledger
            .stats_mut()
            .forgotten_before_departure
    );
    set!(
        b.loss
            .transmission_ledger
            .stats_mut()
            .forgotten_without_verdict
    );
    set!(b.loss.transmission_ledger.stats_mut().lost_packet_threshold);
    set!(b.loss.transmission_ledger.stats_mut().lost_time_threshold);
    set!(b.loss.transmission_ledger.stats_mut().lost_pto);
    set!(b.loss.transmission_ledger.stats_mut().spurious_losses);
    set!(b.loss.transmission_ledger.stats_mut().lost_records);
    set!(b.loss.transmission_ledger.stats_mut().spurious_lost_records);
    set!(b.loss.transmission_ledger.stats_mut().k_pkt);
    set!(b.loss.transmission_ledger.stats_mut().k_pkt_raises);
    set!(b.loss.transmission_ledger.stats_mut().reo_wnd_us);
    set!(b.loss.transmission_ledger.stats_mut().reo_wnd_raises);
    set!(b.loss.transmission_ledger.stats_mut().reo_learned_packet);
    set!(b.loss.transmission_ledger.stats_mut().reo_learned_time);
    set!(b.loss.transmission_ledger.stats_mut().spurious_disp_max);
    set!(b.loss.transmission_ledger.stats_mut().spurious_gap_us_max);
    set!(b.loss.transmission_ledger.stats_mut().reo_depth);
    set!(b.loss.transmission_ledger.stats_mut().reo_stall_skips);
    set!(b.loss.transmission_ledger.stats_mut().reo_judged_depth);
    set!(b.loss.transmission_ledger.stats_mut().reo_judged_quiet);
    set!(b.fec.block_table.stats_mut().block_evicted);
    set!(b.fec.block_table.stats_mut().cached_bytes_peak);
    set!(b.fec.block_table.stats_mut().block_closed_late_trigger);
    set!(b.fec.block_table.stats_mut().request_unknown);
    set!(b.fec.block_table.stats_mut().request_before_close);
    set!(b.fec.block_table.stats_mut().request_over_cap);
    set!(b.fec.block_table.stats_mut().request_malformed);
    set!(b.fec.block_table.stats_mut().request_holds_all);
    set!(b.fec.block_table.stats_mut().have_mismatch);
    set!(b.fec.block_table.stats_mut().declined_unknown);
    set!(b.fec.block_table.stats_mut().declined_k_mismatch);
    set!(b.fec.block_table.stats_mut().declined_bitmap_extra);
    set!(b.fec.block_table.stats_mut().blocks_without_repairs);
    set!(b.fec.block_table.stats_mut().deferral_alarm_h264);
    set!(b.fec.block_table.stats_mut().t_def_fired);
    set!(b.fec.block_table.stats_mut().t_lr_fired);
    set!(b.fec.block_table.stats_mut().recovered_after_release);
    set!(b.fec.block_table.stats_mut().late_ack_after_release);
    set!(b.fec.block_table.stats_mut().closed_accounted);
    set!(b.fec.block_table.stats_mut().closed_declined);
    set!(b.fec.block_table.stats_mut().closed_declined_late);
    set!(b.fec.block_table.stats_mut().closed_handed_off);
    set!(b.fec.block_table.stats_mut().closed_timed_out);
    set!(b.loss.loss_confirm.stats_mut().confirmed);
    set!(b.loss.loss_confirm.stats_mut().unconfirmed);
    set!(b.loss.loss_confirm.stats_mut().withdrawn);
    set!(b.loss.loss_confirm.stats_mut().gaps_unspent);
    set!(b.loss.queue_loss.stats_mut().queue_losses);
    set!(b.loss.queue_loss.stats_mut().local_losses);
    set!(b.loss.queue_loss.stats_mut().local_discards);
    set!(b.loss.queue_loss.stats_mut().black_holes);
    set!(b.loss.queue_loss.stats_mut().losses_excused);
    set!(b.loss.queue_loss.stats_mut().losses_skipped);
    set!(b.loss.queue_loss.stats_mut().withdrawn);
    set!(b.loss.queue_loss.stats_mut().expired);
    set!(b.loss.queue_loss.stats_mut().debits);
    set!(b.loss.queue_loss.stats_mut().debits_paid);
    set!(b.loss.queue_loss.stats_mut().clock_resets);
    set!(b.loss.queue_loss.stats_mut().verdicts_behind_report);
    set!(b.loss.queue_loss.stats_mut().credits_behind_report);
    set!(b.h264.refs_counters.plans);
    set!(b.h264.refs_counters.holds);
    set!(b.h264.refs_counters.epoch_dropped);
    set!(b.h264.refs_counters.backend_failures);
    set!(b.h264.refs_counters.client_resets);
    set!(b.h264.refs_counters.frame_acks_applied);
    set!(b.h264.refs_counters.decoded_bits);
    set!(b.h264.refs_counters.refused_bits);
    set!(b.h264.refs_counters.reentries);
    set!(b.h264.refs_counters.exits_no_repaint);
    set!(b.h264.refs_counters.exits_marked);
    set!(b.h264.refs_counters.exits_unmarked);
    set!(b.h264.refs_counters.exits_late_marked);
    set!(b.h264.refs_counters.reentry_bytes);
    set!(b.h264.refs_counters.anchor_age_ms);
    set!(b.h264.refs_counters.rate_updates);
    set!(b.h264.refs_counters.rate_applies_up);
    set!(b.h264.refs_counters.rate_applies_down);
    set!(b.h264.refs_counters.rate_sends);
    set!(b.h264.refs_counters.rate_sends_window);
    set!(b.h264.refs_counters.probe_raise_windows);
    set!(b.h264.refs_counters.probe_raise_frames);
    set!(b.h264.refs_counters.probe_raise_bytes);
    set!(b.h264.refs_counters.raised_frame_lost);
    set!(b.h264.refs_counters.raised_frames_acked);
    set!(b.h264.refs_counters.raised_delivery_us_sum);
    set!(b.h264.refs_counters.raised_delivery_us_max);
    set!(b.h264.refs_counters.verdicts);
    set!(b.h264.refs_counters.mtu_retired);
    set!(b.h264.refs_counters.mtu_retired_idr);
    set!(b.h264.refs_counters.backend_demotions);
    set!(b.h264.refs_counters.unavailable_events);
    set!(b.wire.reliable_emitter.stats.source_emitted);
    set!(b.wire.reliable_emitter.stats.emission_queue_peak);
    set!(
        b.wire
            .reliable_emitter
            .stats
            .loss_path_resends_original_first
    );
    set!(b.wire.reliable_emitter.stats.loss_retransmits);
    set!(b.wire.reliable_emitter.stats.pto_probe_retransmits);
    set!(b.wire.reliable_emitter.stats.handoff_retransmits);
    set!(b.wire.reliable_emitter.stats.pto_fires);
    set!(b.wire.reliable_emitter.stats.verdict_content_gone);
    set!(b.wire.reliable_emitter.stats.h264_fragments_submitted);
    set!(b.wire.reliable_emitter.stats.h264_pad_datagrams);
    set!(b.wire.reliable_emitter.stats.h264_p_verdicts_not_resent);
    set!(b.wire.reliable_emitter.stats.h264_ack_hits);
    set!(b.wire.reliable_emitter.stats.h264_ack_misses);
    set!(b.wire.reliable_emitter.stats.h264_cache_dropped);
    set!(b.wire.reliable_emitter.stats.h264_queue_purged);
    set!(b.wire.reliable_emitter.stats.verdict_newer_in_flight);
    set!(b.wire.reliable_emitter.stats.verdict_already_queued);
    set!(b.wire.reliable_emitter.stats.verdict_deferred_to_pto);
    set!(b.wire.reliable_emitter.stats.spurious_loss);
    set!(b.wire.reliable_emitter.stats.spurious_pto);
    set!(b.wire.reliable_emitter.stats.resend_origin_resets);
    set!(b.telemetry.critical_latency_stats.count);
    set!(b.telemetry.critical_latency_stats.sum_us);
    set!(b.telemetry.critical_latency_stats.max_us);
    for v in b.telemetry.critical_latency_stats.buckets.iter_mut() {
        set!(*v);
    }
    set!(b.telemetry.refinement_latency_stats.count);
    set!(b.telemetry.refinement_latency_stats.sum_us);
    set!(b.telemetry.refinement_latency_stats.max_us);
    for v in b.telemetry.refinement_latency_stats.buckets.iter_mut() {
        set!(*v);
    }
    set!(b.telemetry.queued_critical_latency_stats.count);
    set!(b.telemetry.queued_critical_latency_stats.sum_us);
    set!(b.telemetry.queued_critical_latency_stats.max_us);
    for v in b.telemetry.queued_critical_latency_stats.buckets.iter_mut() {
        set!(*v);
    }
    set!(b.telemetry.queued_refinement_latency_stats.count);
    set!(b.telemetry.queued_refinement_latency_stats.sum_us);
    set!(b.telemetry.queued_refinement_latency_stats.max_us);
    for v in b
        .telemetry
        .queued_refinement_latency_stats
        .buckets
        .iter_mut()
    {
        set!(*v);
    }
    set!(b.wire.reliable_emitter.cache.stats.lru_eviction);
    set!(b.mode.adaptation_context.bytes_per_us);
    set!(b.mode.adaptation_context.smoothed_rtt_us);
    set!(b.telemetry.bump_count_accumulator.priority_path);
    set!(b.telemetry.bump_count_accumulator.cdf53_dirty_path);
    set!(b.telemetry.bump_count_accumulator.cdf53_escalation_path);
    for cause in b.h264.stats.idr_by_cause.iter_mut() {
        set!(*cause);
    }
    set!(b.frame_path.unchanged_ticks);
    set!(b.frame_path.unchanged_ticks_refused);
    set!(b.frame_path.unchanged_ticks_no_screen);
    set!(b.frame_path.screen_held_frames);
    set!(b.frame_path.screen_releases);
    set_values
}

/// The lines are exactly the golden: names, order and values.
#[tokio::test]
async fn the_cumulative_emit_lines_are_the_golden() {
    let got = logged();
    assert!(
        got == GOLDEN,
        "log_cumulative_emit's lines changed. If that is the intent, regenerate with\n  \
         cargo test -p ghostframe-lib --lib -- --ignored regenerate_the_cumulative_emit_golden\n\
         and review the diff of emit_log_golden.txt.\n--- got ---\n{got}"
    );
}

/// The premise: every event is there, and every value `set_distinct_counters`
/// wrote is read back on a line. A golden of a state where counters read 0
/// would pass for any wiring of the fields; a set value that no line shows
/// is either unlogged (listed below, on purpose) or a source the golden
/// cannot check.
#[tokio::test]
async fn the_golden_covers_every_event_and_reads_back_every_set_value() {
    let (got, set_values) = logged_with_values();
    let events = [
        "cumulative emit (",
        "delivery rate (",
        "h264 client feedback (",
        "fec v2 inbound (",
        "fec v2 blocks (",
        "fec v2 adapt (",
        "h264 stats (",
        "h264 refs (",
        "loss path (",
        "bump counts (",
        "unique-colors histogram",
    ];
    for e in events {
        assert!(got.contains(e), "no `{e}` event");
    }
    assert_eq!(
        got.lines().count(),
        events.len(),
        "an unexpected extra event"
    );
    let shown = |v: u64| {
        got.split_whitespace().any(|w| {
            w.split_once('=')
                .is_some_and(|(_, x)| x == v.to_string() || x == format!("{v}.0"))
        })
    };
    let seen = set_values.iter().filter(|&&v| shown(v)).count();
    assert_eq!(
        seen,
        SET_VALUES_ON_A_LINE,
        "how many of the {} set values some line shows",
        set_values.len()
    );
}

/// How many of the values `set_distinct_counters` writes some line reads
/// back. The rest are counters of the structs it fills whole that no line of
/// `log_cumulative_emit` shows (the ledger's `forgotten_without_verdict`, the
/// refs counters the `h264 refs` line leaves out, ...), or that a line shows
/// from derived state (`cache_entries`, `k_pkt`). A refactor that stops
/// reading a source drops this number; one that starts reading another raises
/// it; either way the golden changes too, and this says which kind it was.
const SET_VALUES_ON_A_LINE: usize = 212;

/// The rate limit and the accumulator resets: one call logs, a second inside
/// the interval does not, and the next interval logs the bump counts and the
/// histogram from zero. A refactor that drops the guard, the stamp or a reset
/// would pass the golden alone, whose one call is at `seq == INTERVAL`.
#[tokio::test]
async fn the_cadence_and_the_resets_hold() {
    let mut b = bridge();
    b.diagnostics_config.diagnose_color_hist = true;
    b.telemetry.last_cumulative_emit_log_frame = 5_000;
    b.telemetry.bump_count_accumulator.priority_path = 7;
    b.telemetry.color_histogram_accumulator.bucket_1 = 9;
    let first = crate::tracing_test_support::captured_text("ghostframe_lib=info", || {
        b.log_cumulative_emit(5_000 + CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES);
    });
    assert!(first.contains("frame_seq=5060"), "{first}");
    assert!(first.contains("bumps_priority_path=7"), "{first}");
    assert!(first.contains("colors_1=9"), "{first}");
    assert_eq!(
        b.telemetry.last_cumulative_emit_log_frame, 5_060,
        "the stamp moved"
    );
    let inside = crate::tracing_test_support::captured_text("ghostframe_lib=info", || {
        b.log_cumulative_emit(5_061);
    });
    assert_eq!(inside, "", "inside the interval nothing is logged");
    let next = crate::tracing_test_support::captured_text("ghostframe_lib=info", || {
        b.log_cumulative_emit(5_060 + CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES);
    });
    assert!(next.contains("frame_seq=5120"), "{next}");
    assert!(
        next.contains("bumps_priority_path=0"),
        "reset after a log: {next}"
    );
    assert!(next.contains("colors_1=0"), "reset after a log: {next}");
}

/// The journal is also read as JSON (`ghostframe-server`'s `log_json`), where a
/// numeric field logged with the wrong mode (`dbg` or `disp` instead of `val`)
/// becomes a string while the plain text stays the same. The fields that are
/// strings in the JSON are exactly these.
#[tokio::test]
async fn the_json_strings_are_the_fields_that_were_always_strings() {
    let mut b = bridge();
    b.diagnostics_config.diagnose_color_hist = true;
    set_distinct_counters(&mut b);
    let lines =
        crate::tracing_test_support::captured("ghostframe_lib=info,ghostframe=info", || {
            b.log_cumulative_emit(CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES)
        });
    let mut strings: Vec<String> = lines
        .iter()
        .flat_map(|l| {
            l.fields
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, v)| v.is_string() && k.as_str() != "message")
                .map(|(k, _)| k.clone())
                .collect::<Vec<_>>()
        })
        .collect();
    strings.sort();
    strings.dedup();
    assert_eq!(strings, EXPECTED_JSON_STRINGS);
}

/// `Debug`-recorded values (the bucket arrays, `loss_confirm`, the loss
/// classes), `rtt_est` (a `Display` string) and the `&'static str` fields.
const EXPECTED_JSON_STRINGS: &[&str] = &[
    "adapt_state",
    "backend",
    "critical_latency_buckets",
    "h264_unavailable",
    "loss_class_confirmed",
    "loss_class_unconfirmed",
    "loss_confirm",
    "refinement_latency_buckets",
    "rtt_est",
];

#[test]
#[ignore = "regenerates emit_log_golden.txt; run it on purpose"]
fn regenerate_the_cumulative_emit_golden() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let text = rt.block_on(async { logged() });
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/transport/io_bridge/emit_log_golden.txt"
    );
    std::fs::write(path, text).expect("write the golden");
}
