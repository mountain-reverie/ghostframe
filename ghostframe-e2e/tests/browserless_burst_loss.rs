// SPDX-License-Identifier: AGPL-3.0-or-later
//! Does the retransmit machinery treat burst loss differently from i.i.d.
//! loss at the same long-run rate?
//!
//! Three runs of the same sustained tile load: a clean control, ~2% s2c i.i.d.
//! loss, and ~2% s2c Gilbert-Elliott loss with mean burst 8 datagrams (8 ms: the
//! chain runs on virtual time, see `netsim::burst`). Loss is
//! on the server -> client direction only.
//!
//! These scenes REPORT (println!, use `--nocapture`); they do not assert
//! timing or recovery thresholds. They assert only premises that make the
//! report meaningful: the session came up, the lossy runs dropped something,
//! the burst run's measured mean loss run is clearly longer than the iid
//! run's, and the control dropped nothing.
//!
//! Harness caveats: only `NetSim::decide` is seed-reproducible, not the scene
//! (see `netsim/mod.rs`), so counters vary run to run; the virtual clock is
//! paused (a healthy scene is ~350 loop iterations per virtual second).

use std::time::Duration;

use ghostframe_client_net::ClientNetEvent;
use ghostframe_e2e::harness::browserless::FrameScript;
use ghostframe_e2e::harness::browserless::{
    BrowserlessResult, BrowserlessScene, LinkOverrides, RunOptions, SceneLoad,
    run_browserless_with_options,
};

/// Run a scene with the given link overrides and default options.
async fn run_browserless_with_links(
    scene: BrowserlessScene,
    links: LinkOverrides,
) -> anyhow::Result<BrowserlessResult> {
    run_browserless_with_options(scene, links, RunOptions::default()).await
}
use ghostframe_e2e::harness::load_profile::{
    Churn, LoadProfile, PRODUCTION_CADENCE_US, gradient_tile,
};
use ghostframe_e2e::harness::scene_tiles::TileSpec;
use ghostframe_e2e::netsim::{DropPlan, DropRule, GilbertElliott, NetProfile};

/// The same with the FEC control arm. A scene that measures the loss path's own
/// RTO fires needs losses nothing else repairs: with the adaptive FEC
/// the daemon runs, repair rebuilds most of them first (31 fires on seed
/// 0xb0b057, under the scene's premise of 50), so it runs with FEC off.
async fn run_browserless_fec_off(
    scene: BrowserlessScene,
    links: LinkOverrides,
) -> anyhow::Result<BrowserlessResult> {
    let opts = RunOptions {
        fec_off: true,
        ..RunOptions::default()
    };
    run_browserless_with_options(scene, links, opts).await
}

const COLS: u32 = 16;
const ROWS: u32 = 16;
const RATE: f64 = 0.02;
const BURST: f64 = 8.0;

fn scene(seed: u64, secs: u64) -> BrowserlessScene {
    BrowserlessScene {
        seed,
        tick_budget_floor_bytes: None,
        datagram_send_buffer_bytes: None,
        load: SceneLoad::Profile(LoadProfile {
            cadence_us: PRODUCTION_CADENCE_US,
            churn: Churn::Region { tiles_per_tick: 32 },
        }),
        cadence_us: PRODUCTION_CADENCE_US,
        net: NetProfile {
            delay_us: 10_000,
            ..NetProfile::perfect()
        },
        drops: Default::default(),
        duration: Duration::from_secs(secs),
        grid_cols: COLS,
        grid_rows: ROWS,
    }
}

/// Loss on the s2c direction only; c2s keeps the scene's clean profile.
fn s2c_only(mutate: impl FnOnce(&mut NetProfile)) -> LinkOverrides {
    let mut p = scene(0, 1).net;
    mutate(&mut p);
    LinkOverrides {
        s2c: Some(p),
        ..Default::default()
    }
}

/// What reached the screen, from the client's events: decoded tile updates,
/// the distinct (tile, frame) pairs among them, and the updates beyond the
/// first of a pair (refinement passes of a tile already shown). Fewer bytes
/// for the same figures is less waste; fewer figures is content lost.
fn content_delivered(r: &BrowserlessResult) -> (usize, usize, usize) {
    let mut seen = std::collections::HashSet::new();
    let mut total = 0;
    for e in &r.events {
        if let ClientNetEvent::Core(ghostframe_client_core::Event::TileReady {
            frame_seq,
            tile_x,
            tile_y,
            ..
        }) = e
        {
            total += 1;
            seen.insert((*frame_seq, *tile_x, *tile_y));
        }
    }
    (total, seen.len(), total - seen.len())
}

/// How deep refinement got: updates per tile-frame (1 = the first pass only),
/// and the share of tile-frames that reached the deepest count seen in the
/// run. With the content fixed, a higher mean depth in the same time is
/// faster convergence toward PixelPerfect.
fn refinement_depth(r: &BrowserlessResult) -> (f64, f64) {
    let mut per: std::collections::HashMap<(u32, u16, u16), u32> = std::collections::HashMap::new();
    for e in &r.events {
        if let ClientNetEvent::Core(ghostframe_client_core::Event::TileReady {
            frame_seq,
            tile_x,
            tile_y,
            ..
        }) = e
        {
            *per.entry((*frame_seq, *tile_x, *tile_y)).or_default() += 1;
        }
    }
    let max = per.values().copied().max().unwrap_or(0);
    let n = per.len().max(1) as f64;
    (
        per.values().map(|&c| c as f64).sum::<f64>() / n,
        per.values().filter(|&&c| c == max).count() as f64 / n,
    )
}

fn tiles_present(r: &BrowserlessResult) -> usize {
    (0..COLS as u8)
        .flat_map(|x| (0..ROWS as u8).map(move |y| (x, y)))
        .filter(|&(x, y)| {
            r.framebuffer
                .tile_rgba(u16::from(x), u16::from(y))
                .is_some()
        })
        .count()
}

/// The drop fraction a run actually saw, next to the one the link was
/// configured for. They differ under a reactive sender: quinn sends less while
/// a burst hurts and more once it has recovered, so it samples the chain
/// preferentially while Good and the realised burst fraction falls below the
/// target (0.3 to 1.8 % against 2 %), whereas i.i.d. loss is rate-blind. A
/// "burst vs i.i.d. at equal average rate" comparison is therefore at equal
/// *configured* rate, not equal realised rate; read these lines with it.
fn realised(name: &str, target: f64, r: &BrowserlessResult) {
    println!(
        "REALISED {name}: target={target:.4} realised={:.4} dropped={} offered={}",
        r.s2c_datagrams_dropped as f64 / r.s2c_datagrams_offered.max(1) as f64,
        r.s2c_datagrams_dropped,
        r.s2c_datagrams_offered
    );
}

fn report(name: &str, r: &BrowserlessResult) {
    let ratio = if r.s2c_datagrams_dropped == 0 {
        0.0
    } else {
        r.retransmit_attempts_total as f64 / r.s2c_datagrams_dropped as f64
    };
    println!(
        "BURSTREPORT {name}: offered={} dropped={} realised_loss={:.4} loss_runs={} \
         mean_run={:.3} max_run={} retransmit_attempts_total={} nack_hit={} nack_miss={} \
         loss_path_resends={} retx_per_drop={:.3} tiles_present={}/{} stale={} \
         s2c_bytes={} s2c_dg={} total_bytes={} retx_nack={} loss_path_resends_spurious={} loss_path_resends_useful={} \
         quinn_cwnd={} quinn_cong={} quinn_lost_pk={} queue_max_B={} client_lost_pre_fec={} \
         client_run_hist={:?} client_recovered={} client_dup_rebuilt={} client_rx={:?}",
        r.s2c_datagrams_offered,
        r.s2c_datagrams_dropped,
        r.s2c_datagrams_dropped as f64 / r.s2c_datagrams_offered.max(1) as f64,
        r.s2c_loss_runs,
        r.s2c_mean_loss_run(),
        r.s2c_loss_run_max,
        r.retransmit_attempts_total,
        r.nack_hit,
        r.nack_miss,
        r.loss_path_resends,
        ratio,
        tiles_present(r),
        COLS * ROWS,
        r.stale_generation_tiles,
        r.bytes_delivered_s2c,
        r.datagrams_delivered_s2c,
        r.bytes_delivered,
        r.retransmit_by_nack,
        r.loss_path_resends_spurious,
        r.loss_path_resends_useful,
        r.transport.cwnd,
        r.transport.congestion_events,
        r.transport.lost_packets,
        r.transport.max_queue_bytes,
        r.client_wire_loss.lost_pre_fec,
        r.client_wire_loss.run_hist,
        r.client_wire_loss.recovered,
        r.client_wire_loss.dup_rebuilt,
        r.client_rx_datagrams,
    );
}

/// The transport instruments, one line per run (see `ghostframe_lib::transport::instruments`).
fn report_instruments(name: &str, r: &BrowserlessResult) {
    let i = &r.transport.instr;
    use ghostframe_lib::harness_api::WireClass as W;
    println!(
        "D1INSTR {name}: window_ms={} fifo_samples={} fifo_max_B={} fifo_peak_at_enqueue_B={} \
         fifo_mean_B={} fifo_slope_last_quarter_Bps={} quinn_limited[turns={:.3} time={:.3}] \
         offered_Bps[crit={:.0} refine={:.0} nack={:.0} loss={:.0} sched_retry={:.0} h264={:.0} \
         control={:.0} overhead={:.0}] offered_total_B={} quinn_enqueued_B={} \
         quinn_departed_Bps={:.0} lag_us[n={} p50={} p95={} max={}] mirror_len={} \
         mirror_overflowed={} budget_passes[pacer={} floor={} probe={}] gate_stops[depth={} tokens={} rejected={}] \
         admission[pumps={} admitted={} d_target_max_B={} depth_violations={} backlog_turns={} starved_turns={} \
         charged_B={} soft_charged_B={} ungated_at_depth={}] \
         ledger[declared={} flushed={} overflowed={} late_before_flush={} late_after_flush={} \
         late_unreported={} unknown_acks={} tombstone_evictions={} expired_before_departure={} \
         departures_stamped={} evicted_before_departure={}] \
         loss[pkt={} time={} pto={} k_pkt={} k_raises={} reo_wnd_us={} reo_raises={} spurious_ledger={} loss_retx={} probe_retx={} pto_fires={} \
         verdict_no_retx[gone={} newer={} queued={}] spurious_loss={} spurious_pto={}] \
         ecn[ect0={} unmarked={} last_marked={}] loss_path_resends={} loss_path_resends_spurious={} loss_path_resends_useful={} \
         generation_replacements={} loss_path_resends_superseded={} \
         nack_miss[pending_in_scheduler={} not_owed={}]",
        i.window_us / 1000,
        i.fifo_samples,
        i.fifo_depth_max,
        i.fifo_depth_peak_at_enqueue,
        i.fifo_depth_mean,
        i.fifo_depth_slope_last_quarter_bps,
        i.quinn_limited_turn_fraction(),
        i.quinn_limited_time_fraction(),
        i.per_second(i.offered.of(W::Critical)),
        i.per_second(i.offered.of(W::Refinement)),
        i.per_second(i.offered.of(W::NackRepair)),
        i.per_second(i.offered.of(W::LossRetransmit)),
        i.per_second(i.offered.of(W::SchedulerRetry)),
        i.per_second(i.offered.of(W::H264)),
        i.per_second(i.offered.of(W::Control)),
        i.per_second(i.offered.overhead),
        i.offered.total(),
        i.quinn_bytes_enqueued,
        i.per_second(i.quinn_bytes_departed),
        i.lag_samples,
        i.lag_p50_us,
        i.lag_p95_us,
        i.lag_max_us,
        i.mirror_len,
        i.mirror_overflowed,
        i.budget.pacer,
        i.budget.floor,
        i.budget.probe,
        i.budget.gate_depth,
        i.budget.gate_tokens,
        i.budget.gate_rejected,
        i.admission.pumps,
        i.admission.datagrams_admitted,
        i.admission.d_target_max,
        i.admission.depth_violations,
        i.admission.backlog_turns,
        i.admission.starved_turns,
        i.admission.charged_bytes,
        i.admission.soft_charged_bytes,
        i.admission.ungated_at_depth,
        i.ledger_losses_declared,
        i.ledger_losses_flushed,
        i.ledger_losses_overflowed,
        i.late_acked_before_flush,
        i.late_acked_after_flush,
        i.late_acked_unreported,
        i.ledger_unknown_acks,
        i.ledger_tombstone_evictions,
        i.ledger_expired_before_departure,
        i.ledger_departures_stamped,
        i.ledger_evicted_before_departure,
        i.loss_by_packet_threshold,
        i.loss_by_time_threshold,
        i.loss_by_pto,
        i.k_pkt,
        i.k_pkt_raises,
        i.reo_wnd_us,
        i.reo_wnd_raises,
        i.ledger_spurious_losses,
        i.loss_retransmits,
        i.pto_probe_retransmits,
        i.pto_fires,
        i.verdict_content_gone,
        i.verdict_newer_in_flight,
        i.verdict_already_queued,
        i.spurious_loss,
        i.spurious_pto,
        i.ecn.ect0_tx,
        i.ecn.unmarked_tx,
        i.ecn.last_marked,
        r.loss_path_resends,
        r.loss_path_resends_spurious,
        r.loss_path_resends_useful,
        i.generation_replacements,
        i.loss_path_resends_superseded,
        i.nack_miss_pending,
        i.nack_miss_not_owed,
    );
}

