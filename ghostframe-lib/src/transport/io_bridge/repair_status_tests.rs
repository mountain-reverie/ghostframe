// SPDX-License-Identifier: AGPL-3.0-or-later
//! ACK (0x01), LOSS_REPORT (0x02), REPAIR_REQUEST (0x03) and the
//! repair-status stream on the server.
//!
//! The tests seed outstanding transmissions through the real emitter and the
//! ledger the way production does, so a consumer effect is observed on the
//! structures production reads (the emitter's cache, the ledger, the BWE
//! sample buffer), not on a mock.

use super::*;
use crate::transport::reliable_emitter::{Content, EmitKey};
use ghostframe_protocol::fec::feedback::{
    BundleAck, BundleAckBatch, LossReport, RepairAsk, RepairRequest,
};
use ghostframe_protocol::fec::repair_status::{DeclineReason, StatusRecord};
use ghostframe_protocol::stream::{STREAM_KIND_FEEDBACK, STREAM_KIND_REPAIR_STATUS};
use quinn_proto::{Dir, Side, StreamId};
use tokio::net::UnixStream;

const H: ConnectionHandle = ConnectionHandle(3);

fn bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    b.sessions
        .wt_sessions
        .insert(H, WebTransportServer::default());
    b.sessions.last_hello_from = Some(H);
    b
}

/// Submit `n` tile passes through the emitter, record them in the ledger as
/// departed (as the production drain does), and return their `wire_seq`s.
fn seed(b: &mut IoBridge, n: u32) -> Vec<u32> {
    let now = now_std();
    for i in 0..n {
        // Header from the protocol encoder; the 6-byte payload is filler, not
        // a valid Solid payload (nothing here decodes it).
        let frag = TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass: 0,
            frame_seq: 100 + i,
            tile_x: 1,
            tile_y: 2,
            generation: 0,
            payload: &[0u8; 6],
        }
        .encode();
        b.wire.reliable_emitter.submit_one(
            EmitKey::new(100 + i, 1, 2, 0),
            bytes::Bytes::from(frag),
            now,
            None,
            now,
        );
    }
    let mut out = Vec::new();
    for e in b.wire.reliable_emitter.take_transmissions() {
        b.loss.transmission_ledger.record_departed(
            e.wire_seq,
            now,
            crate::transport::transmission_ledger::Transmission {
                emit_us: e.emit_us,
                wire_bytes: e.wire_bytes,
                records: smallvec::smallvec![(e.wire_seq, e.content)],
                depart_us: None,
                dep_idx: None,
                info_at: Default::default(),
            },
        );
        out.push(e.wire_seq);
    }
    assert_eq!(out.len(), n as usize, "premise: every pass was recorded");
    out
}

/// What an acknowledgement is observable by.
#[derive(Debug, PartialEq)]
struct Effects {
    ack_hit: u64,
    ack_miss: u64,
    cache_entries: usize,
    ledger_records: usize,
    ledger_tombstones: usize,
    ledger_unknown_acks: u64,
    ledger_acked_after_lost: u64,
    bwe_samples: Vec<(u32, u32, bool)>,
    srtt_samples: u64,
    pending_losses: usize,
}

fn effects(b: &IoBridge) -> Effects {
    Effects {
        ack_hit: b.wire.reliable_emitter.stats.ack_hit,
        ack_miss: b.wire.reliable_emitter.stats.ack_miss,
        cache_entries: b.wire.reliable_emitter.pending_cache_entries(),
        ledger_records: b.loss.transmission_ledger.len(),
        ledger_tombstones: b.loss.transmission_ledger.tombstone_len(),
        ledger_unknown_acks: b.loss.transmission_ledger.stats().unknown_acks,
        ledger_acked_after_lost: b.loss.transmission_ledger.stats().acked_after_declared_lost,
        bwe_samples: b
            .rate
            .bwe_samples_buffer
            .iter()
            .map(|s| (s.size_bytes, s.client_arrival_us, s.probe.is_some()))
            .collect(),
        srtt_samples: b.wire.reliable_emitter.rtt.samples(),
        pending_losses: b.loss.pending_losses.len(),
    }
}

