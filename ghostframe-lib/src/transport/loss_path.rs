// SPDX-License-Identifier: AGPL-3.0-or-later
//! The loss path, as a function of the two things it joins:
//! the transmission ledger (what is outstanding, in departure order) and the
//! reliable emitter (what content is still current, and the probe timer).
//!
//! Kept apart from `IoBridge` so the scripted-path tests drive exactly the code
//! production runs.

use crate::transport::reliable_emitter::{Content, ReliableTileEmitter, RetxCause, RetxRequest};
use crate::transport::rtt_estimator::RttEstimator;
use crate::transport::transmission_ledger::{LossReason, Transmission, TransmissionLedger};
use std::time::{Duration, Instant};

/// Transmissions a probe sends. The same number bounds the deferred passes
/// resent in one turn, but those are a separate allowance: a probe is the
/// connection's one timer, a deferred pass has its own.
pub(crate) const PROBE_COUNT: usize = 2;
/// Records looked at from the back of the departure order when probing.
pub(crate) const PROBE_SCAN: usize = 32;
/// Rounds of `PROBE_SCAN` records a probe looks through while records keep
/// being removed (content gone): 1,024 records at most.
pub(crate) const PROBE_MAX_ROUNDS: usize = 32;

/// RFC 9002 section 6.1.2's time threshold, `9/8 x max(srtt, latest_rtt)`. The
/// ledger's time rule (`TransmissionLedger::detect_losses_at`) declares a
/// transmission lost when a later departure has been acknowledged and
/// `departure + threshold + reo <= now` (`reo` the learned reordering window,
/// zero until a verdict was contradicted); a patient record's threshold is
/// longer. The estimator is the emitter's own (departure-based, application
/// acknowledgements), not quinn's: the acknowledgement being waited for is the
/// application's.
pub(crate) fn time_threshold(rtt: &RttEstimator) -> Duration {
    rtt.srtt().max(rtt.latest_rtt()) * 9 / 8
}

/// One retransmission the loss path queued for frame content. `origin` is
/// the bundle whose verdict or probe triggered it, when known. Deferred
/// resends carry the judged record id rather than a bundle id, so they leave
/// this `None` instead of exporting a record id as `bundle_seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetxEvent {
    pub content: Content,
    pub origin: Option<u32>,
    pub cause: RetxCause,
}

/// What a pass of the loss path decided.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    /// Transmissions declared lost, with their cause, to be reported to the
    /// estimators.
    pub lost: Vec<(u32, Transmission, LossReason)>,
    /// Retransmissions queued on the emitter.
    pub retx_queued: u64,
    /// Queued retransmissions observed for trace events; only populated when
    /// the caller asked (`record_retx`), empty with no allocation otherwise.
    pub retx_events: Vec<RetxEvent>,
    /// Outstanding H.264 fragments the probe found with no content to send
    /// (trimmed or superseded): forgotten with no verdict, so not in `lost`.
    pub forgotten: Vec<u32>,
    /// The H.264 fragments among the records of those transmissions: the
    /// ledger identity counts fragments, not bundles.
    pub forgotten_h264_records: u64,
    /// Records of lost or probed transmissions that belong to an FEC block
    /// still owed their content outcome: no retransmit was requested for them
    /// (`protected_timer_suppressed`).
    pub protected_suppressed: u64,
    /// Blocks whose repair rows the probe wants in place of a source resend
    /// (at most one per block per probe).
    pub repair_asks: Vec<u16>,
}