/// The ledger never declares a transmission lost while it is still
/// queued (loss is judged on departure index and departure time).
///
/// What the counter guards: `expired_before_departure` is read from the
/// record at the moment of a verdict. It is zero by construction of the
/// departure-ordered walk in `detect_losses_at`; it does not exercise the
/// tracker (that rests on the real-quinn proptest in `departure.rs`). It
/// goes positive if the walk returns to recording order (the mutation
/// recorded in the PR: 172 at burst 2 %, failing the assertion below), and
/// only when queued transmissions are in the FIFO and verdicts are issued,
/// which is what the premises establish. The FIFO must have been non-empty,
/// departures stamped, and (on lossy runs) the detector must really have issued
/// verdicts, or the zero proves nothing.
fn assert_p3(n: &str, r: &BrowserlessResult, lossy: bool) {
    let i = &r.transport.instr;
    assert!(
        i.fifo_depth_max > 0 && i.quinn_limited_turns > 0,
        "{n}: premise: the FIFO was never non-empty"
    );
    assert!(
        i.ledger_departures_stamped > 0,
        "{n}: premise: no departure reached the ledger"
    );
    if lossy {
        assert!(
            i.ledger_losses_declared > 0,
            "{n}: premise: no verdict was issued, so the zero proves nothing"
        );
    }
    assert_eq!(
        i.ledger_expired_before_departure, 0,
        "{n}: transmissions declared lost while still queued"
    );
}

/// Premise for the transport instruments: a counter that never moves is a dead probe,
/// and reads exactly like a healthy link. Everything asserted here is exact or
/// structural, not a threshold: the scene is stepped and reproducible.
///
/// Legitimately zero in this scene, and so NOT asserted here:
/// - `late_acked_after_flush`: a late acknowledgement for a loss goog_cc had
///   already been told about. Here the pending list overflows its cap first
///   (most losses never reach goog_cc), and the few that do are real. It is
///   pinned by `a_late_ack_after_the_flush_is_counted_apart_from_one_before_it`
///   in ghostframe-lib, which drives the production turn.
/// - `budget.floor`: the floor is one datagram, far below the bandwidth term
///   on this link. Asserted in `the_budget_floor_term_is_counted_when_it_binds`.
/// - `budget.pacer`: binds in some runs only (the pacer is 1.0 x the estimate,
///   bounded by `K = 1/0.85` x the acknowledged rate);
///   asserted over the lossy runs together by the caller.
/// - ECN `last_marked`: ghostbridge carries no ECN, so quinn abandons ECN
///   after the first acknowledgements (`ect0_tx` is the handshake's few
///   packets); asserted only that both marked and unmarked transmits exist.
fn assert_instruments(n: &str, r: &BrowserlessResult, lossy: bool) {
    use ghostframe_lib::harness_api::WireClass as W;
    let i = &r.transport.instr;
    // FIFO series.
    assert!(
        i.fifo_samples > 0 && i.window_us > 0,
        "{n}: no FIFO readings"
    );
    assert!(i.fifo_depth_max > 0, "{n}: FIFO depth never non-zero");
    assert!(
        i.fifo_depth_peak_at_enqueue >= i.fifo_depth_max,
        "{n}: the peak at enqueue cannot be below the post-drain maximum"
    );
    assert!(i.fifo_depth_mean > 0, "{n}: time-weighted mean is zero");
    // The slope is an integer of bytes/s over a FIFO that stands empty on
    // all but ~2 % of turns, so a flat last quarter legitimately reads 0 (and
    // reads 0, 3 or 4 from run to run of the same scene): it is not a probe
    // of whether the series ran. `fifo_samples` and `fifo_depth_max` above are.
    // What is a property is that it stays inside what the depth could do: the
    // whole maximum within a millisecond.
    assert!(
        i.fifo_depth_slope_last_quarter_bps.unsigned_abs() <= i.fifo_depth_max * 1000,
        "{n}: slope {} B/s outside what a depth of {} B allows",
        i.fifo_depth_slope_last_quarter_bps,
        i.fifo_depth_max
    );
    assert!(i.quinn_limited_turns > 0, "{n}: no quinn-limited turn");
    assert!(i.quinn_limited_turns <= i.fifo_samples);
    assert!(
        i.quinn_limited_us > 0 && i.quinn_limited_us <= i.window_us,
        "{n}: quinn-limited time {} of {} us",
        i.quinn_limited_us,
        i.window_us
    );
    // Offered load against quinn: every byte billed, none twice.
    for c in [W::Critical, W::Refinement, W::Control] {
        assert!(i.offered.of(c) > 0, "{n}: {c:?} never billed");
    }
    assert!(i.offered.overhead > 0, "{n}: no framing overhead billed");
    assert_eq!(
        i.offered.total(),
        i.quinn_bytes_enqueued,
        "{n}: classes + overhead must equal the bytes quinn accepted"
    );
    assert!(
        i.quinn_bytes_departed > 0 && i.quinn_bytes_departed <= i.quinn_bytes_enqueued,
        "{n}: departed {} of {} enqueued",
        i.quinn_bytes_departed,
        i.quinn_bytes_enqueued
    );
    // Departure tracker: every datagram quinn accepted for the live session
    // is either stamped or still queued. Since rev 6 framing a datagram is a
    // bundle, and the tracker holds one entry per bundle, not per record
    // (`offered.datagrams` counts records and a header entry per bundle, so
    // it is no longer the unit: this compares bundles with bundles).
    // Eviction notices are the one exception and none are sent here.
    let all: u64 = i.offered.bundles;
    assert!(i.lag_samples > 0, "{n}: no departure was stamped");
    assert_eq!(
        i.lag_samples + i.mirror_len,
        all,
        "{n}: tracker lost track of bundles: stamped {} + queued {}",
        i.lag_samples,
        i.mirror_len
    );
    assert_eq!(i.mirror_overflowed, 0, "{n}: mirror hit its cap");
    assert!(
        i.lag_p95_us >= i.lag_p50_us && i.lag_p95_us > 0 && i.lag_max_us >= i.lag_p50_us,
        "{n}: lag p50 {} p95 {} max {}",
        i.lag_p50_us,
        i.lag_p95_us,
        i.lag_max_us
    );
    assert_p3(n, r, lossy);
    // Budget binding: every tick lands in exactly one term.
    assert!(
        i.budget.ticks() > 0 && i.budget.pacer > 0,
        "{n}: no budget ticks"
    );
    assert!(i.budget.probe > 0, "{n}: no probe-bound tick");
    // ECN.
    assert!(
        i.ecn.ect0_tx > 0 && i.ecn.unmarked_tx > 0,
        "{n}: ECN transmits not observed"
    );
    if lossy {
        // Repair was billed, by either path: the server's loss path now
        // finds a loss before the client's NACK arrives, so on the model arm
        // `NackRepair` can legitimately stay at zero.
        assert!(
            i.offered.of(W::NackRepair) + i.offered.of(W::LossRetransmit) > 0,
            "{n}: no repair billed under loss"
        );
        assert!(i.ledger_losses_declared > 0, "{n}: no ledger loss");
        // Not asserted any more: that the pending-loss cap overflowed and the
        // tombstone ring evicted. Both were symptoms of the standing queue
        // (76,821 losses declared against 102 real drops, 61,976 of them past
        // the cap), and admission removes the queue. They are still reported.
        assert!(
            i.ledger_unknown_acks > 0,
            "{n}: no late ack went unresolved"
        );
        assert!(
            i.budget.gate_depth > 0 || i.budget.gate_tokens > 0,
            "{n}: admission never held work back under loss"
        );
        // What the client's LOSS_REPORT counted reaches goog_cc, and what it
        // did not (a phantom) does not. The property: the losses confirmed are
        // bounded by the gaps the client reported (`lost_pre_fec`, summed), and
        // the flush by the confirmed. These scenes have a clean ack path, so
        // the ledger declares few losses the client did not count; the stall
        // scene below (`an_ack_stall_makes_phantom_losses_the_confirmer_holds_back`)
        // is the one that fails a confirmer that releases every verdict at once.
        let confirmed: u64 = i.ledger_loss_class_confirmed.iter().sum();
        let unconfirmed: u64 = i.ledger_loss_class_unconfirmed.iter().sum();
        let reported = r.transport.report_lost_pre_fec_total;
        eprintln!(
            "{n}: declared {} confirmed {confirmed} unconfirmed {unconfirmed} \
             flushed {} reported gaps {reported}",
            i.ledger_losses_declared, i.ledger_losses_flushed
        );
        assert!(i.ledger_losses_flushed > 0, "{n}: no loss reached goog_cc");
        assert!(
            i.ledger_losses_flushed <= confirmed,
            "{n}: flushed {} more than the client confirmed {confirmed}",
            i.ledger_losses_flushed
        );
        assert!(
            confirmed <= reported,
            "{n}: confirmed {confirmed} losses against {reported} gaps the client reported"
        );
        assert!(
            i.ledger_losses_flushed + i.ledger_losses_overflowed <= i.ledger_losses_declared,
            "{n}: more losses accounted for than declared"
        );
        // Not asserted any more: that some late ack withdrew a pending loss
        // (`late_acked_before_flush > 0`; 354 / 160 for seed b057, iid / burst,
        // before the departure tracker). Those were transmissions declared lost
        // by a clock that started at enqueue while they stood in a queue, then
        // acknowledged once they had been sent. The clock starts at departure
        // now, so a transmission is declared lost only after a horizon on the
        // wire, and none is acknowledged after that on this 10 ms path
        // (0 / 0, and 0 in the other two seeds). The mechanism itself is pinned
        // by the lib tests `a_late_ack_retracts_the_pending_loss_it_contradicts`
        // and `a_late_ack_after_the_flush_is_counted_apart_from_one_before_it`.
        // No assertion that a datagram waited the gate's depth (`lag_max_us >=
        // QUEUE_TARGET`): that held on the Cubic arm, whose window let a FIFO
        // stand under loss. Under the model controller the FIFO stays under
        // the gate (max lag 6 ms here), which is the property
        // `p2a_the_fifo_never_exceeds_its_gate_under_one_percent_loss` pins.
    }
}