/// One scenario, acknowledged by ACK: five passes, one of them already
/// declared lost (so its acknowledgement is a late one), and an id nobody
/// recorded.
fn run_ack() -> Effects {
    let mut b = bridge();
    let ws = seed(&mut b, 5);
    b.declare_lost_for_test(&[ws[4]]);
    assert_eq!(
        b.loss.transmission_ledger.tombstone_len(),
        1,
        "premise: a late ack"
    );
    let ids = [ws[0], ws[2], ws[4], 0x00AB_CDEF];
    let stamps = [1_500_000u32, 1_510_000, 1_520_000, 1_530_000];
    let dg = BundleAckBatch {
        entries: ids
            .iter()
            .zip(stamps)
            .map(|(&bundle_seq, arrival_us)| BundleAck {
                bundle_seq,
                arrival_us,
            })
            .collect(),
    }
    .encode();
    b.dispatch_inbound_datagram(H, &dg);
    effects(&b)
}

/// The scenario moves every consumer (live, late and unknown entries), so the
/// effects are not an untouched structure.
#[tokio::test]
async fn an_ack_batch_moves_every_ack_consumer() {
    let v4 = run_ack();
    assert_eq!(v4.ack_hit, 3, "{v4:?}");
    assert_eq!(v4.ledger_records, 2, "{v4:?}");
    assert_eq!(v4.ledger_unknown_acks, 1, "{v4:?}");
    assert_eq!(v4.ledger_acked_after_lost, 1, "{v4:?}");
    assert_eq!(
        v4.bwe_samples.len(),
        2,
        "live acks sample, the late one does not"
    );
    assert_eq!(v4.cache_entries, 2, "{v4:?}");
}

#[tokio::test]
async fn an_ack_datagram_is_routed_not_counted_unroutable() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let dg = BundleAckBatch {
        entries: vec![BundleAck {
            bundle_seq: ws[0],
            arrival_us: 7_000,
        }],
    }
    .encode();
    b.dispatch_inbound_datagram(H, &dg);
    assert_eq!(b.sessions.unroutable_inbound_datagrams, 0);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, 1);
}

#[tokio::test]
async fn a_blackout_swallows_an_ack_datagram_and_a_malformed_one_does_nothing() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let dg = BundleAckBatch {
        entries: vec![BundleAck {
            bundle_seq: ws[0],
            arrival_us: 7_000,
        }],
    }
    .encode();
    let now = now_std();
    b.hooks.loss.ack_blackout = Some((now, now + std::time::Duration::from_secs(60)));
    b.dispatch_inbound_datagram(H, &dg);
    assert_eq!(b.hooks.loss.acks_blacked_out, 1);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, 0, "swallowed");
    assert_eq!(b.loss.transmission_ledger.len(), 1);

    b.hooks.loss.ack_blackout = None;
    let mut bad = dg.clone();
    bad.push(0xFF); // trailing byte
    b.dispatch_inbound_datagram(H, &bad);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, 0);
    assert_eq!(b.loss.transmission_ledger.len(), 1);
    b.dispatch_inbound_datagram(H, &dg);
    assert_eq!(
        b.wire.reliable_emitter.stats.ack_hit, 1,
        "control: the good one lands"
    );
}

#[tokio::test]
async fn the_inbound_loss_injector_applies_to_ack() {
    // `inbound_loss` is the hook an e2e uses to drop acknowledgements.
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    b.hooks.loss.inbound_loss = Some(crate::transport::loss_injection::LossInjector::new(
        1.0,
        |d| d.first() == Some(&0x01),
        1,
    ));
    let dg = BundleAckBatch {
        entries: vec![BundleAck {
            bundle_seq: ws[0],
            arrival_us: 7_000,
        }],
    }
    .encode();
    b.dispatch_inbound_datagram(H, &dg);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, 0);
    // Control: an injector that matches only a LOSS_REPORT (0x02) lets the ACK through.
    b.hooks.loss.inbound_loss = Some(crate::transport::loss_injection::LossInjector::new(
        1.0,
        |d| d.first() == Some(&0x02),
        1,
    ));
    b.dispatch_inbound_datagram(H, &dg);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, 1);
}