/// Declare lost what the acknowledgements so far put out of contention (packet
/// and time threshold), and queue one retransmission for each whose content is
/// still current. Also resends the passes earlier verdicts declined whose own
/// backed-off deadline has come (at most `PROBE_COUNT` a turn), so they do not
/// wait for the connection's probe timer, which acknowledgements keep from
/// expiring.
///
/// `protected(bundle_seq)` names the FEC block of a bundle whose content the
/// block still owes an outcome (`BlockTable::protected_block`, i.e.
/// `on_verdict` is `Park` or `Skip`). Such a transmission is declared lost, as
/// congestion state, but its records are not retransmitted: the block's
/// repairs, RECOVERED, DECLINED or its deadline decide.
pub(crate) fn detect(
    ledger: &mut TransmissionLedger,
    emitter: &mut ReliableTileEmitter,
    now: Instant,
    mut protected: impl FnMut(u32) -> Option<u16>,
    record_retx: bool,
) -> Outcome {
    let thr = time_threshold(&emitter.rtt);
    let mut out = Outcome::default();
    for (ws, tx, reason) in ledger.detect_losses_at(now, thr) {
        // Each record is repaired under its own wire_seq (what the emitter's
        // `latest_ws` / `judged_ws` know it by), not the ledger key.
        let is_protected = protected(ws).is_some();
        for (record_ws, content) in tx.records() {
            if is_protected {
                out.protected_suppressed += 1;
                continue;
            }
            if emitter.request_retransmit(content, record_ws, RetxCause::Loss)
                == RetxRequest::Queued
            {
                out.retx_queued += 1;
                if record_retx {
                    out.retx_events.push(RetxEvent {
                        content,
                        origin: Some(ws),
                        cause: RetxCause::Loss,
                    });
                }
            }
        }
        out.lost.push((ws, tx, reason));
    }
    for (key, judged_ws) in emitter.take_due_deferred(now, PROBE_COUNT) {
        if emitter.request_retransmit(key, judged_ws, RetxCause::Probe) == RetxRequest::Queued {
            out.retx_queued += 1;
            if record_retx {
                out.retx_events.push(RetxEvent {
                    content: key,
                    origin: None,
                    cause: RetxCause::Probe,
                });
            }
        }
    }
    out
}