fn assert_established(name: &str, r: &BrowserlessResult) {
    assert!(
        r.events.contains(&ClientNetEvent::SessionReady),
        "{name}: session never established"
    );
    assert!(r.s2c_datagrams_offered > 0, "{name}: no s2c traffic at all");
}

#[tokio::test(start_paused = true)]
async fn iid_versus_burst_loss_at_equal_average_rate() {
    const SECS: u64 = 12;
    let seed = 0xB0_B057;

    let clean = run_browserless_with_links(scene(seed, SECS), LinkOverrides::default())
        .await
        .expect("scene ran");
    report("clean", &clean);
    report_instruments("clean", &clean);

    let iid = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| p.loss = RATE))
        .await
        .expect("scene ran");
    report("iid2%", &iid);
    realised("iid2%", RATE, &iid);
    report_instruments("iid2%", &iid);

    let ge = GilbertElliott::from_rate_and_burst(RATE, BURST, 1.0).expect("feasible");
    let burst = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| ge.apply_to(p)))
        .await
        .expect("scene ran");
    report("burst2%_len8", &burst);
    realised("burst2%_len8", RATE, &burst);
    report_instruments("burst2%_len8", &burst);

    for (n, r) in [("clean", &clean), ("iid", &iid), ("burst", &burst)] {
        assert_established(n, r);
    }
    // The transport counters must have been exercised, not merely printed: a
    // counter that is never incremented reads as a clean link.
    for (n, r) in [("clean", &clean), ("iid", &iid), ("burst", &burst)] {
        assert!(
            r.transport.samples > 0,
            "{n}: the transport probe never read a connection"
        );
        assert!(
            r.transport.sent_packets > 0,
            "{n}: no quinn packets counted"
        );
        assert!(
            r.client_wire_loss.received > 0,
            "{n}: client counted no datagrams"
        );
        assert_eq!(
            r.retransmit_by_nack + r.loss_path_resends,
            r.retransmit_attempts_total,
            "{n}: every retransmission is a NACK's or the RTO's"
        );
        let (frames_rx, app_reads) = r.client_rx_datagrams.expect("client connection");
        assert!(
            frames_rx >= app_reads && app_reads > 0,
            "{n}: rx counts {frames_rx}/{app_reads}"
        );
    }
    // Superseded content must not be retransmitted. The browserless
    // harness's stand-in for capture (`apply_injected_frame`) once
    // superseded the scheduler's queue but not the retransmit cache, so every
    // earlier generation of a tile stayed cached and RTO re-sent it for up to
    // 30 s. The client drops a stale-generation pass without acknowledging
    // it, so those retransmits were never settled, and at an age of 8-9
    // generations the client's (then 4-bit) compare read them as newer and
    // poisons the tile. Measured with the cancel missing: iid
    // `stale_generation_tiles` 800-1400, RTO fires ~9,000; with it, 0 and ~350.
    for (n, r) in [("clean", &clean), ("iid", &iid), ("burst", &burst)] {
        let i = &r.transport.instr;
        assert!(
            i.generation_replacements > 0,
            "{n}: premise: no tile changed generation, so the checks below prove nothing"
        );
        assert_eq!(
            i.loss_path_resends_superseded, 0,
            "{n}: the RTO re-sent a pass of a generation its tile had moved past"
        );
        assert_eq!(
            r.stale_generation_tiles, 0,
            "{n}: the client received passes of superseded generations"
        );
    }
    assert_instruments("clean", &clean, false);
    assert_instruments("iid", &iid, true);
    assert_instruments("burst", &burst, true);
    assert!(
        iid.transport.instr.budget.pacer + burst.transport.instr.budget.pacer > 0,
        "the pacer term never bound in either lossy run"
    );
    // Deliberately no zero-assertions on the clean run: the frame worker is a
    // real thread, so on a loaded host virtual time can jump while the loop
    // waits for it and an RTO or a quinn loss-detection event can fire with
    // nothing dropped. The lossy runs below must exceed it by construction.
    for (n, r) in [("iid", &iid), ("burst", &burst)] {
        assert!(
            r.client_wire_loss.lost_pre_fec > 0,
            "{n}: client saw no gaps under loss"
        );
        assert!(
            r.client_wire_loss.run_hist.iter().sum::<u64>() > 0,
            "{n}: no loss run recorded"
        );
        assert!(
            r.transport.congestion_events > 0,
            "{n}: loss must have cut the window"
        );
        assert!(
            r.transport.max_queue_bytes > 0,
            "{n}: queue depth never measured"
        );
        assert!(
            r.loss_path_resends > 0,
            "{n}: premise: the RTO fires under loss in this scene"
        );
        // Not asserted any more: that some RTO fires were spurious. They were
        // 13,760 of 21,256 (iid) before admission, fires for datagrams still
        // queued behind a 2 MB FIFO; with the FIFO bounded there are none to
        // count, and the counter is exercised by the lib tests
        // (`an_ack_for_the_original_after_a_resend_is_a_spurious_fire`).
        assert!(
            r.loss_path_resends_useful > 0,
            "{n}: {} RTO fires, none useful",
            r.loss_path_resends
        );
        assert!(
            r.loss_path_resends_spurious + r.loss_path_resends_useful <= r.loss_path_resends,
            "{n}: more fires attributed than fired"
        );
    }
    assert_eq!(
        clean.s2c_datagrams_dropped, 0,
        "control link must not drop anything"
    );
    assert!(iid.s2c_datagrams_dropped > 0, "iid run dropped nothing");
    assert!(burst.s2c_datagrams_dropped > 0, "burst run dropped nothing");
    assert!(
        burst.s2c_loss_runs >= 10,
        "premise: only {} burst loss runs",
        burst.s2c_loss_runs
    );
    assert!(
        burst.s2c_mean_loss_run() > iid.s2c_mean_loss_run() * 2.0,
        "measurement must move with the model: iid mean run {:.2}, burst {:.2}",
        iid.s2c_mean_loss_run(),
        burst.s2c_mean_loss_run()
    );
}

/// With the floor pinned far above the bandwidth term, the bandwidth term can
/// never be what binds, and the floor is counted on the ticks where nothing
/// ranks above it. It is NOT the term that sets most budgets: once the pacer
/// is trusted (150 samples) the pacer's min ranks first and takes the rest of
/// the ticks (floor=2, pacer=115 in the recorded run).
/// Report-only sweep over the three committed seeds of the burst-loss
/// comparison (`0xB0B057`, `0xB0B058`, `0xB0B059`): iid 2 %, Gilbert-Elliott
/// 2 % and iid 1 % s2c loss, one line per run in the `BURSTREPORT` /
/// `D1INSTR` formats above. Used to compare a change against its base on the
/// same scenes: the burst rows are draws from a chaotic regime, so one seed
/// says little. Asserts only that each run established a session.
///
/// `#[ignore]`d (about 9 runs of 12 s): `-- --ignored --nocapture`.
#[tokio::test(start_paused = true)]
#[ignore = "report-only seed sweep, ~9 scenes; run on demand"]
async fn burst_loss_report_over_three_seeds() {
    const SECS: u64 = 12;
    let ge = GilbertElliott::from_rate_and_burst(RATE, BURST, 1.0).expect("feasible");
    for seed in [0xB0_B057u64, 0xB0_B058, 0xB0_B059] {
        let iid2 = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| p.loss = RATE))
            .await
            .expect("scene ran");
        let burst2 = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| ge.apply_to(p)))
            .await
            .expect("scene ran");
        let iid1 = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| p.loss = 0.01))
            .await
            .expect("scene ran");
        for (n, r) in [("iid2%", &iid2), ("burst2%", &burst2), ("iid1%", &iid1)] {
            let name = format!("{n}@{seed:#x}");
            report(&name, r);
            realised(&name, if n == "iid1%" { 0.01 } else { RATE }, r);
            report_instruments(&name, r);
            let b = &r.transport.instr.bwe;
            println!(
                "LIFTS {name}: down={} up={} up_checked={} up_undone_next_feedback={} up_checked_1s={} up_undone_1s={} up_blocked_by_queue={} down_skipped_gap={} up_blocked_by_loss={} down_while_loss_limited={} loss_state_feedbacks[delay={} inc={} inc_pad={} dec={}]",
                b.ceiling_reseeds_down,
                b.ceiling_reseeds_up,
                b.ceiling_lifts_checked,
                b.ceiling_lifts_undone,
                b.ceiling_lifts_checked_1s,
                b.ceiling_lifts_undone_1s,
                b.ceiling_lifts_blocked_queue,
                b.ceiling_reseeds_skipped_gap,
                b.ceiling_lifts_blocked_loss,
                b.ceiling_reseeds_down_loss_limited,
                b.loss_state_feedbacks[0],
                b.loss_state_feedbacks[1],
                b.loss_state_feedbacks[2],
                b.loss_state_feedbacks[3]
            );
            println!(
                "LATENCY {name}: critical n={} mean_us={} max_us={} refinement n={} mean_us={} max_us={} retx_B[nack={} loss={}] loss_path_resends_original_first={}",
                r.critical_latency_count,
                r.critical_latency_mean_us,
                r.critical_latency_max_us,
                r.refinement_latency_count,
                r.refinement_latency_mean_us,
                r.refinement_latency_max_us,
                r.transport
                    .instr
                    .offered
                    .of(ghostframe_lib::harness_api::WireClass::NackRepair),
                r.transport
                    .instr
                    .offered
                    .of(ghostframe_lib::harness_api::WireClass::LossRetransmit),
                r.loss_path_resends_original_first,
            );
            let (ready, distinct, refinements) = content_delivered(r);
            let (depth, at_max) = refinement_depth(r);
            println!(
                "CONTENT {name}: tile_ready={ready} distinct_tile_frames={distinct} refinement_updates={refinements} s2c_bytes={} bytes_per_distinct_tile_frame={:.0} depth_x1000={:.0} at_max_depth_permille={:.0}",
                r.bytes_delivered_s2c,
                r.bytes_delivered_s2c as f64 / distinct.max(1) as f64,
                depth * 1000.0,
                at_max * 1000.0
            );
            assert_established(&name, r);
        }
    }
}