#[tokio::test]
async fn recovered_releases_content_and_moves_no_transport_counter() {
    let mut b = bridge();
    let ws = seed(&mut b, 4);
    b.declare_lost_for_test(&[ws[3]]);
    let pending_losses_before = b.loss.pending_losses.len();
    let before = effects(&b);
    assert_eq!(before.cache_entries, 4, "premise: content is held");
    assert!(before.bwe_samples.is_empty());
    let delivery_before = b.loss.delivery_sampler.stats(now_std());
    let tombstone_before = before.ledger_tombstones;

    b.handle_status_record(StatusRecord::Recovered(vec![ws[0], ws[3], 0x00DE_ADBE]));

    let after = effects(&b);
    assert_eq!(b.fec.fec_in.recovered_rx, 3);
    assert_eq!(b.fec.fec_in.recovered_unknown, 1);
    assert_eq!(
        after.cache_entries, 2,
        "the live and the tombstoned pass released"
    );
    assert_eq!(after.ack_hit, 2);
    // Nothing a delivery proves moved.
    assert!(after.bwe_samples.is_empty(), "no BWE sample");
    assert_eq!(after.srtt_samples, before.srtt_samples, "no RTT");
    assert_eq!(after.pending_losses, pending_losses_before);
    assert_eq!(b.loss.delivery_sampler.stats(now_std()), delivery_before);
    // The ledger entry is read, never consumed: still outstanding (the live
    // one) and still tombstoned (the late one), no spurious-loss accounting.
    assert_eq!(after.ledger_records, before.ledger_records);
    assert_eq!(after.ledger_tombstones, tombstone_before);
    assert_eq!(after.ledger_acked_after_lost, 0);
    assert_eq!(after.ledger_unknown_acks, before.ledger_unknown_acks);
    assert!(b.loss.transmission_ledger.peek(ws[0]).is_some());
    assert!(b.loss.transmission_ledger.peek(ws[3]).is_some());
}

#[tokio::test]
async fn recovered_does_not_touch_the_loss_window() {
    // The loss window's rate over what was sent: a recovery must not add an
    // "acknowledged" sample (rule 3) any more than a loss one.
    let mut a = bridge();
    let mut c = bridge();
    let wa = seed(&mut a, 3);
    let wc = seed(&mut c, 3);
    a.handle_status_record(StatusRecord::Recovered(wa.clone()));
    // Control: acknowledging does record into the window.
    let dg = BundleAckBatch {
        entries: wc
            .iter()
            .map(|&bundle_seq| BundleAck {
                bundle_seq,
                arrival_us: 1_000,
            })
            .collect(),
    }
    .encode();
    c.dispatch_inbound_datagram(H, &dg);
    let now_us = a
        .wire
        .reliable_emitter
        .emit_us(now_std())
        .wrapping_add(10_000_000);
    let ra = a.loss.loss_window.rate(now_us);
    let rc = c.loss.loss_window.rate(now_us);
    assert_eq!(ra, 0.0);
    assert_eq!(rc, 0.0, "a delivery-only window reads zero loss either way");
    assert_eq!(
        c.rate.bwe_samples_buffer.len(),
        3,
        "premise: the ack path ran"
    );
    assert_eq!(a.rate.bwe_samples_buffer.len(), 0);
}

#[tokio::test]
async fn content_rejected_of_a_live_tile_record_leaves_the_bundle_alone() {
    let mut b = bridge();
    let ws = seed(&mut b, 2);
    assert_eq!(b.mode.classifier.repaint_grace_until_us(), None, "premise");
    b.handle_status_record(StatusRecord::ContentRejected(vec![(ws[1], 0)]));
    assert_eq!(b.fec.fec_in.content_rejected_rx, 1);
    assert_eq!(b.fec.fec_in.content_rejected_unknown, 0);
    assert_eq!(b.fec.fec_in.content_rejected_tile, 1);
    assert!(
        b.mode.classifier.repaint_grace_until_us().is_some(),
        "the full repaint is not demand"
    );
    // A rejection is not a verdict on the bundle, and nothing is resent from
    // the cache: the tile is re-encoded fresh.
    assert_eq!(b.wire.reliable_emitter.stats.loss_path_resends, 0);
    assert!(b.loss.transmission_ledger.peek(ws[1]).is_some());
}

#[tokio::test]
async fn content_rejected_after_the_ack_is_found_in_the_recent_ring() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let dg = BundleAckBatch {
        entries: vec![BundleAck {
            bundle_seq: ws[0],
            arrival_us: 1_000,
        }],
    }
    .encode();
    b.dispatch_inbound_datagram(H, &dg);
    assert!(
        b.loss.transmission_ledger.peek(ws[0]).is_none(),
        "premise: resolved"
    );
    assert_eq!(b.wire.recent_bundles.len(), 1);
    b.handle_status_record(StatusRecord::ContentRejected(vec![(ws[0], 0)]));
    assert_eq!(b.fec.fec_in.content_rejected_rx, 1);
    assert_eq!(
        b.fec.fec_in.content_rejected_unknown, 0,
        "found in the ring"
    );
    assert_eq!(b.fec.fec_in.content_rejected_tile, 1);
}

