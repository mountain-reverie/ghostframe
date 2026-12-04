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
//! Review 2026-11-25, LD-6 (characterization test, before the split).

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
    let mut b = bridge();
    b.diagnostics.diagnose_color_hist = true;
    set_distinct_counters(&mut b);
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
    out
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
fn set_distinct_counters(b: &mut IoBridge) {
    let mut n: u64 = 1000;
    macro_rules! set {
        ($($place:expr),+ $(,)?) => {$(
            n += 1;
            $place = n as _;
        )+};
    }
    set!(b.cumulative_datagrams_emitted.cdf53);
    set!(b.cumulative_datagrams_emitted.h264);
    set!(b.cumulative_datagrams_emitted.palrle);
    set!(b.cumulative_datagrams_emitted.solid);
    set!(b.reliable_emitter.stats.ack_hit);
    set!(b.reliable_emitter.stats.ack_miss);
    set!(b.reliable_emitter.stats.generation_replacements);
    set!(b.reliable_emitter.stats.loss_path_resends);
    set!(b.reliable_emitter.stats.loss_path_resends_spurious);
    set!(b.reliable_emitter.stats.loss_path_resends_superseded);
    set!(b.reliable_emitter.stats.loss_path_resends_useful);
    set!(b.reliable_emitter.stats.nack_deduped);
    set!(b.reliable_emitter.stats.nack_hit);
    set!(b.reliable_emitter.stats.nack_miss);
    set!(b.reliable_emitter.stats.nack_resolved_by_content);
    set!(b.reliable_emitter.stats.retransmit_attempts_total);
    set!(b.reliable_emitter.stats.retransmit_by_nack);
    set!(b.reliable_emitter.stats.send_rejected);
    set!(b.reliable_emitter.stats.stuck_entries_retired);
    set!(b.reliable_emitter.stats.h264_idr_resends);
    set!(b.reliable_emitter.stats.h264_probe_resends);
    set!(b.transport_probe.client_received);
    set!(b.transport_probe.client_recovered);
    set!(b.transport_probe.congestion_events);
    set!(b.transport_probe.cwnd);
    set!(b.transport_probe.lost_packets);
    set!(b.transport_probe.max_queue_bytes);
    set!(b.transport_probe.queue_bytes);
    set!(b.transport_probe.report_lost_pre_fec);
    set!(b.transport_probe.report_recovered);
    set!(b.transport_probe.report_residual);
    set!(b.transport_probe.sent_packets);
    set!(b.block_tx.alarms);
    set!(b.block_tx.closed_declined);
    set!(b.block_tx.closed_empty);
    set!(b.block_tx.closed_kmax);
    set!(b.block_tx.closed_mtu);
    set!(b.block_tx.closed_time);
    set!(b.block_tx.content_lost_h264);
    set!(b.block_tx.declined_handled);
    set!(b.block_tx.encode_failed);
    set!(b.block_tx.handoff_queued);
    set!(b.block_tx.handoffs);
    set!(b.block_tx.k_sum);
    set!(b.block_tx.nack_on_protected);
    set!(b.block_tx.protected_timer_suppressed);
    set!(b.block_tx.pto_repair_rows);
    set!(b.block_tx.repair_bytes);
    set!(b.block_tx.repairs_dropped_mtu);
    set!(b.block_tx.repairs_queued_peak);
    set!(b.block_tx.repairs_sent);
    set!(b.block_tx.request_rows_sent);
    set!(b.block_tx.requests_served);
    set!(b.h264.stats.app_probes);
    set!(b.color_histogram_accumulator.bucket_1);
    set!(b.color_histogram_accumulator.bucket_2_4);
    set!(b.color_histogram_accumulator.bucket_5_16);
    set!(b.color_histogram_accumulator.bucket_overflow);
    set!(b.color_histogram_accumulator.bucket_unknown);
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
    set!(b.datagram_send_errs);
    set!(b.frame_acks_malformed);
    set!(b.frame_acks_received);
    set!(b.frames_refused_grid);
    set!(b.pending_losses_retracted);
    set!(b.reset_requests_honoured);
    set!(b.reset_requests_rate_limited);
    set!(b.reset_requests_received);
    set!(b.fec_in.content_rejected_rx);
    set!(b.fec_in.content_rejected_unknown);
    set!(b.fec_in.recovered_rx);
    set!(b.fec_in.declined_rx);
    set!(b.fec_in.repair_requests_rx);
    set!(b.fec_in.repair_status_malformed);
    set!(b.fec_in.loss_reports_rx);
    for cause in b.h264.stats.idr_by_cause.iter_mut() {
        set!(*cause);
    }
    let _ = n;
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

/// The premise: every event is there, and the distinct values reached the
/// lines (a golden of a state where every counter reads 0 would pass for any
/// wiring of the fields).
#[tokio::test]
async fn the_golden_covers_every_event_and_carries_distinct_values() {
    let got = logged();
    let events = [
        "cumulative emit (",
        "delivery rate (",
        "h264 client feedback (",
        "fec v2 inbound (",
        "fec v2 blocks (",
        "fec v2 adapt (",
        "h264 stats (",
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
    // Distinct counters read back: ack_hit/ack_miss etc. are set to different
    // numbers and the line shows each field with its own.
    let values: Vec<&str> = got
        .split_whitespace()
        .filter_map(|w| w.split_once('=').map(|(_, v)| v))
        .filter(|v| v.parse::<u64>().is_ok_and(|n| n > 1000))
        .collect();
    let distinct: std::collections::HashSet<_> = values.iter().collect();
    assert!(
        distinct.len() >= 100,
        "only {} distinct set values on the lines ({} read)",
        distinct.len(),
        values.len()
    );
}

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