/// An acknowledgement stall under 2 % loss: the server's ledger declares
/// losses for datagrams the client holds (phantoms), whose acknowledgements
/// were dropped. The client's LOSS_REPORTs count none of those, so the
/// confirmer must hold them back and drop them as unconfirmed, and what
/// reaches goog_cc stays within the gaps the client reported.
#[tokio::test(start_paused = true)]
async fn an_ack_stall_makes_phantom_losses_the_confirmer_holds_back() {
    for seed in [0xa57a_0001u64, 0xa57a_0002] {
        let n = format!("ack stall seed {seed:x}");
        let opts = RunOptions {
            ack_blackout: Some((Duration::from_millis(3_000), Duration::from_millis(4_500))),
            ..RunOptions::default()
        };
        let r = run_browserless_with_options(scene(seed, 14), s2c_only(|p| p.loss = RATE), opts)
            .await
            .expect("scene ran");
        assert_established(&n, &r);
        let i = &r.transport.instr;
        let confirmed: u64 = i.ledger_loss_class_confirmed.iter().sum();
        let unconfirmed: u64 = i.ledger_loss_class_unconfirmed.iter().sum();
        let reported = r.transport.report_lost_pre_fec_total;
        eprintln!(
            "{n}: declared {} confirmed {confirmed} unconfirmed {unconfirmed} flushed {} reported gaps {reported}",
            i.ledger_losses_declared, i.ledger_losses_flushed
        );
        assert!(
            unconfirmed > 0,
            "{n}: the stall produced no phantom the confirmer dropped (declared {})",
            i.ledger_losses_declared
        );
        assert!(
            confirmed <= reported,
            "{n}: confirmed {confirmed} losses against {reported} gaps the client reported"
        );
        assert!(
            confirmed < i.ledger_losses_declared,
            "{n}: every declared loss ({}) was confirmed",
            i.ledger_losses_declared
        );
        assert!(
            i.ledger_losses_flushed <= confirmed,
            "{n}: flushed beyond confirmed"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_budget_floor_term_is_counted_when_it_binds() {
    let mut sc = scene(0xB0_B057, 4);
    sc.tick_budget_floor_bytes = Some(1 << 22);
    let r = run_browserless_with_links(sc, LinkOverrides::default())
        .await
        .expect("scene ran");
    assert_established("floor", &r);
    let b = r.transport.instr.budget;
    println!("D1INSTR floor_pinned: budget={b:?}");
    assert!(b.floor > 0, "floor never bound with the floor pinned high");
    assert_eq!(b.pacer, 0, "the estimate cannot bind below a pinned floor");
}

/// A send buffer far below what the old path queued: with the depth gate the
/// FIFO never gets near it, so quinn is never asked to refuse a datagram.
/// Before admission the same scene made quinn refuse 355 and the send-buffer
/// clamp cut 176 budgets; both mechanisms are gone and `Blocked` is now a bug
/// signal. The premises are that the gate held work back (`gate_depth`) and
/// that the buffer is smaller than the FIFO would have grown without it.
///
/// `offered_scheduler_retry` and `offered_h264` are zero in every browserless
/// scene (the scheduler's fallback retry needs the emitter to have lost a
/// cache entry; the harness load is tile frames, never H.264); the retry label
/// is pinned by `a_scheduler_retry_is_labelled_apart_from_a_first_send`.
#[tokio::test(start_paused = true)]
async fn a_send_buffer_smaller_than_the_unbounded_queue_is_never_asked_to_block() {
    // 64 KiB: still 30 to 80 times under the 2-5 MB the old path queued. It
    // was 32 KiB while `D_target` stayed under it; with the
    // admission rate set by the estimate alone, `D_target` (10 ms of
    // the rate) reaches 38 kB on this uncapped link.
    const BUFFER: usize = 64 * 1024;
    let mut sc = scene(0xB0_B057, 6);
    sc.datagram_send_buffer_bytes = Some(BUFFER);
    let r = run_browserless_with_links(sc, LinkOverrides::default())
        .await
        .expect("scene ran");
    assert_established("small_buffer", &r);
    let i = &r.transport.instr;
    println!(
        "D1INSTR small_buffer: budget={:?} admission={:?} send_errs={}",
        i.budget, i.admission, r.send_datagram_errs
    );
    assert!(
        i.budget.gate_depth > 0,
        "premise: the depth gate held work back"
    );
    assert!(
        (i.admission.d_target_max as usize) < BUFFER,
        "premise: D_target ({}) must fit the buffer ({BUFFER}) or the gate cannot be what spares it",
        i.admission.d_target_max
    );
    assert_eq!(r.send_datagram_errs, 0, "quinn refused a datagram");
    assert_eq!(i.budget.gate_rejected, 0);
    assert_eq!(i.admission.depth_violations, 0);
    assert_eq!(i.offered.total(), i.quinn_bytes_enqueued);
}

// ---------------------------------------------------------------------------
// Admission gates: admission bounds quinn's FIFO and never leaves it idle.
// ---------------------------------------------------------------------------

/// The figures the admission gates are compared across branches on.
fn report_p2(name: &str, r: &BrowserlessResult) {
    let i = &r.transport.instr;
    println!(
        "traffic {name}: s2c_bytes={} s2c_dg={} total_bytes={} dropped={} fifo_max={} \
         fifo_peak_at_enqueue={} lag_p50_us={} lag_p95_us={} loss_path_resends={} loss_path_resends_spurious={} \
         loss_path_resends_useful={} quinn_cwnd={}",
        r.bytes_delivered_s2c,
        r.datagrams_delivered_s2c,
        r.bytes_delivered,
        r.s2c_datagrams_dropped,
        i.fifo_depth_max,
        i.fifo_depth_peak_at_enqueue,
        i.lag_p50_us,
        i.lag_p95_us,
        r.loss_path_resends,
        r.loss_path_resends_spurious,
        r.loss_path_resends_useful,
        r.transport.cwnd
    );
}

/// The FIFO never stands deeper than the gate allows.
///
/// `D_target + one datagram` is exact, not a tolerance: the gate admits a
/// datagram only while the FIFO holds less than `D_target`, and the check
/// precedes every send, so the deepest the queue can be right after an
/// accept is `D_target - 1 + one datagram`. `d_target_max` is the largest
/// `D_target` any pass used (it follows the rate, which follows cwnd), so the
/// bound is the loosest the run ever allowed. The reading is
/// `fifo_depth_peak_at_enqueue`, taken from quinn's own queue at the instant
/// each datagram was accepted, so it also sees what a post-drain sample
/// would miss.
///
/// Scheduling decides how often the gate is exercised, not whether it holds,
/// so this is the "structural property in a scene" kind of gate: the premises
/// below (the FIFO was used, the gate held work back, the run lost datagrams)
/// are what make it more than vacuous.
fn assert_fifo_bounded(n: &str, r: &BrowserlessResult) {
    let i = &r.transport.instr;
    let a = &i.admission;
    assert!(
        a.pumps > 0 && a.d_target_max > 0 && a.mtu > 0,
        "{n}: no admission pass ran"
    );
    let bound = a.d_target_max + a.mtu;
    // The bound first: with the gate removed the FIFO grows to megabytes and
    // this is the assertion that must say so, not a premise.
    assert!(
        i.fifo_depth_peak_at_enqueue <= bound,
        "{n}: the FIFO stood at {} B right after an accept; D_target max {} + one datagram {} = {bound}",
        i.fifo_depth_peak_at_enqueue,
        a.d_target_max,
        a.mtu
    );
    assert!(
        i.fifo_depth_max <= bound,
        "{n}: a post-drain reading of {} B exceeds {bound}",
        i.fifo_depth_max
    );
    assert_eq!(
        a.depth_violations, 0,
        "{n}: a datagram was accepted at or above D_target"
    );
    // The bound is only as strong as `D_target` is small. 10 ms of the rate
    // is 125 kB at 100 Mbit/s, and this scene's link is a
    // fraction of that: a `D_target` above it would mean the gate's own
    // arithmetic, which the bound above is stated in, had stopped bounding.
    assert!(
        a.d_target_max <= 125_000,
        "{n}: D_target reached {} B, more than 10 ms of 100 Mbit/s",
        a.d_target_max
    );
    // Premises.
    assert!(r.s2c_datagrams_dropped > 0, "{n}: the run lost nothing");
    assert!(
        i.fifo_depth_peak_at_enqueue > 0 && i.quinn_limited_turns > 0,
        "{n}: the FIFO was never used"
    );
    assert!(
        i.budget.gate_depth > 0,
        "{n}: the depth gate never held work back"
    );
    assert!(
        a.charged_bytes + a.soft_charged_bytes == i.offered.total(),
        "{n}: charged {} + {} != offered {}: a byte class is unbilled",
        a.charged_bytes,
        a.soft_charged_bytes,
        i.offered.total()
    );
}

/// 1 % loss, i.i.d. and Gilbert-Elliott (mean burst 8), three seeds each.
/// Before admission the same scenes stood the FIFO at 2.2-4.7 MB.
#[tokio::test(start_paused = true)]
async fn p2a_the_fifo_never_exceeds_its_gate_under_one_percent_loss() {
    const SECS: u64 = 8;
    let ge = GilbertElliott::from_rate_and_burst(0.01, BURST, 1.0).expect("feasible");
    for seed in [0xB0_B057_u64, 0xB0_B058, 0xB0_B059] {
        let iid = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| p.loss = 0.01))
            .await
            .expect("scene ran");
        let n = format!("iid1%/{seed:x}");
        assert_established(&n, &iid);
        report_instruments(&n, &iid);
        report_p2(&n, &iid);
        assert_fifo_bounded(&n, &iid);

        let burst = run_browserless_with_links(scene(seed, SECS), s2c_only(|p| ge.apply_to(p)))
            .await
            .expect("scene ran");
        let n = format!("ge1%/{seed:x}");
        assert_established(&n, &burst);
        report_instruments(&n, &burst);
        report_p2(&n, &burst);
        assert_fifo_bounded(&n, &burst);
    }
}

/// Quinn is never left idle while admission holds work and the tokens to
/// send it.
///
/// A saturating load over a link slower than the offered rate, so the
/// scheduler has a backlog on nearly every turn. `starved_turns` counts the
/// turns that ended with quinn's FIFO empty although admission held work and
/// a datagram's worth of tokens. It is zero because the admission pass
/// follows every `drain_outbound` (`refill_after_drain`); remove that and the
/// drain at the end of the turn empties the FIFO with nothing behind it.
///
/// Exact, not a margin: the scene is stepped, so the count is a function of
/// the seed, and the zero is structural.
#[tokio::test(start_paused = true)]
async fn p2b_quinn_is_never_left_idle_while_admission_holds_work() {
    use ghostframe_e2e::netsim::{Bottleneck, CapTimeline};
    for (name, cap, loss) in [
        ("saturated_2mbit", 250_000u64, 0.0),
        ("saturated_2mbit_loss1%", 250_000, 0.01),
    ] {
        let mut sc = scene(0xB0_B057, 8);
        sc.net = NetProfile {
            delay_us: 10_000,
            cap: CapTimeline::constant(cap),
            bottleneck: Some(Bottleneck::wifi()),
            loss,
            ..NetProfile::perfect()
        };
        let r = run_browserless_with_links(sc, LinkOverrides::default())
            .await
            .expect("scene ran");
        assert_established(name, &r);
        report_instruments(name, &r);
        report_p2(name, &r);
        let a = &r.transport.instr.admission;
        println!(
            "traffic-backlog {name}: s2c_bytes={} backlog_turns={} starved_turns={} pumps={}",
            r.bytes_delivered_s2c, a.backlog_turns, a.starved_turns, a.pumps
        );
        assert_eq!(
            a.starved_turns, 0,
            "{name}: quinn idle with work and tokens"
        );
        // Premise: admission really held work, on many turns, so a zero is
        // not the zero of a scene that never had a backlog.
        assert!(
            a.backlog_turns >= 100,
            "{name}: only {} backlogged turns",
            a.backlog_turns
        );
        assert!(r.transport.instr.budget.gate_depth > 0);
    }
}

// ---------------------------------------------------------------------------
// Probe-timeout gate: the retransmission timer is a measured probe timeout.
// ---------------------------------------------------------------------------

/// Under 2 % i.i.d. loss the share of loss-path resends (`loss_path_resends`: loss
/// verdicts and probes) that were for data that had in fact arrived
/// (`loss_path_resends_original_first`: the pass was first acknowledged through its original,
/// the Eifel test), pooled over five seeds, is at most 10 %; and a clean link
/// resends nothing.
///
/// Why i.i.d., why this counter, why pooled. `loss_path_resends_spurious` takes a spurious
/// verdict back when the retransmission is acknowledged too, which it nearly
/// always is (every duplicate is acknowledged), so it read 0 on every run
/// and could not tell a bad timer from a good one. `loss_path_resends_original_first`
/// is the counter that is gated. The scene is
/// stepped, so each seed's value is exact, but it is chaotic: across timer
/// revisions one seed moved from 0.001 to 0.114 while the other four stayed
/// under 0.05. A per-seed bound would gate on that one draw; the pooled share
/// (total originals-first over total resends) does not. Per-seed values are
/// printed.
///
/// | build | share per seed (sorted) | pooled |
/// |---|---|---|
/// | p95 x 2, 150 ms floor | 0.020 0.062 0.095 0.121 0.132 | 0.083 |
/// | per-key PTO with the ACK hold-back | 0.004 0.008 0.026 0.043 0.114 | 0.040 |
/// | threshold loss and probe, first revision | | 0.0225 |
/// | after the FEC fix (this) | 0.006 0.008 0.009 0.012 0.015 | 0.0099 |
/// | mutation of the per-key PTO: p95 x 2 armed at enqueue, 16 MiB buffer, `T_q` 500 ms | 0.667 0.878 0.887 0.905 0.935 | 0.89 |
///
/// The bound sits 10x above this build and 9x below that mutation, which has
/// no equivalent in this code (there is no per-key timer to arm at enqueue); the
/// The gates carry the discriminating power now. It does not separate this build
/// from the p95 x 2 base (0.083 is already under it): the 0.083 to 0.0099 drop is
/// reported, not gated. Burst loss (Gilbert-Elliott) is reported by the sweep but
/// not gated: its shares are 0 to 0.77 per seed under that mutation.
///
/// Premises, asserted: each run resends at least 50 times (a share of nothing is
/// not a share), the session carried load, the netsim dropped something.
#[tokio::test(start_paused = true)]
async fn p4_spurious_share_of_loss_path_resends_under_iid_loss() {
    const SECS: u64 = 12;
    let (mut fired, mut original_first) = (0u64, 0u64);
    for i in 0..5u64 {
        let seed = 0xB0_B057 ^ (i * 0x100);
        let lossy = run_browserless_fec_off(scene(seed, SECS), s2c_only(|p| p.loss = RATE))
            .await
            .expect("scene ran");
        let n = format!("iid2%@{seed:#x}");
        assert_established(&n, &lossy);
        assert!(lossy.s2c_datagrams_dropped > 0, "{n}: dropped nothing");
        assert!(
            lossy.loss_path_resends >= 50,
            "{n}: premise: only {} RTO fires, a share of them proves nothing",
            lossy.loss_path_resends
        );
        let share = lossy.loss_path_resends_original_first as f64 / lossy.loss_path_resends as f64;
        println!(
            "retx-share {n}: loss_path_resends={} loss_path_resends_original_first={} (loss_path_resends_spurious={} loss_path_resends_useful={}) share={share:.4}",
            lossy.loss_path_resends,
            lossy.loss_path_resends_original_first,
            lossy.loss_path_resends_spurious,
            lossy.loss_path_resends_useful
        );
        fired += lossy.loss_path_resends;
        original_first += lossy.loss_path_resends_original_first;
    }
    let pooled = original_first as f64 / fired as f64;
    println!("retx-share pooled share over 5 seeds: {pooled:.4} ({original_first} of {fired})");
    assert!(
        pooled <= 0.10,
        "{original_first} of {fired} RTO fires were for data that arrived"
    );
    for i in 0..3u64 {
        let seed = 0xB0_B057 ^ (i * 0x100);
        let clean = run_browserless_fec_off(scene(seed, SECS), LinkOverrides::default())
            .await
            .expect("scene ran");
        let n = format!("clean@{seed:#x}");
        assert_established(&n, &clean);
        assert_eq!(clean.s2c_datagrams_dropped, 0, "{n}: control dropped");
        assert!(
            clean.transport.instr.generation_replacements > 0,
            "{n}: premise: no tile changed, the control exercised nothing"
        );
        assert_eq!(
            clean.loss_path_resends, 0,
            "{n}: a timer fired on a link that dropped nothing"
        );
    }
}

/// RC5: the client's tail sweep asks only for passes a higher pass overtook,
/// and a screen under real loss still ends with every tile complete.
///
/// This is the STRANDING GUARD, not the repair gate: it passes with the sweep
/// disabled outright, because arrival-time gap NACKs and the RTO do the work.
/// The lost-final-pass scene below gates the RTO path the sweep leaves to.
///
/// One full-grid CDF 5/3 frame, then silence, over a link dropping 5 % of
/// the s2c datagrams. Premises: datagrams were dropped and something repaired
/// them, by a NACK (`nack_hit > 0`) or by the server's probe timeout
/// (`loss_path_resends_useful > 0`), or the zero below is the zero of a scene that needed no
/// repair. Which of the two repairs a given seed is not fixed: the RTT-based
/// probe timeout seed 0xB0B058 is repaired by the timeout alone, `nack_hit` 0. Outcome: no tile is owed a pass and none has given up.
///
/// What this does and does not prove. Measured with the sweep disabled
/// outright, this scene converges identically, so the sweep is not what
/// repairs it here; the repair comes from arrival-time gap NACKs and the
/// server's RTO. The gate guards that the evidence rule does not strand a
/// tile. The rule itself is pinned by `ghostframe-client-core/tests/timers.rs`.
#[tokio::test(start_paused = true)]
async fn a_lossy_screen_converges_under_the_evidence_gated_tail_sweep() {
    let frame = || FrameScript {
        tiles: (0..COLS as u8)
            .flat_map(|x| {
                (0..ROWS as u8).map(move |y| {
                    (
                        (x, y),
                        TileSpec::Cdf53 {
                            bgra: gradient_tile(0, x, y),
                        },
                    )
                })
            })
            .collect(),
    };
    for seed in [0xB0_B057u64, 0xB0_B058, 0xB0_B059] {
        let mut sc = scene(seed, 8);
        sc.load = SceneLoad::Script(vec![frame()]);
        let r = run_browserless_with_links(sc, s2c_only(|p| p.loss = 0.05))
            .await
            .expect("scene ran");
        assert_established("lossy", &r);
        let c = &r.client_cdf53;
        println!(
            "RC5 seed={seed:#x}: dropped={} nack_hit={} nack_miss={} loss_path_resends={} loss_path_resends_useful={} tiles={} complete={} partial={} gave_up={}",
            r.s2c_datagrams_dropped,
            r.nack_hit,
            r.nack_miss,
            r.loss_path_resends,
            r.loss_path_resends_useful,
            c.tiles,
            c.complete,
            c.partial,
            c.gave_up
        );
        assert!(
            r.s2c_datagrams_dropped > 0,
            "{seed:#x}: nothing was dropped"
        );
        assert!(
            r.nack_hit + r.loss_path_resends_useful > 0,
            "{seed:#x}: neither a NACK nor the RTO repaired anything"
        );
        assert_eq!(c.tiles, COLS * ROWS, "{seed:#x}: tiles with no coverage");
        assert_eq!(
            (c.partial, c.gave_up, c.bitmap_unknown),
            (0, 0, 0),
            "{seed:#x}: tiles stranded"
        );
    }
}

fn tail_scene(seed: u64, occurrence: u32, secs: u64) -> BrowserlessScene {
    let mut sc = scene(seed, secs);
    sc.load = SceneLoad::Script(vec![FrameScript {
        tiles: vec![(
            (1, 1),
            TileSpec::Cdf53 {
                bgra: gradient_tile(0, 1, 1),
            },
        )],
    }]);
    sc.drops = DropPlan::new(vec![DropRule {
        tile_x: 1,
        tile_y: 1,
        occurrences: vec![occurrence],
    }]);
    sc
}

/// Datagrams the gradient tile (1, 1) sends on a clean link: 9 (the passes its
/// bitmap marks present). Occurrence `TAIL_N - 1` is its final pass.
const TAIL_N: u32 = 9;

/// RC5's cost, gated: a tile whose FINAL pass is lost has no gap evidence (no
/// higher pass follows), so the client's tail sweep never asks for it. The
/// repair is the server's RTO alone, and this scene is the gate on that path.
///
/// Drops the final datagram of the tile once, then holds the screen static.
/// Premises: the drop fired, and it hit the last datagram (occurrence
/// `TAIL_N` does not exist on a clean run). Outcome: the RTO fired and no
/// tile is left owed a pass.
///
/// Mutation: with `GHOSTFRAME_NO_RTO=1` the tile stays `partial` for the whole
/// scene (see the PR body for the output).
#[tokio::test(start_paused = true)]
async fn a_lost_final_pass_is_repaired_by_the_loss_path_since_the_sweep_has_no_evidence() {
    let probe =
        run_browserless_with_links(tail_scene(0xB0_B057, TAIL_N, 6), LinkOverrides::default())
            .await
            .expect("scene ran");
    assert_eq!(
        probe.drops_fired,
        vec![0],
        "premise: the tile sends more than {TAIL_N} datagrams, so {} is not its last",
        TAIL_N - 1
    );
    let r = run_browserless_with_links(
        tail_scene(0xB0_B057, TAIL_N - 1, 6),
        LinkOverrides::default(),
    )
    .await
    .expect("scene ran");
    let c = &r.client_cdf53;
    println!(
        "RC5TAIL drops_fired={:?} loss_path_resends={} nack_hit={} nack_miss={} tiles={} complete={} partial={} gave_up={}",
        r.drops_fired,
        r.loss_path_resends,
        r.nack_hit,
        r.nack_miss,
        c.tiles,
        c.complete,
        c.partial,
        c.gave_up
    );
    assert!(
        r.drops_fired.iter().any(|&n| n > 0),
        "the final pass was never dropped"
    );
    assert!(r.loss_path_resends > 0, "the RTO never fired");
    assert_eq!(c.tiles, 1, "the tile has no coverage at all");
    assert_eq!(c.partial, 0, "the lost final pass was never repaired");
}

// ---------------------------------------------------------------------------
// Threshold-loss gates: threshold loss drives repair, the probe is the tail.
// ---------------------------------------------------------------------------

/// One full-grid CDF 5/3 frame, then silence: everything the server owes is in
/// the first second, so whatever is still unrepaired at the end is stranded.
fn full_grid_frame() -> FrameScript {
    FrameScript {
        tiles: (0..COLS as u8)
            .flat_map(|x| {
                (0..ROWS as u8).map(move |y| {
                    (
                        (x, y),
                        TileSpec::Cdf53 {
                            bgra: gradient_tile(0, x, y),
                        },
                    )
                })
            })
            .collect(),
    }
}

fn p5_scene(seed: u64, secs: u64) -> BrowserlessScene {
    let mut sc = scene(seed, secs);
    sc.load = SceneLoad::Script(vec![full_grid_frame()]);
    sc
}

/// What one lossy run cost, from the counters that name the cause.
struct RepairBill {
    lost_records: u64,
    retransmits: u64,
    by_loss: u64,
    by_probe: u64,
    by_nack: u64,
    by_handoff: u64,
}

fn repair_bill(r: &BrowserlessResult) -> RepairBill {
    let i = &r.transport.instr;
    RepairBill {
        // Records, not datagrams: a lost bundle takes every record in it, and
        // each record is retransmitted on its own, so the client's
        // `lost_pre_fec` (bundles missing) undercounts what was owed by the
        // records per bundle. The ledger's verdicts name the records of every
        // transmission it declared lost; the ones a late acknowledgement
        // contradicted were not lost and are taken out, so an over-eager
        // verdict still shows up as retransmissions with nothing missing.
        // Superseded records (`verdict_content_gone`) are in the verdicts but
        // are owed nothing, so they come out of the denominator too.
        lost_records: (i.ledger_lost_records - i.ledger_spurious_lost_records)
            .saturating_sub(i.verdict_content_gone),
        retransmits: r.retransmit_attempts_total,
        by_loss: i.loss_retransmits,
        by_probe: i.pto_probe_retransmits,
        by_nack: r.retransmit_by_nack,
        by_handoff: i.block_handoff_queued,
    }
}

/// A lossy screen is repaired, once. Over five seeds of 5 % i.i.d. loss
/// and of 5 % Gilbert-Elliott loss (mean burst 8), each on one full-grid CDF
/// 5/3 frame followed by silence:
///
/// - **Structural** (counters that must be exactly zero or all-present): every
///   tile is on the client's screen, the retransmit cache is empty at the end
///   (nothing sent was left without a repair that arrived), nothing is declared
///   lost by the probe (no superseded content in this scene), and at least 80 %
///   of the retransmissions are the threshold detector's. A transmission lost
///   with current content and never retransmitted would sit in the cache for
///   ever.
/// - **Margin-argued**: retransmissions per datagram the client saw missing
///   (records in lost bundles, net of verdicts a late acknowledgement
///   contradicted: see `repair_bill`) is at most `RATIO_BOUND` (measured 1.014 pooled, 1.067 worst run, 1.007 pooled with client NACKs dropped; superseded records come out of the owed count and the scenes assert no tombstone was evicted).
///
/// Baselines on the sweep scene family (15 runs per row, sweep
/// `burst_loss_report_over_three_seeds`): the p95 x 2 base 0.86, per-key PTO 1.03 (RTO
/// and NACK both repair the same loss).
///
/// The client's own gap NACKs repair what they can see, so with the detector
/// off the ratio and the latency barely move (0.968, same latencies); the
/// detector-share premise is what bites there. The `_alone` twin below drops
/// every client NACK at the server and measures the detector and the probe
/// by themselves.
const RATIO_BOUND: f64 = 1.2;

/// Totals of a lossy-screen pass: missing records, retransmissions, and the causes
/// that name them.
struct P5aTotals {
    lost: u64,
    retx: u64,
    loss: u64,
    probe: u64,
    nack: u64,
    handoff: u64,
}

/// `fec_off` pins the control arm (the scenes' premise is the ARQ repair: the
/// detector, the probe and the client's NACKs); without it the production
/// adaptive FEC runs, engages on this 5 % loss, and hands the sources of
/// blocks it did not recover to ARQ (`RetxCause::Handoff`), a fourth cause
/// of retransmission (`f370a491` pinned the same arm for the probe-timeout scenes).
async fn p5a(ignore_client_nacks: bool, fec_off: bool) -> P5aTotals {
    const LOSS_RATE: f64 = 0.05;
    let ge = GilbertElliott::from_rate_and_burst(LOSS_RATE, BURST, 1.0).expect("feasible");
    let mut t = P5aTotals {
        lost: 0,
        retx: 0,
        loss: 0,
        probe: 0,
        nack: 0,
        handoff: 0,
    };
    for i in 0..16u64 {
        let seed = 0xB0_B057 ^ (i * 0x100);
        for (model, links) in [
            ("iid5%", s2c_only(|p| p.loss = LOSS_RATE)),
            ("burst5%", s2c_only(|p| ge.apply_to(p))),
        ] {
            let r = run_browserless_with_options(
                p5_scene(seed, 10),
                links,
                RunOptions {
                    ignore_client_nacks,
                    fec_off,
                    ..Default::default()
                },
            )
            .await
            .expect("scene ran");
            let n = format!("{model}@{seed:#x}");
            assert_established(&n, &r);
            let b = repair_bill(&r);
            realised(&n, LOSS_RATE, &r);
            // Premise: every wrong verdict was seen to be wrong. A tombstone
            // evicted before its late acknowledgement leaves a spurious
            // verdict uncounted and inflates the bill.
            assert_eq!(
                r.transport.instr.ledger_tombstone_evictions, 0,
                "{n}: premise: tombstones were evicted"
            );
            println!(
                "retx-ratio{}{} {n}: lost_records={} retransmits={} (loss={} probe={} nack={} handoff={}) ratio={:.3} \
                 cache_left={} tiles={} stale={} verdicts={} spurious={} k_pkt={} pto_fires={} \
                 critical_lat_mean_us={} max_us={} queued_crit_mean_us={}",
                if ignore_client_nacks { "_ALONE" } else { "" },
                if fec_off { "" } else { "_FEC" },
                b.lost_records,
                b.retransmits,
                b.by_loss,
                b.by_probe,
                b.by_nack,
                b.by_handoff,
                b.retransmits as f64 / b.lost_records.max(1) as f64,
                r.emitter_cache_entries,
                tiles_present(&r),
                r.stale_generation_tiles,
                r.transport.instr.loss_by_packet_threshold
                    + r.transport.instr.loss_by_time_threshold,
                r.transport.instr.ledger_spurious_losses,
                r.transport.instr.k_pkt,
                r.transport.instr.pto_fires,
                r.critical_latency_mean_us,
                r.critical_latency_max_us,
                r.queued_critical_latency_mean_us,
            );
            assert_eq!(
                tiles_present(&r),
                (COLS * ROWS) as usize,
                "{n}: tiles missing at the end"
            );
            assert_eq!(
                r.emitter_cache_entries, 0,
                "{n}: passes left in the retransmit cache: sent, never acknowledged"
            );
            if !fec_off {
                // The accounting: every retransmission has one of four causes.
                assert_eq!(
                    b.by_loss + b.by_probe + b.by_nack + b.by_handoff,
                    b.retransmits,
                    "{n}: retransmissions not accounted by cause"
                );
            }
            t.lost += b.lost_records;
            t.retx += b.retransmits;
            t.loss += b.by_loss;
            t.probe += b.by_probe;
            t.nack += b.by_nack;
            t.handoff += b.by_handoff;
        }
    }
    t
}

#[tokio::test(start_paused = true)]
async fn p5a_a_lost_datagram_is_repaired_about_once_and_nothing_is_stranded() {
    let P5aTotals {
        lost,
        retx,
        loss: loss_repairs,
        ..
    } = p5a(false, true).await;
    let ratio = retx as f64 / lost as f64;
    println!("retx-ratio pooled: retransmits={retx} lost_records={lost} ratio={ratio:.3}");
    assert!(lost >= 500, "premise: only {lost} missing records");
    // Who repaired it. Measured with the detector on: 1302 of 1445
    // retransmissions (90 %) are the detector's; off, 0.
    assert!(
        loss_repairs * 100 >= retx * 80,
        "the threshold detector made {loss_repairs} of {retx} retransmissions"
    );
    assert!(
        ratio <= RATIO_BOUND,
        "{retx} retransmissions for {lost} missing records: {ratio:.3} > {RATIO_BOUND}"
    );
}

/// A lossy screen with every client NACK dropped at the server: the detector and the
/// probe by themselves. Nothing may be stranded and the ratio holds; the repair
/// is the detector's (>= 90 %), the rest the probe's. With the detector off
/// only the probe is left and the cache does not drain in the scene's 10 s (the
/// mutation recorded in the PR).
#[tokio::test(start_paused = true)]
async fn p5a_alone_the_detector_and_the_probe_repair_everything_without_the_client() {
    let P5aTotals {
        lost,
        retx,
        loss: loss_repairs,
        nack: by_nack,
        ..
    } = p5a(true, true).await;
    let ratio = retx as f64 / lost as f64;
    println!(
        "retx-ratio_ALONE pooled: retransmits={retx} lost_records={lost} ratio={ratio:.3} detector={loss_repairs}"
    );
    assert_eq!(by_nack, 0, "premise: the client's NACKs were dropped");
    assert!(lost >= 500, "premise: only {lost} missing records");
    assert!(
        loss_repairs * 100 >= retx * 90,
        "the detector made {loss_repairs} of {retx} retransmissions"
    );
    assert!(
        ratio <= RATIO_BOUND,
        "{retx} retransmissions for {lost} missing records: {ratio:.3} > {RATIO_BOUND}"
    );
}

/// A lossy screen with the production adaptive FEC (the two tests above pin it off: their
/// premise is the ARQ repair). FEC engages on this loss and repairs most of it
/// before ARQ is asked; the sources of a block it did not recover are handed to
/// ARQ (`RetxCause::Handoff`). Measured over the 32 runs (16 seeds, quinn-proto
/// 0.11.19, goog_cc primed before the first feedback, #508): 3072 retransmissions
/// for 3744 missing records (0.821): 2742 the detector's, 2 the probe's, 298
/// NACKs, 30 hand-offs (seed 0xb0bc57, i.i.d.), and every retransmission is one
/// of loss, probe, NACK or hand-off. Hand-offs are rare: they need a block FEC
/// could not recover, and which seed has one moves with every change to the
/// packets sent (ACKs bundled into data packets in 0.11.19 moved it from seed
/// 0xb0b357 on the 10 runs of the first five seeds to 0xb0bb57; #508's earlier
/// application of goog_cc's initial constraints moved the start-up estimate by
/// one feedback and left none of the first 12 seeds with one, so the sweep grew
/// to 16), which is why the sweep is wide: the premise below is that one of
/// them handed off. Before #508, on the first 12 seeds: 2712 retransmissions
/// for 3082 records (0.880), 29 hand-offs (seed 0xb0bb57). On the first five
/// seeds (10 runs): 824 retransmissions for 1098 records (0.750) with 33
/// hand-offs on quinn-proto 0.11.14, 1095 for 1307 (0.838) with none on
/// 0.11.19. The ratio bound does not measure what FEC repairs: it holds with
/// FEC off.
#[tokio::test(start_paused = true)]
async fn p5a_with_fec_every_retransmission_has_a_cause_and_nothing_is_stranded() {
    let t = p5a(false, false).await;
    let ratio = t.retx as f64 / t.lost as f64;
    println!(
        "retx-ratio_FEC pooled: retransmits={} lost_records={} ratio={ratio:.3} loss={} probe={} nack={} handoff={}",
        t.retx, t.lost, t.loss, t.probe, t.nack, t.handoff
    );
    assert!(t.lost >= 500, "premise: only {} missing records", t.lost);
    assert!(t.handoff > 0, "premise: FEC engaged and handed off nothing");
    assert_eq!(
        t.loss + t.probe + t.nack + t.handoff,
        t.retx,
        "pooled retransmissions not accounted by cause"
    );
    assert!(
        ratio <= RATIO_BOUND,
        "{} retransmissions for {} missing records: {ratio:.3} > {RATIO_BOUND}",
        t.retx,
        t.lost
    );
}

/// Frames the server spends re-announcing the frame dimensions after the
/// first frame (`FRAME_DIMENSIONS_RETRANSMITS` + 1, with margin). Each is a
/// bundle of its own in the ledger, so while they last, every acknowledgement
/// of one is evidence about the datagrams sent before it, and an RTT sample.
/// A scene that wants the probe timeout to be the only thing that can find a
/// lost datagram starts after they are done.
const DIMENSIONS_FRAMES: usize = 12;

/// The script for a "lost only datagram" scene: empty frames until the
/// dimension announcements are over, then one frame with one Solid tile.
fn lone_tile_after_the_dimensions() -> SceneLoad {
    let mut frames: Vec<FrameScript> = (0..DIMENSIONS_FRAMES)
        .map(|_| FrameScript { tiles: vec![] })
        .collect();
    frames.push(FrameScript {
        tiles: vec![(
            (1, 1),
            TileSpec::Solid {
                bgra: [10, 20, 30, 255],
            },
        )],
    });
    SceneLoad::Script(frames)
}

/// The tail: the ONLY datagram of the screen is lost and the screen then stays
/// static (one Solid tile, one datagram, dropped once). Nothing after it will
/// ever be acknowledged, so no threshold can find it, and the client cannot ask
/// for a pass it never heard of. The probe timeout must repair it, with no frame
/// and no heartbeat that matters to wake the server: about one PTO after the
/// send, which before any acknowledgement is RFC 9002's initial 1004 ms.
///
/// Premises: the drop fired and hit the only datagram (the tile appears in no
/// other way: no verdict, no NACK). Outcome: one probe retransmission, the tile
/// on screen, the cache empty, and the repair neither early (before the PTO)
/// nor at the 30 s backstop.
#[tokio::test(start_paused = true)]
async fn p5_a_lost_only_datagram_on_a_static_screen_is_repaired_by_the_probe_on_time() {
    let mut sc = scene(0xB0_B057, 6);
    sc.load = lone_tile_after_the_dimensions();
    sc.drops = DropPlan::new(vec![DropRule {
        tile_x: 1,
        tile_y: 1,
        occurrences: vec![0],
    }]);
    let r = run_browserless_with_links(sc, LinkOverrides::default())
        .await
        .expect("scene ran");
    let i = &r.transport.instr;
    println!(
        "retx-tail drops_fired={:?} pto_fires={} probe_retx={} loss_retx={} nack_retx={} cache_left={}          tile_present={} queued_critical_lat_us={}",
        r.drops_fired,
        i.pto_fires,
        i.pto_probe_retransmits,
        i.loss_retransmits,
        r.retransmit_by_nack,
        r.emitter_cache_entries,
        r.framebuffer.tile_rgba(1, 1).is_some(),
        r.queued_critical_latency_mean_us
    );
    assert_eq!(
        r.drops_fired,
        vec![1],
        "premise: the only datagram was dropped"
    );
    assert_eq!(
        (i.loss_retransmits, r.retransmit_by_nack),
        (0, 0),
        "premise: nothing but the probe could have found it"
    );
    assert!(
        r.framebuffer.tile_rgba(1, 1).is_some(),
        "the lost only datagram was never repaired"
    );
    assert_eq!(i.pto_probe_retransmits, 1);
    assert_eq!(r.emitter_cache_entries, 0);
    assert_probe_on_time(&r);
}

/// On time: the acknowledgement of the retransmission arrives one PTO plus a
/// round trip after the send. The dimension announcements ahead of the tile
/// were acknowledged, so the PTO is the RTT-derived one (RFC 9002 section 6.2:
/// `srtt + max(4 x rttvar, 1 ms) + max_ack_delay`), not the initial 1004 ms.
/// With `rtt` the round trip the scene measured, `srtt = rtt`, `rttvar` is at
/// most `rtt / 2` (its value after the first sample, which only shrinks), and
/// `max_ack_delay` is 5 ms. So the repair is acknowledged no sooner than
/// `2 x rtt` (a PTO below one smoothed round trip would be spurious) and no
/// later than `rtt + (3 x rtt + 5 ms) + rtt`, plus 10 % for the loop's wake.
/// Seconds after that is the 3 s heartbeat or the 30 s backstop.
fn assert_probe_on_time(r: &BrowserlessResult) {
    let rtt = r.critical_latency_mean_us;
    let (lo, hi) = (2 * rtt, (5 * rtt + 5_000) * 11 / 10);
    let lat = r.queued_critical_latency_mean_us;
    assert!(
        rtt > 0 && (lo..=hi).contains(&lat),
        "repaired {lat} us after the send; with a measured round trip of {rtt} us the probe \
         timeout is due between {lo} and {hi} us"
    );
}

/// The probe timeout at scene level: one Solid tile, its only datagram dropped,
/// a static screen and a harness heartbeat only every three seconds. The repair
/// must land one PTO plus a round trip after the send (about 1.03 s).
///
/// This does NOT guard the `pto` term of `next_wake_deadline`. Measured with
/// the term removed: the repair lands at 1.045 s instead of 1.029 s, inside
/// the asserted window, because quinn's own timers keep waking the loop about
/// then. It guards the probe itself (it fires, once, on time, and repairs). The
/// wake term is guarded by the unit tests in `io_bridge/tests.rs`; for the time
/// rule see `p5_wake_the_time_rule_fires_on_time_when_nothing_else_wakes_the_loop`,
/// which does bite.
#[tokio::test(start_paused = true)]
async fn p5_wake_the_probe_fires_on_time_when_nothing_else_wakes_the_loop() {
    // The dimension announcements take one frame each, three seconds apart.
    let mut sc = scene(0xB0_B057, 3 * DIMENSIONS_FRAMES as u64 + 12);
    sc.cadence_us = 3_000_000;
    sc.load = lone_tile_after_the_dimensions();
    sc.drops = DropPlan::new(vec![DropRule {
        tile_x: 1,
        tile_y: 1,
        occurrences: vec![0],
    }]);
    let r = run_browserless_with_links(sc, LinkOverrides::default())
        .await
        .expect("scene ran");
    println!(
        "retx-wake drops_fired={:?} pto_fires={} probe_retx={} queued_critical_lat_us={} tile_present={}",
        r.drops_fired,
        r.transport.instr.pto_fires,
        r.transport.instr.pto_probe_retransmits,
        r.queued_critical_latency_mean_us,
        r.framebuffer.tile_rgba(1, 1).is_some()
    );
    assert_eq!(
        r.drops_fired,
        vec![1],
        "premise: the only datagram was dropped"
    );
    assert!(r.framebuffer.tile_rgba(1, 1).is_some(), "never repaired");
    assert_eq!(r.transport.instr.pto_probe_retransmits, 1);
    // The next heartbeat is 3 s after the tile's frame, far above the window.
    assert_probe_on_time(&r);
}

/// The time rule of loss detection is a wake deadline, at scene level: two
/// Solid tiles in one frame, the first one's datagram dropped, the second one
/// delivered, a static screen and a harness heartbeat only every three seconds.
/// The delivered tile's acknowledgement puts the hole behind the newest
/// acknowledged departure, but with one departure behind it the packet rule
/// (three) cannot declare it. Only the time rule can, 9/8 of a round trip after
/// the hole's departure: that is the `loss_time` term of `next_wake_deadline`.
///
/// What this can and cannot show. Quinn's own timers keep the loop waking about
/// a round trip after the last acknowledgement, so without the term the hole is
/// still declared, just at the next such waking: later by about a sixth of a
/// round trip (measured 57 ms at a 300 ms round trip, 16 ms at 20 ms), not by
/// seconds. Nothing in the harness can silence quinn's timers, so the scene
/// cannot show a stranded repair, only a late one. The property is therefore a
/// tight one, derived from the rule: the repair is acknowledged within the time
/// threshold (9/8 of the round trip) plus one round trip of the send, and the
/// loop may overshoot that by at most a tenth of a round trip. The round trip is
/// the one the delivered tile measured (its acknowledgement latency).
///
/// The scene is a single frame on a perfect link, so it has no chaos; three
/// seeds are run for the record.
#[tokio::test(start_paused = true)]
async fn p5_wake_the_time_rule_fires_on_time_when_nothing_else_wakes_the_loop() {
    for seed in [0xB0_B057u64, 0xB0_B057 ^ 1, 0xB0_B057 ^ 2] {
        let mut sc = scene(seed, 8);
        // A long round trip (300 ms) so that a late waking is many
        // milliseconds, not a rounding error.
        sc.net.delay_us = 150_000;
        sc.cadence_us = 3_000_000;
        sc.load = SceneLoad::Script(vec![FrameScript {
            tiles: vec![
                (
                    (1, 1),
                    TileSpec::Solid {
                        bgra: [10, 20, 30, 255],
                    },
                ),
                (
                    (2, 1),
                    TileSpec::Solid {
                        bgra: [40, 50, 60, 255],
                    },
                ),
            ],
        }]);
        sc.drops = DropPlan::new(vec![DropRule {
            tile_x: 1,
            tile_y: 1,
            occurrences: vec![0],
        }]);
        let r = run_browserless_with_links(sc, LinkOverrides::default())
            .await
            .expect("scene ran");
        let i = &r.transport.instr;
        println!(
            "retx-timerule seed={seed:#x} drops_fired={:?} probe_retx={} losses_declared={} \
             loss_path_resends={} by_nack={} time_rule={} packet_rule={} lat_max_us={} lat_mean_us={} lat_count={}",
            r.drops_fired,
            i.pto_probe_retransmits,
            i.ledger_losses_declared,
            r.loss_path_resends,
            r.retransmit_by_nack,
            i.ledger_lost_time_threshold,
            i.ledger_lost_packet_threshold,
            r.queued_critical_latency_max_us,
            r.queued_critical_latency_mean_us,
            r.queued_critical_latency_count
        );
        assert_eq!(
            r.drops_fired,
            vec![1],
            "premise: only the first datagram was dropped"
        );
        assert!(
            r.framebuffer.tile_rgba(2, 1).is_some(),
            "premise: delivered"
        );
        assert!(r.framebuffer.tile_rgba(1, 1).is_some(), "never repaired");
        assert!(
            r.loss_path_resends >= 1 && r.retransmit_by_nack == 0,
            "premise: the loss path resent, and no NACK did"
        );
        assert!(
            i.ledger_lost_time_threshold >= 1 && i.ledger_lost_packet_threshold == 0,
            "premise: the time rule declared the hole, not the packet rule ({} / {})",
            i.ledger_lost_time_threshold,
            i.ledger_lost_packet_threshold
        );
        assert_eq!(i.pto_probe_retransmits, 0, "the probe did not repair it");
        assert_eq!(
            r.queued_critical_latency_count, 2,
            "premise: two tiles timed"
        );
        // Two samples: the delivered tile's (one round trip) and the repaired
        // one's (the longer).
        let rtt = 2 * r.queued_critical_latency_mean_us - r.queued_critical_latency_max_us;
        let due = rtt * 9 / 8 + rtt;
        let slack = rtt / 10;
        assert!(
            r.queued_critical_latency_max_us <= due + slack,
            "seed {seed:#x}: the repair was acknowledged {} us after its send; the time rule is \
             due {} us after it (9/8 x {rtt} us + {rtt} us), and the loop may overshoot by {} us",
            r.queued_critical_latency_max_us,
            due,
            slack
        );
    }
}

/// Seed 0x22 (a missing wake term would strand tiles): the
/// churning screen of `scene()` for 5 s, then silence, over 2 % burst loss and
/// 2 % / 5 % i.i.d. loss, 20 s in all, on five seeds. Everything the server
/// owes is in the first 5 s. At the end, under every loss model: every pass has
/// been acknowledged (the retransmit cache is empty) and every tile is on
/// screen.
///
/// History. This arm used to accept permanent stranding for the burst model
/// ("not a convergence gate"): at seed 0x22 it left 24 to 33 passes owed
/// however long the scene ran, all of them in quinn's datagram FIFO while quinn
/// waited for its own loss-recovery timer, 5.6 s away and doubling. That was
/// the harness, not the product: the netsim's Gilbert-Elliott chain advanced
/// per datagram, so a burst lasted eight datagrams however far apart quinn's
/// backed-off probes were, and every probe died inside it. The chain now
/// advances with virtual time (`netsim::burst`), a burst is a few
/// milliseconds, and a probe seconds later finds the link up. With that
/// fixed, the burst arm converges like the i.i.d. arms, so it is held to the
/// same assertions. (Mutation: build the burst model with
/// `GilbertElliott::from_rate_and_burst_per_datagram` and seed 0x22 leaves
/// passes owed again.)
#[tokio::test(start_paused = true)]
async fn p5_seed_0x22_converges_once_the_churn_stops() {
    let ge = GilbertElliott::from_rate_and_burst(RATE, BURST, 1.0).expect("feasible");
    for seed in [0x22u64, 0xB0_B057, 0xB0_B157, 0xB0_B257, 0xB0_B357] {
        for (model, links) in [
            ("iid2%", s2c_only(|p| p.loss = 0.02)),
            ("iid5%", s2c_only(|p| p.loss = 0.05)),
            ("burst2%", s2c_only(|p| ge.apply_to(p))),
        ] {
            let mut sc = scene(seed, 20);
            let profile = LoadProfile {
                cadence_us: PRODUCTION_CADENCE_US,
                churn: Churn::Region { tiles_per_tick: 32 },
            };
            sc.load = SceneLoad::Script(profile.frames_for(
                Duration::from_secs(5),
                COLS as u8,
                ROWS as u8,
            ));
            let r = run_browserless_with_links(sc, links)
                .await
                .expect("scene ran");
            println!(
                "retx-seed22 seed={seed:#x} {model}: dropped={} retx={} cache_left={} tiles={} nack_hit={} pto_fires={}",
                r.s2c_datagrams_dropped,
                r.retransmit_attempts_total,
                r.emitter_cache_entries,
                tiles_present(&r),
                r.nack_hit,
                r.transport.instr.pto_fires
            );
            assert!(r.s2c_datagrams_dropped > 0, "{seed:#x} {model}: premise");
            assert_eq!(
                r.emitter_cache_entries, 0,
                "{seed:#x} {model}: passes still owed 15 s after the churn stopped"
            );
            assert_eq!(
                tiles_present(&r),
                (COLS * ROWS) as usize,
                "{seed:#x} {model}: tiles missing"
            );
        }
    }
}

/// A burst longer than the PTO. The 8 ms bursts of the arm above end before
/// any timer fires, so they say nothing about a link that is down for whole
/// seconds. Here the Bad state lasts 1.5 s on average (30 % of the time, so a
/// burst begins inside the first seconds of every seed), under the same 5 s
/// of churn and then silence, 30 s in all. Outcome, on every run: once the
/// burst is over, every pass is acknowledged and every tile is on screen.
///
/// Premises, over the twelve seeds: the link dropped datagrams in every run,
/// and in at least two the probe timeout itself repaired something
/// (`pto_probe_retransmits`; measured 3 of 12, with quinn's PTO firing in 9).
/// The last is a count over seeds, not a claim about any
/// one: the scene is chaotic, and a seed may place its bursts only on content
/// a later frame supersedes (every lost record's cache entry already gone:
/// `verdict_content_gone`), so that nothing is owed. Bundling makes that more
/// likely than it was (a bundle carries a frame's tiles, and a burst takes the
/// whole bundle, which a later frame then replaces), so the seeds are a
/// sample of twelve: with eight, the growth gate's change to the estimate's
/// timeline (`growth_gate.rs`) moved the bursts so that one run in eight was
/// left for the probe to repair, while recovery itself held on every run.
///
/// This is the case the time-based chain exists to make testable: a
/// per-datagram chain cannot express "down for 1.5 s" to a sender that sends
/// one probe per backoff period.
#[tokio::test(start_paused = true)]
async fn p5_a_burst_longer_than_the_pto_is_recovered_from() {
    const PROBE_REPAIRED_RUNS_MIN: usize = 2;
    const RATIO_SEEDS: u64 = 12;
    /// 9 of the 12 seeds were lossy when measured; one fewer is the floor, so
    /// a worsening shows instead of being skipped away.
    const LOSSY_RUNS_MIN: usize = 8;
    let ge = GilbertElliott::from_rate_and_burst_us(0.30, 1_500_000.0, 1.0).expect("feasible");
    let mut probe_repaired_runs = 0usize;
    let mut lossy_runs = 0usize;
    for seed in (0..RATIO_SEEDS).map(|i| 0xB0_B057 ^ (i * 0x100)) {
        let mut sc = scene(seed, 30);
        let profile = LoadProfile {
            cadence_us: PRODUCTION_CADENCE_US,
            churn: Churn::Region { tiles_per_tick: 32 },
        };
        sc.load =
            SceneLoad::Script(profile.frames_for(Duration::from_secs(5), COLS as u8, ROWS as u8));
        let r = run_browserless_with_links(sc, s2c_only(|p| ge.apply_to(p)))
            .await
            .expect("scene ran");
        println!(
            "retx-longburst seed={seed:#x}: offered={} dropped={} retx={} cache_left={} tiles={} pto_fires={} probe_retx={}",
            r.s2c_datagrams_offered,
            r.s2c_datagrams_dropped,
            r.retransmit_attempts_total,
            r.emitter_cache_entries,
            tiles_present(&r),
            r.transport.instr.pto_fires,
            r.transport.instr.pto_probe_retransmits
        );
        // A 30 % chain in bursts of 1.5 s can leave a 5 s run untouched
        // (which seeds those are follows what the server sent and when, so it
        // moves with the protocol). Such a run proves nothing, so it is
        // counted against the premise below instead of failing here. Measured
        // after the client's periodic FEEDBACK went (wire cleanup #521, task
        // 2): 9 of the 12 seeds are lossy (the other three: indices 4, 6 and
        // 10), and the probe repaired something in 2 (indices 0 and 11).
        if r.s2c_datagrams_dropped == 0 {
            continue;
        }
        lossy_runs += 1;
        // The runs where the probe itself repaired something: a retransmission
        // the probe timeout asked for, not just a PTO firing with nothing owed
        // and not a repair some other path made.
        probe_repaired_runs += usize::from(r.transport.instr.pto_probe_retransmits > 0);
        assert_eq!(
            r.emitter_cache_entries, 0,
            "{seed:#x}: passes still owed after the burst ended"
        );
        assert_eq!(
            tiles_present(&r),
            (COLS * ROWS) as usize,
            "{seed:#x}: tiles missing"
        );
        assert_eq!(
            r.stale_generation_tiles, 0,
            "{seed:#x}: a tile still shows an older frame than the last one sent"
        );
    }
    assert!(
        lossy_runs >= LOSSY_RUNS_MIN,
        "premise: only {lossy_runs} of {RATIO_SEEDS} runs saw any loss (9 measured)"
    );
    assert!(
        probe_repaired_runs >= PROBE_REPAIRED_RUNS_MIN,
        "the probe repaired something in only {probe_repaired_runs} of {RATIO_SEEDS} runs"
    );
}

/// Before/after of the burst chain, for the PR that made it time-based:
/// three burst scenes x five seeds x {per-datagram ("old"), time-based
/// ("new")}, one `SWEEP` line per run. Report-only; run with
/// `--ignored --nocapture sweep_per_datagram_versus_time_chain`.
#[tokio::test(start_paused = true)]
#[ignore = "report-only before/after sweep, 30 scenes (~2 min); run on demand"]
async fn sweep_per_datagram_versus_time_chain() {
    let seeds = [0x22u64, 0xB0_B057, 0xB0_B157, 0xB0_B257, 0xB0_B357];
    for model in ["old", "new"] {
        for (scn, rate) in [("churn2", 0.02f64), ("p5_5", 0.05), ("s22_2", 0.02)] {
            let ge = if model == "old" {
                GilbertElliott::from_rate_and_burst_per_datagram(rate, BURST, 1.0)
            } else {
                GilbertElliott::from_rate_and_burst(rate, BURST, 1.0)
            }
            .expect("feasible");
            for seed in seeds {
                let sc = match scn {
                    "churn2" => scene(seed, 12),
                    "p5_5" => p5_scene(seed, 10),
                    _ => {
                        let mut sc = scene(seed, 20);
                        sc.load = SceneLoad::Script(
                            LoadProfile {
                                cadence_us: PRODUCTION_CADENCE_US,
                                churn: Churn::Region { tiles_per_tick: 32 },
                            }
                            .frames_for(
                                Duration::from_secs(5),
                                COLS as u8,
                                ROWS as u8,
                            ),
                        );
                        sc
                    }
                };
                let r = run_browserless_with_links(sc, s2c_only(|p| ge.apply_to(p)))
                    .await
                    .expect("scene ran");
                let dropped = r.s2c_datagrams_dropped;
                println!(
                    "SWEEP {model} {scn} {seed:#x}: offered={} dropped={} realised={:.4} retx={} \
                     ratio={:.3} runs={} mean_run={:.2} tiles={}/256 stranded={} cache_left={} \
                     crit_n={} crit_mean_us={} crit_max_us={} pto_fires={}",
                    r.s2c_datagrams_offered,
                    dropped,
                    dropped as f64 / r.s2c_datagrams_offered.max(1) as f64,
                    r.retransmit_attempts_total,
                    r.retransmit_attempts_total as f64 / dropped.max(1) as f64,
                    r.s2c_loss_runs,
                    r.s2c_mean_loss_run(),
                    tiles_present(&r),
                    256 - tiles_present(&r),
                    r.emitter_cache_entries,
                    r.critical_latency_count,
                    r.critical_latency_mean_us,
                    r.critical_latency_max_us,
                    r.transport.instr.pto_fires,
                );
            }
        }
    }
}