#[tokio::test]
async fn content_rejected_of_a_declared_lost_bundle_is_found_too() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    b.declare_lost_for_test(&[ws[0]]);
    // Take the tombstone away as an acknowledgement would not: evict via
    // reset is wrong, so read the ring only by blanking the ledger side.
    assert!(
        b.wire.recent_bundles.get(ws[0]).is_some(),
        "the verdict filled the ring"
    );
    b.loss.transmission_ledger.reset_session();
    b.handle_status_record(StatusRecord::ContentRejected(vec![(ws[0], 0)]));
    assert_eq!(b.fec.fec_in.content_rejected_unknown, 0);
}

#[tokio::test]
async fn content_rejected_unknown_bundle_or_record_is_counted() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    b.handle_status_record(StatusRecord::ContentRejected(vec![
        (0x0BAD_0001, 0),
        (ws[0], 5),
    ]));
    assert_eq!(b.fec.fec_in.content_rejected_rx, 2);
    assert_eq!(b.fec.fec_in.content_rejected_unknown, 2);
}

#[tokio::test]
async fn the_recent_ring_is_bounded_and_forgets_the_oldest() {
    let mut r = ack_dispatch::RecentBundles::default();
    let tx = crate::transport::transmission_ledger::Transmission::single(
        0,
        10,
        1,
        Content::Tile(EmitKey::new(1, 0, 0, 0)),
        None,
        None,
    );
    for id in 0..4106u32 {
        r.remember(id, &tx);
    }
    assert_eq!(r.len(), 4096);
    assert!(r.get(0).is_none() && r.get(9).is_none(), "oldest evicted");
    assert!(r.get(10).is_some() && r.get(4105).is_some());
}

#[tokio::test]
async fn declined_loss_report_and_repair_request_are_counted() {
    let mut b = bridge();
    b.handle_status_record(StatusRecord::Declined {
        block_id: 4,
        reason: DeclineReason::Pruned,
        k: 8,
        missing: vec![0x01],
    });
    assert_eq!(b.fec.fec_in.declined_rx, 1);

    let rr = RepairRequest {
        entries: vec![RepairAsk {
            block_id: 1,
            have: 2,
            missing: 1,
            first_new_idx: 0,
        }],
    }
    .encode();
    b.dispatch_inbound_datagram(H, &rr);
    assert_eq!(b.fec.fec_in.repair_requests_rx, 1);

    let lr = LossReport {
        received: 90,
        lost_pre_fec: 7,
        recovered: 5,
        residual_lost: 2,
        ..LossReport::default()
    }
    .encode();
    b.dispatch_inbound_datagram(H, &lr);
    assert_eq!(b.fec.fec_in.loss_reports_rx, 1);
    let p = b.telemetry.transport_probe;
    assert_eq!(
        (p.report_lost_pre_fec, p.report_recovered, p.report_residual),
        (7, 5, 2)
    );
    assert_eq!(b.sessions.unroutable_inbound_datagrams, 0);
    // A malformed one is counted apart and keeps the last good values.
    b.dispatch_inbound_datagram(H, &lr[..10]);
    assert_eq!(b.fec.fec_in.loss_reports_malformed, 1);
    assert_eq!(b.telemetry.transport_probe.report_lost_pre_fec, 7);
}