/// The probe timeout as the tail probe. One timer per connection, not per
/// pass: when it expires, the newest one or two outstanding transmissions are
/// sent again, never the whole set. That draws an acknowledgement, and the
/// acknowledgement lets threshold loss find whatever else was lost.
///
/// A transmission whose content is gone (acknowledged through another
/// transmission, or superseded) has nothing to send and is declared lost on the
/// spot, so a dead tail cannot occupy the probe forever. One whose pass has a
/// newer transmission in flight is skipped: that one is what the next
/// acknowledgement is waiting for.
///
/// The timer restarts at every expiry even when nothing was probed, so a timer
/// with no candidates does not spin. Returns `None` while it is not due.
///
/// A candidate that `protected` puts in an FEC block is not sent again: the
/// probe asks for one new repair row of that block instead
/// (`Outcome::repair_asks`), a transmission of its own that draws the
/// acknowledgement just the same.
pub(crate) fn probe(
    ledger: &mut TransmissionLedger,
    emitter: &mut ReliableTileEmitter,
    now: Instant,
    mut protected: impl FnMut(u32) -> Option<u16>,
    record_retx: bool,
) -> Option<Outcome> {
    if !emitter.pto_due(now) {
        return None;
    }
    emitter.note_pto_fire(now);
    let mut out = Outcome::default();
    // Transmissions whose content is gone are declared lost and leave the
    // ledger, so they do not count against the scan: look again until a round
    // removes nothing or two probes are queued. A positional cursor into the
    // ledger's departure order keeps a round from reading an entry twice, and
    // `PROBE_MAX_ROUNDS` bounds the whole.
    let mut cursor = 0usize;
    'rounds: for _ in 0..PROBE_MAX_ROUNDS {
        let candidates = ledger.scan_outstanding(&mut cursor, PROBE_SCAN, PROBE_SCAN);
        if candidates.is_empty() {
            break;
        }
        let mut removed = false;
        for (ws, tx) in candidates {
            if out.retx_queued as usize + out.repair_asks.len() >= PROBE_COUNT {
                break 'rounds;
            }
            if let Some(block) = protected(ws) {
                out.protected_suppressed += tx.records.len() as u64;
                if !out.repair_asks.contains(&block) {
                    out.repair_asks.push(block);
                }
                continue;
            }
            // One request per record, under the record's own wire_seq. The
            // transmission is only forgotten or declared lost when every
            // record's content is gone.
            let mut queued = 0u64;
            let mut gone = 0usize;
            let mut gone_h264 = false;
            for (record_ws, content) in tx.records() {
                match emitter.request_retransmit(content, record_ws, RetxCause::Probe) {
                    RetxRequest::Queued => {
                        queued += 1;
                        if record_retx {
                            out.retx_events.push(RetxEvent {
                                content,
                                origin: Some(ws),
                                cause: RetxCause::Probe,
                            });
                        }
                    }
                    RetxRequest::ContentGone => {
                        gone += 1;
                        // An H.264 fragment whose cache entry is gone was
                        // trimmed by the cache bound or superseded by an IDR:
                        // it was not necessarily lost, and no one will send
                        // it again. Forget it; a verdict would report a loss
                        // to goog_cc that nothing observed.
                        gone_h264 |= matches!(content, Content::H264Frag { .. });
                    }
                    RetxRequest::NewerInFlight
                    | RetxRequest::AlreadyQueued
                    | RetxRequest::Deferred
                    | RetxRequest::NotRetransmitted
                    | RetxRequest::Disabled => {}
                }
            }
            out.retx_queued += queued;
            if queued == 0 && gone == tx.records.len() && gone > 0 {
                if gone_h264 {
                    if ledger.forget_outstanding(ws).is_some() {
                        out.forgotten.push(ws);
                        out.forgotten_h264_records += tx
                            .records()
                            .filter(|(_, c)| matches!(c, Content::H264Frag { .. }))
                            .count() as u64;
                        removed = true;
                    }
                } else if let Some(tx) = ledger.declare_lost_by_pto(ws) {
                    out.lost.push((ws, tx, LossReason::Pto));
                    removed = true;
                }
            }
        }
        if !removed {
            break;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::reliable_emitter::EmitKey;
    use crate::transport::transmission_ledger::Transmission;
    use bytes::Bytes;

    fn pass(i: u32) -> Bytes {
        Bytes::from(
            ghostframe_protocol::record::TileRecord {
                codec: crate::transport::protocol::Codec::PalRle,
                repaint: false,
                pass: 0,
                frame_seq: i,
                tile_x: 0,
                tile_y: 0,
                generation: 1,
                payload: &[0u8; 11],
            }
            .encode(),
        )
    }

    /// `n` passes sent and departed at `t0`, in the emitter and the ledger.
    fn sent(n: u32, t0: Instant) -> (ReliableTileEmitter, TransmissionLedger, Vec<(EmitKey, u32)>) {
        let mut e = ReliableTileEmitter::new(t0);
        e.rtt.on_sample(Duration::from_millis(40));
        let mut l = TransmissionLedger::new(4096);
        let mut sent = Vec::new();
        for i in 0..n {
            let key = EmitKey::new(i, 0, 0, 0);
            e.submit_one(key, pass(i), t0, None, t0);
            for em in e.take_transmissions() {
                l.record(
                    em.wire_seq,
                    t0,
                    Transmission {
                        emit_us: 0,
                        wire_bytes: em.wire_bytes,
                        records: smallvec::smallvec![(em.wire_seq, key.into())],
                        depart_us: None,
                        dep_idx: None,
                        info_at: Default::default(),
                    },
                );
                l.mark_departed(em.wire_seq, t0, 0);
                e.on_departed(em.wire_seq, t0);
                sent.push((key, em.wire_seq));
            }
        }
        (e, l, sent)
    }

    /// Records whose content is gone are removed as the probe meets them and do
    /// not use up its scan: a live pass behind 100 of them is still probed.
    #[test]
    fn a_dead_tail_longer_than_the_scan_does_not_hide_the_live_pass_behind_it() {
        let t0 = Instant::now();
        let (mut e, mut l, sent) = sent(104, t0);
        // The newest 100 were acknowledged through another transmission or
        // superseded: their cache entries are gone, the ledger records stay.
        for (key, _) in &sent[4..] {
            e.on_ack(&[*key]);
        }
        let due = e.pto_deadline().expect("running");
        let out = probe(&mut l, &mut e, due, |_| None, false).expect("due");
        assert_eq!(out.lost.len(), 100, "the dead tail is declared lost");
        assert_eq!(out.retx_queued, 2, "and the live passes behind it probed");
        const { assert!(100 > PROBE_SCAN) };
    }

    /// A loss verdict keeps its cause and records a queued retransmit only
    /// when the caller asks (the capture-active path).
    #[test]
    fn outcome_keeps_loss_reason_and_records_retx_events_only_when_requested() {
        let t0 = Instant::now();
        let (mut e, mut l, sent1) = sent(2, t0);
        let (_, newest_ws) = sent1[1];
        let ack_at = t0 + Duration::from_millis(60);
        assert!(
            l.resolve_at(newest_ws, Some((ack_at, Duration::from_millis(40))))
                .is_some()
        );
        let out = detect(&mut l, &mut e, ack_at, |_| None, true);
        assert_eq!(out.lost.len(), 1);
        let (lost_ws, lost_tx, reason) = &out.lost[0];
        assert_eq!(*lost_ws, sent1[0].1);
        assert_eq!(*reason, LossReason::Time);
        assert_eq!(lost_tx.records.len(), 1);
        assert_eq!(out.retx_events.len(), 1, "one queued retransmit observed");
        let ev = out.retx_events[0];
        assert_eq!(ev.content, Content::Tile(sent1[0].0));
        assert_eq!(ev.origin, Some(sent1[0].1));
        assert_eq!(ev.cause, RetxCause::Loss);

        // record_retx=false: same verdict and retx, but no event allocation.
        let (mut e, mut l, sent2) = sent(2, t0);
        let (_, newest_ws) = sent2[1];
        assert!(
            l.resolve_at(newest_ws, Some((ack_at, Duration::from_millis(40))))
                .is_some()
        );
        let out = detect(&mut l, &mut e, ack_at, |_| None, false);
        assert_eq!(out.lost.len(), 1);
        assert_eq!(out.lost[0].2, LossReason::Time);
        assert_eq!(out.retx_queued, 1);
        assert!(out.retx_events.is_empty());
    }

    /// The probe records queued retransmit events only when the caller asks
    /// (the capture-active path); `false` leaves the vector empty.
    #[test]
    fn probe_records_retx_events_only_when_requested() {
        let t0 = Instant::now();
        let (mut e, mut l, passes) = sent(2, t0);
        let due = e.pto_deadline().expect("running");
        let out = probe(&mut l, &mut e, due, |_| None, true).expect("due");
        assert_eq!(out.retx_queued, 2);
        assert_eq!(out.retx_events.len(), 2, "one event per queued probe retx");
        for ev in &out.retx_events {
            assert_eq!(ev.cause, RetxCause::Probe);
            let key = ev.content.tile().expect("tile pass");
            assert!(passes.iter().any(|(sent_key, _)| *sent_key == key));
            assert!(
                ev.origin
                    .is_some_and(|origin| { passes.iter().any(|(_, ws)| *ws == origin) })
            );
        }

        let (mut e, mut l, _sent) = sent(2, t0);
        let due = e.pto_deadline().expect("running");
        let out = probe(&mut l, &mut e, due, |_| None, false).expect("due");
        assert_eq!(out.retx_queued, 2);
        assert!(out.retx_events.is_empty());
    }

    /// A probe that queues nothing still restarts the timer, backed off: it
    /// neither spins nor repeats at the same interval.
    #[test]
    fn a_probe_that_queues_nothing_still_backs_off() {
        let t0 = Instant::now();
        let (mut e, mut l, sent) = sent(2, t0);
        // Both passes have a newer transmission in flight (a NACK repair each),
        // so the probe has nothing to send.
        for (key, ws) in &sent {
            e.on_nack(&[*key], t0);
            let _ = ws;
        }
        let mut n = 0;
        e.tick_nacks_budgeted(t0, usize::MAX, usize::MAX, &mut n);
        let first = e.pto_deadline().expect("running");
        let out = probe(&mut l, &mut e, first, |_| None, false).expect("due");
        assert_eq!(out.retx_queued, 0, "premise: nothing queued");
        let second = e.pto_deadline().expect("restarted");
        assert!(second > first, "the timer restarted");
        let interval1 = second.duration_since(first);
        let out = probe(&mut l, &mut e, second, |_| None, false).expect("due again");
        assert_eq!(out.retx_queued, 0);
        let third = e.pto_deadline().unwrap();
        assert!(
            third.duration_since(second) > interval1,
            "and backs off: {:?} then {:?}",
            interval1,
            third.duration_since(second)
        );
    }
}

#[cfg(test)]
mod deferred_tests {
    use super::*;
    use crate::transport::reliable_emitter::EmitKey;
    use crate::transport::reliable_emitter::emitter::LOSS_RETX_MAX_ATTEMPTS;
    use crate::transport::transmission_ledger::Transmission;
    use bytes::Bytes;

    fn pass(i: u32) -> Bytes {
        Bytes::from(
            ghostframe_protocol::record::TileRecord {
                codec: crate::transport::protocol::Codec::PalRle,
                repaint: false,
                pass: 0,
                frame_seq: i,
                tile_x: 0,
                tile_y: 0,
                generation: 1,
                payload: &[0u8; 11],
            }
            .encode(),
        )
    }

    /// Put what the emitter sent on the books, departed at `at`.
    fn book(e: &mut ReliableTileEmitter, l: &mut TransmissionLedger, at: Instant) {
        for em in e.take_transmissions() {
            l.record(
                em.wire_seq,
                at,
                Transmission {
                    emit_us: 0,
                    wire_bytes: em.wire_bytes,
                    records: smallvec::smallvec![(em.wire_seq, em.content)],
                    depart_us: None,
                    dep_idx: None,
                    info_at: Default::default(),
                },
            );
            l.mark_departed(em.wire_seq, at, 0);
            e.on_departed(em.wire_seq, at);
        }
    }

    /// `key` sent at `t`, then lost and resent by verdicts `lost_times` times,
    /// each resend a second apart. Returns the clock after the last.
    fn lost_n_times(
        e: &mut ReliableTileEmitter,
        l: &mut TransmissionLedger,
        key: EmitKey,
        lost_times: u8,
        t0: Instant,
    ) -> Instant {
        let mut t = t0;
        e.submit_one(key, pass(key.frame_seq), t, None, t);
        book(e, l, t);
        for _ in 0..lost_times {
            let ws = e.cache.get(&key).unwrap().latest_ws;
            assert_eq!(
                l.declare_lost_by_pto(ws)
                    .and_then(|x| x.records().next().and_then(|(_, c)| c.tile())),
                Some(key)
            );
            assert_eq!(
                e.request_retransmit(key, ws, RetxCause::Loss),
                RetxRequest::Queued
            );
            t += Duration::from_secs(1);
            e.tick(t, usize::MAX);
            book(e, l, t);
        }
        t
    }

    /// A pass lost four times running: the verdict on its last transmission is
    /// declined (it has been resent `LOSS_RETX_MAX_ATTEMPTS` times) and that
    /// transmission is tombstoned, so the ledger shows nothing outstanding for
    /// it. It is resent at its own backed-off deadline, found by `detect`, while
    /// acknowledgements of other passes keep arriving, so the connection's probe
    /// timer never expires. Before this it waited for that timer (or the 30 s
    /// backstop): the seed 0x22 burst scene left 24 passes owed that way.
    #[test]
    fn a_deferred_pass_is_resent_at_its_own_deadline_while_acknowledgements_flow() {
        let t0 = Instant::now();
        let mut e = ReliableTileEmitter::new(t0);
        e.rtt.on_sample(Duration::from_millis(40));
        let mut l = TransmissionLedger::new(256);
        let key = EmitKey::new(1, 0, 0, 0);
        let mut t = lost_n_times(&mut e, &mut l, key, LOSS_RETX_MAX_ATTEMPTS, t0);
        let ws = e.cache.get(&key).unwrap().latest_ws;
        l.declare_lost_by_pto(ws).expect("outstanding");
        assert_eq!(
            e.request_retransmit(key, ws, RetxCause::Loss),
            RetxRequest::Deferred
        );
        assert_eq!(
            l.newest_outstanding(8, 8).len(),
            0,
            "premise: nothing outstanding for the probe to find"
        );
        let sent_at = e.cache.get(&key).unwrap().last_sent_at;
        let first_interval = e.pto_at(LOSS_RETX_MAX_ATTEMPTS);
        let due = e.next_deferred_due().expect("deferred");
        assert_eq!(due, sent_at + first_interval);

        // Acknowledgements of other traffic keep arriving every 10 ms: the
        // connection's probe timer, which restarts at each, never expires.
        let mut probe_fired = false;
        let mut queued_at = None;
        while t < due + Duration::from_millis(50) {
            t += Duration::from_millis(10);
            e.note_ack(t);
            if e.pto_due(t) {
                probe_fired = true;
            }
            let out = detect(&mut l, &mut e, t, |_| None, true);
            if out.retx_queued > 0 && queued_at.is_none() {
                assert_eq!(out.retx_events.len(), 1);
                assert_eq!(
                    out.retx_events[0].origin, None,
                    "deferred resend must not export the judged record id as bundle_seq"
                );
                queued_at = Some(t);
            }
        }
        assert!(
            !probe_fired,
            "premise: acknowledgements kept the probe quiet"
        );
        let queued_at = queued_at.expect("the deferred pass was resent");
        assert!(
            queued_at >= due && queued_at < due + Duration::from_millis(20),
            "at its deadline ({due:?}), not before or long after: {queued_at:?}"
        );
        // Sent, and lost again: the next deferral backs off.
        e.tick(queued_at, usize::MAX);
        book(&mut e, &mut l, queued_at);
        let ws = e.cache.get(&key).unwrap().latest_ws;
        l.declare_lost_by_pto(ws).expect("outstanding");
        assert_eq!(
            e.request_retransmit(key, ws, RetxCause::Loss),
            RetxRequest::Deferred
        );
        let second_interval = e.next_deferred_due().unwrap() - queued_at;
        assert!(
            second_interval > first_interval,
            "{first_interval:?} then {second_interval:?}"
        );
    }

    /// A client asking for a pass again says nothing about the path losing it:
    /// NACK repairs do not use up the loss path's allowance.
    #[test]
    fn nack_repairs_do_not_count_toward_giving_up_on_verdicts() {
        let t0 = Instant::now();
        let mut e = ReliableTileEmitter::new(t0);
        e.rtt.on_sample(Duration::from_millis(40));
        let mut l = TransmissionLedger::new(256);
        let key = EmitKey::new(1, 0, 0, 0);
        e.submit_one(key, pass(1), t0, None, t0);
        book(&mut e, &mut l, t0);
        for _ in 0..LOSS_RETX_MAX_ATTEMPTS + 2 {
            e.on_nack(&[key], t0);
            let mut n = 0;
            e.tick_nacks_budgeted(t0, usize::MAX, usize::MAX, &mut n);
            book(&mut e, &mut l, t0);
        }
        assert!(e.cache.get(&key).unwrap().attempts > LOSS_RETX_MAX_ATTEMPTS);
        let ws = e.cache.get(&key).unwrap().latest_ws;
        assert_eq!(
            e.request_retransmit(key, ws, RetxCause::Loss),
            RetxRequest::Queued,
            "five NACK repairs, no loss-path resend: a verdict still resends"
        );
    }

    /// The entry names the transmission judged. If anything resends the pass
    /// first, the entry is moot and dropped.
    #[test]
    fn a_deferred_entry_is_dropped_when_the_pass_has_been_resent_or_acknowledged() {
        let t0 = Instant::now();
        let mut e = ReliableTileEmitter::new(t0);
        e.rtt.on_sample(Duration::from_millis(40));
        let mut l = TransmissionLedger::new(256);
        let defer = |e: &mut ReliableTileEmitter, l: &mut TransmissionLedger, k: EmitKey| {
            let t = lost_n_times(e, l, k, LOSS_RETX_MAX_ATTEMPTS, t0);
            let ws = e.cache.get(&k).unwrap().latest_ws;
            l.declare_lost_by_pto(ws).unwrap();
            assert_eq!(
                e.request_retransmit(k, ws, RetxCause::Loss),
                RetxRequest::Deferred
            );
            t
        };
        let a = EmitKey::new(1, 0, 0, 0);
        let b = EmitKey::new(2, 1, 0, 0);
        let c = EmitKey::new(3, 2, 0, 0);
        let t = defer(&mut e, &mut l, a);
        defer(&mut e, &mut l, b);
        defer(&mut e, &mut l, c);
        assert_eq!(e.deferred_len(), 3);
        // a is repaired on the client's request, b is acknowledged, c waits.
        e.on_nack(&[a], t);
        let mut n = 0;
        e.tick_nacks_budgeted(t, usize::MAX, usize::MAX, &mut n);
        e.on_ack(&[b]);
        let far = t + Duration::from_secs(60);
        let due = e.take_due_deferred(far, 8);
        assert_eq!(
            due.iter()
                .map(|(k, _)| k.tile().unwrap())
                .collect::<Vec<_>>(),
            vec![c],
            "a was resent since the verdict, b is acknowledged"
        );
        assert_eq!(
            e.deferred_len(),
            0,
            "the moot ones were dropped as they surfaced"
        );
    }
}

/// The probe timeout and H.264 fragments. The hazard these guard: the probe
/// declares lost, on the spot, a transmission whose content is gone. A
/// fragment the emitter kept no entry for would be gone, so one acknowledgement
/// stall would turn every outstanding fragment into a loss reported to goog_cc.
#[cfg(test)]
mod h264_tests {
    use super::*;
    use crate::transport::protocol::fragment_frame;
    use crate::transport::reliable_emitter::Content;
    use crate::transport::reliable_emitter::h264::H264Submit;
    use crate::transport::transmission_ledger::Transmission;
    use bytes::Bytes;

    const FRAG: usize = 100;

    /// Frames 1..=`frames` of `frags` fragments each (frame 1 an IDR), sent and
    /// departed at `t0`, booked in the ledger.
    fn sent_frames(
        frames: u32,
        frags: usize,
        t0: Instant,
    ) -> (
        ReliableTileEmitter,
        TransmissionLedger,
        Vec<(u32, u16, u32)>,
    ) {
        let mut e = ReliableTileEmitter::new(t0);
        e.rtt.on_sample(Duration::from_millis(40));
        let mut l = TransmissionLedger::new(4096);
        let mut sent = Vec::new();
        for f in 1..=frames {
            let dgs = fragment_frame(f, f == 1, &vec![7u8; FRAG * frags], FRAG).unwrap();
            for (i, dg) in dgs.into_iter().enumerate() {
                e.submit_h264_fragment(
                    H264Submit {
                        frame_seq: f,
                        frag_idx: i as u16,
                        is_idr: f == 1,
                        bytes: Bytes::from(dg),
                        queued_at: t0,
                        probe: None,
                    },
                    t0,
                );
            }
        }
        for em in e.take_transmissions() {
            l.record(
                em.wire_seq,
                t0,
                Transmission {
                    emit_us: 0,
                    wire_bytes: em.wire_bytes,
                    records: smallvec::smallvec![(em.wire_seq, em.content)],
                    depart_us: None,
                    dep_idx: None,
                    info_at: Default::default(),
                },
            );
            l.mark_departed(em.wire_seq, t0, 0);
            e.on_departed(em.wire_seq, t0);
            let Content::H264Frag {
                frame_seq,
                frag_idx,
            } = em.content
            else {
                unreachable!()
            };
            sent.push((frame_seq, frag_idx, em.wire_seq));
        }
        (e, l, sent)
    }

    /// An acknowledgement stall: nothing is acknowledged, the probe timeout
    /// fires. It sends the newest fragment or two again and declares nothing
    /// lost.
    #[test]
    fn a_probe_over_outstanding_h264_fragments_sends_two_and_declares_none_lost() {
        let t0 = Instant::now();
        let (mut e, mut l, sent) = sent_frames(5, 8, t0);
        assert_eq!(sent.len(), 40);
        let due = e.pto_deadline().expect("fragments are outstanding");
        let out = probe(&mut l, &mut e, due, |_| None, false).expect("due");
        assert!(
            out.lost.is_empty(),
            "no fragment is declared lost by a stall: {:?}",
            out.lost.iter().map(|(w, _, _)| *w).collect::<Vec<_>>()
        );
        assert_eq!(out.retx_queued, PROBE_COUNT as u64);
        // They are the newest two, sent with new wire_seqs.
        let mut n = 0;
        e.tick_loss_budgeted(due, usize::MAX, usize::MAX, &mut n);
        let probes = e.take_transmissions();
        assert_eq!(probes.len(), PROBE_COUNT);
        let newest: Vec<Content> = sent[sent.len() - PROBE_COUNT..]
            .iter()
            .map(|(f, i, _)| Content::H264Frag {
                frame_seq: *f,
                frag_idx: *i,
            })
            .collect();
        for p in &probes {
            assert!(newest.contains(&p.content), "{:?}", p.content);
            assert!(!sent.iter().any(|(_, _, ws)| *ws == p.wire_seq));
        }
        assert_eq!(l.len(), 40, "nothing left the ledger");
    }

    /// The acknowledgement of a probe's copy releases the fragment, so the
    /// original's later verdict finds the content gone and is not resent.
    #[test]
    fn the_probe_copy_being_acknowledged_settles_the_fragment() {
        let t0 = Instant::now();
        let (mut e, mut l, sent) = sent_frames(1, 4, t0);
        let due = e.pto_deadline().unwrap();
        probe(&mut l, &mut e, due, |_| None, false).unwrap();
        let mut n = 0;
        e.tick_loss_budgeted(due, usize::MAX, usize::MAX, &mut n);
        let copy = e.take_transmissions().pop().expect("a probe copy");
        let Content::H264Frag {
            frame_seq,
            frag_idx,
        } = copy.content
        else {
            unreachable!()
        };
        assert!(e.on_h264_ack(frame_seq, frag_idx));
        let orig = sent
            .iter()
            .find(|(f, i, _)| (*f, *i) == (frame_seq, frag_idx))
            .unwrap()
            .2;
        assert_eq!(
            e.request_retransmit(copy.content, orig, RetxCause::Loss),
            RetxRequest::ContentGone
        );
    }

    /// The ledger identity counts H.264 fragments, so a bundle of several
    /// forgotten by the probe counts once per fragment, not once.
    #[test]
    fn a_forgotten_bundle_counts_each_of_its_h264_fragments() {
        use crate::transport::reliable_emitter::Content;
        let t0 = Instant::now();
        let (mut e, _l, _sent) = sent_frames(5, 8, t0);
        e.h264.clear();
        e.submit_one(
            crate::transport::reliable_emitter::EmitKey::new(99, 0, 0, 0),
            pass(99),
            t0,
            None,
            t0,
        );
        e.on_departed(0, t0);
        let mut l = TransmissionLedger::new(4096);
        let records: smallvec::SmallVec<[(u32, Content); 4]> = (0..3u32)
            .map(|i| {
                (
                    900 + i,
                    Content::H264Frag {
                        frame_seq: 7,
                        frag_idx: i as u16,
                    },
                )
            })
            .collect();
        l.record_departed(
            1000,
            t0,
            Transmission {
                emit_us: 0,
                wire_bytes: 3000,
                records,
                depart_us: None,
                dep_idx: None,
                info_at: Default::default(),
            },
        );
        let due = e.pto_deadline().expect("armed");
        let out = probe(&mut l, &mut e, due, |_| None, false).expect("due");
        assert_eq!(out.forgotten.len(), 1, "one bundle");
        assert_eq!(out.forgotten_h264_records, 3, "three fragments");
    }

    /// Fragments the emitter holds no entry for (trimmed, or superseded) are
    /// forgotten by the probe, not declared lost: no verdict reaches the
    /// estimators for datagrams nobody observed. For tile content that is gone
    /// the old rule stands (the control: a tile pass is declared lost).
    #[test]
    fn a_fragment_whose_content_is_gone_is_forgotten_not_declared_lost() {
        let t0 = Instant::now();
        let (mut e, mut l, sent) = sent_frames(5, 8, t0);
        e.h264.clear();
        // Entries gone but the probe timer still has a pass cached to run for.
        e.submit_one(
            crate::transport::reliable_emitter::EmitKey::new(99, 0, 0, 0),
            pass(99),
            t0,
            None,
            t0,
        );
        e.on_departed(0, t0);
        let due = e.pto_deadline().expect("armed");
        let out = probe(&mut l, &mut e, due, |_| None, false).expect("due");
        assert!(out.lost.is_empty(), "no verdict: {:?}", out.lost.len());
        assert_eq!(out.forgotten.len(), sent.len());
        assert_eq!(l.len(), 0, "and they left the ledger");
        assert_eq!(l.stats().forgotten_without_verdict, sent.len() as u64);
        assert_eq!(l.stats().lost_pto, 0);
    }

    fn pass(i: u32) -> Bytes {
        Bytes::from(
            ghostframe_protocol::record::TileRecord {
                codec: crate::transport::protocol::Codec::PalRle,
                repaint: false,
                pass: 0,
                frame_seq: i,
                tile_x: 0,
                tile_y: 0,
                generation: 1,
                payload: &[0u8; 11],
            }
            .encode(),
        )
    }
}