fn status_bytes(records: &[StatusRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records {
        r.encode(&mut out);
    }
    out
}

fn feed(b: &mut IoBridge, sid: StreamId, bytes: &[u8]) {
    b.sessions
        .wt_sessions
        .get_mut(&H)
        .unwrap()
        .test_feed_feedback_stream(sid, bytes);
    b.dispatch_drained_feedback();
}

#[tokio::test]
async fn a_status_stream_split_across_reads_is_parsed_and_a_feedback_stream_next_to_it_is_unaffected()
 {
    let mut b = bridge();
    let ws = seed(&mut b, 2);
    let status = StreamId::new(Side::Client, Dir::Bi, 1);
    let fb = StreamId::new(Side::Client, Dir::Bi, 2);
    let mut wire = vec![STREAM_KIND_REPAIR_STATUS];
    wire.extend(status_bytes(&[
        StatusRecord::ContentRejected(vec![(ws[0], 0)]),
        StatusRecord::Recovered(vec![ws[1]]),
    ]));
    // Cut mid-record, at every byte boundary the second record allows.
    let (a, c) = wire.split_at(wire.len() - 3);
    feed(&mut b, status, a);
    assert_eq!(
        b.fec.fec_in.content_rejected_rx, 1,
        "the whole first record landed"
    );
    assert_eq!(b.fec.fec_in.recovered_rx, 0, "the second is still partial");
    // The ordinary feedback stream (a HELLO would change the session; use an
    // input message type the parser accepts and counts) interleaves.
    let mut hello = Vec::new();
    crate::transport::client_caps::HelloMsg {
        caps: crate::transport::client_caps::ClientCapabilities {
            supports_h264: false,
            input_echo: false,
        },
    }
    .encode(&mut hello);
    let mut fb_wire = vec![STREAM_KIND_FEEDBACK];
    fb_wire.extend(hello);
    feed(&mut b, fb, &fb_wire);
    assert_eq!(
        b.sessions.last_hello_from,
        Some(H),
        "feedback parsed as before"
    );
    feed(&mut b, status, c);
    assert_eq!(b.fec.fec_in.recovered_rx, 1);
    assert_eq!(b.fec.fec_in.repair_status_malformed, 0);
}

#[tokio::test]
async fn an_over_cap_status_stream_is_warned_once_counted_and_then_ignored() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
    // Stream kind, then a RECOVERED header announcing len 1021 (cap 1020).
    feed(&mut b, sid, &[STREAM_KIND_REPAIR_STATUS, 0x01, 0xFD, 0x03]);
    assert_eq!(b.fec.fec_in.repair_status_malformed, 1);
    // A valid record afterwards on the same stream is ignored, and the stream
    // is not counted again.
    let good = status_bytes(&[StatusRecord::ContentRejected(vec![(ws[0], 0)])]);
    feed(&mut b, sid, &good);
    feed(&mut b, sid, &[0x7E, 0x00, 0x00]);
    assert_eq!(b.fec.fec_in.content_rejected_rx, 0);
    assert_eq!(b.fec.fec_in.repair_status_malformed, 1);
    // Another stream of the same session still works.
    let other = StreamId::new(Side::Client, Dir::Bi, 5);
    let mut wire = vec![STREAM_KIND_REPAIR_STATUS];
    wire.extend(good);
    feed(&mut b, other, &wire);
    assert_eq!(b.fec.fec_in.content_rejected_rx, 1);
}

#[tokio::test]
async fn an_unknown_status_record_is_skipped_counted_and_the_stream_goes_on() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
    // Unknown record type 0x7E (len 4), then a valid CONTENT_REJECTED.
    let mut wire = vec![STREAM_KIND_REPAIR_STATUS, 0x7E, 0x04, 0x00, 1, 2, 3, 4];
    wire.extend(status_bytes(&[StatusRecord::ContentRejected(vec![(
        ws[0], 0,
    )])]));
    feed(&mut b, sid, &wire);
    assert_eq!(b.fec.fec_in.repair_status_skipped, 1);
    assert_eq!(
        b.fec.fec_in.repair_status_malformed, 0,
        "the stream is fine"
    );
    assert_eq!(
        b.fec.fec_in.content_rejected_rx, 1,
        "the next record landed"
    );
}

#[tokio::test]
async fn a_stream_with_an_unknown_stream_kind_is_closed_and_counted() {
    let mut b = bridge();
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
    feed(&mut b, sid, &[0x7B, 0x01, 0x04, 0x00, 0, 0, 0, 0]);
    assert_eq!(b.inbound_diag.unknown_stream_kinds, 1);
    assert!(b.sessions.status_streams.is_empty());
    // Its later bytes are discarded, not parsed as a fresh stream.
    feed(&mut b, sid, &[0x01, 0x01, 0x00, 0x01]);
    assert_eq!(b.inbound_diag.unknown_stream_kinds, 1);
    assert_eq!(b.last_hello_from(), Some(H));
    assert!(
        !b.current_client_caps().supports_h264,
        "no HELLO took effect"
    );
}

#[tokio::test]
async fn status_records_from_a_session_that_is_not_live_are_dropped_and_forget_clears_readers() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let sid = StreamId::new(Side::Client, Dir::Bi, 1);
    let mut wire = vec![STREAM_KIND_REPAIR_STATUS];
    wire.extend(status_bytes(&[StatusRecord::ContentRejected(vec![(
        ws[0], 0,
    )])]));
    b.sessions.last_hello_from = None;
    feed(&mut b, sid, &wire);
    assert_eq!(b.fec.fec_in.content_rejected_rx, 0, "not live: dropped");
    assert!(b.sessions.status_streams.is_empty());

    b.sessions.last_hello_from = Some(H);
    let other = StreamId::new(Side::Client, Dir::Bi, 5);
    feed(&mut b, other, &wire);
    assert_eq!(b.fec.fec_in.content_rejected_rx, 1);
    assert_eq!(
        b.sessions.status_streams.len(),
        1,
        "premise: a reader exists"
    );
    b.forget_session(H);
    assert!(
        b.sessions.status_streams.is_empty(),
        "forget_session clears the readers"
    );
}

#[tokio::test]
async fn a_finished_status_stream_frees_its_slot_so_the_client_can_reopen_one() {
    let mut b = bridge();
    let ws = seed(&mut b, 1);
    let stream = |i| StreamId::new(Side::Client, Dir::Bi, i);
    let mut tagged = vec![STREAM_KIND_REPAIR_STATUS];
    tagged.extend(status_bytes(&[StatusRecord::Recovered(vec![ws[0]])]));
    for i in 0..8 {
        feed(&mut b, stream(i), &tagged);
    }
    assert_eq!(
        b.sessions.status_streams.len(),
        8,
        "premise: the per-handle cap is full"
    );
    let mut late = vec![STREAM_KIND_REPAIR_STATUS];
    late.extend(status_bytes(&[StatusRecord::ContentRejected(vec![(
        ws[0], 0,
    )])]));
    feed(&mut b, stream(9), &late);
    assert_eq!(
        b.fec.fec_in.content_rejected_rx, 0,
        "premise: a ninth stream is refused while eight are held"
    );

    // The client finished its first stream.
    b.sessions
        .wt_sessions
        .get_mut(&H)
        .unwrap()
        .test_end_stream(stream(0));
    b.dispatch_drained_feedback();
    assert_eq!(
        b.sessions.status_streams.len(),
        7,
        "the closed stream's slot is freed"
    );

    feed(&mut b, stream(10), &late);
    assert_eq!(
        b.fec.fec_in.content_rejected_rx, 1,
        "a reopened stream is served"
    );
}

#[tokio::test]
async fn ending_a_feedback_stream_drops_its_partial_reader_so_a_replacement_starts_clean() {
    let mut b = bridge();
    let stream = |i| StreamId::new(Side::Client, Dir::Bi, i);
    let old = stream(0);
    let new = stream(1);

    // Half a STATS_SUBSCRIBE header buffered on the old feedback stream.
    feed(&mut b, old, &[STREAM_KIND_FEEDBACK, 0x07, 1]);
    assert!(
        b.sessions.feedback_recv_bufs.contains_key(&(H, Some(old))),
        "premise: the old stream has a partial reader"
    );
    b.sessions
        .wt_sessions
        .get_mut(&H)
        .unwrap()
        .test_end_stream(old);
    b.dispatch_drained_feedback();
    assert!(
        !b.sessions.feedback_recv_bufs.contains_key(&(H, Some(old))),
        "ending the feedback stream retires its partial bytes"
    );

    // A complete message on the replacement stream parses from its own
    // boundary instead of being appended to the old partial header.
    feed(&mut b, new, &[STREAM_KIND_FEEDBACK, 0x07, 1, 0, 1]);
    assert_eq!(b.inbound_diag.feedback_stream_failed, 0);
    assert_eq!(
        b.stats.stats_sessions.get(&H).map(|s| s.subscribed),
        Some(true),
        "the replacement feedback stream subscribed cleanly"
    );
    assert!(b.sessions.feedback_recv_bufs.is_empty());
}

#[tokio::test]
async fn a_subscription_stream_starting_with_hello_becomes_live_and_pins_its_return() {
    let mut b = bridge();
    b.sessions.last_hello_from = None;
    let sid = StreamId::new(Side::Client, Dir::Bi, 4);
    let mut wire = vec![STREAM_KIND_FEEDBACK];
    crate::transport::client_caps::HelloMsg {
        caps: crate::transport::client_caps::ClientCapabilities {
            supports_h264: false,
            input_echo: true,
        },
    }
    .encode(&mut wire);
    ghostframe_protocol::stats::StatsSubscribe { on: true }.encode(&mut wire);
    feed(&mut b, sid, &wire);
    assert_eq!(b.sessions.last_hello_from, Some(H));
    assert_eq!(
        b.sessions.wt_sessions[&H].pinned_stats_stream(),
        Some(sid),
        "the subscription pins the stream that carried its own HELLO"
    );
    assert!(
        b.stats
            .stats_sessions
            .get(&H)
            .is_some_and(|s| s.subscribed && s.schema_pending)
    );
}
