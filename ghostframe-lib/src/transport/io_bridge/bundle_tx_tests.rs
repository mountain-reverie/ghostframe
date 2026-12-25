// SPDX-License-Identifier: AGPL-3.0-or-later
//! The packer at `send_counted`.
//!
//! A unit bridge has no quinn connection, so the sends go to
//! `IoBridge::test_wire`, which accepts or refuses whole frames; everything
//! upstream of it (emitter, drain, packer, ledger, billing, ACK) is the
//! production code.

use super::*;
use crate::transport::reliable_emitter::cache::ProbeTag;
use crate::transport::reliable_emitter::{Content, EmitKey};
use ghostframe_protocol::fec::feedback::{BundleAck, BundleAckBatch};
use ghostframe_protocol::fec::frame::{Frame, parse, records};
use tokio::net::UnixStream;

const H: ConnectionHandle = ConnectionHandle(3);

/// Frames of 999 bytes of datagram: three 300-byte tile datagrams per bundle.
const RAW: usize = 1000;
const TILE_LEN: usize = 300;

fn framed_bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    b.sessions
        .wt_sessions
        .insert(H, WebTransportServer::default());
    b.sessions.last_hello_from = Some(H);
    b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
    b.hooks.test.forced_raw_datagram_size_for_test = Some(RAW);
    b
}

/// Queue `n` tile passes in the emitter, as a frame of tiles would.
/// A well-formed TILE record of `len` bytes for tile (0, 0), made distinct by `i`.
fn tile_bytes(len: usize, i: u32) -> Vec<u8> {
    let mut payload = vec![0u8; len - ghostframe_protocol::record::TILE_RECORD_HEADER_LEN];
    payload[..4].copy_from_slice(&i.to_le_bytes());
    TileRecord {
        codec: Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: i,
        tile_x: 0,
        tile_y: 0,
        generation: 0,
        payload: &payload,
    }
    .encode()
}

fn submit_tiles(b: &mut IoBridge, n: u32) {
    let now = now_std();
    for i in 0..n {
        let dg = tile_bytes(TILE_LEN, i);
        b.wire.reliable_emitter.submit_one(
            EmitKey::new(100 + i, 1, 2, 0),
            dg.into(),
            now,
            None,
            now,
        );
    }
}

fn frame_records(f: &[u8]) -> Vec<Vec<u8>> {
    match parse(f).expect("a frame") {
        Frame::Plain(p) => records(p.records).map(|r| r.unwrap().to_vec()).collect(),
        other => panic!("not a PLAIN frame: {other:?}"),
    }
}

fn frame_seq(f: &[u8]) -> u32 {
    match parse(f).expect("a frame") {
        Frame::Plain(p) => p.bundle_seq,
        other => panic!("not a PLAIN frame: {other:?}"),
    }
}

fn ack_batch(b: &mut IoBridge, ids: &[u32]) {
    let dg = BundleAckBatch {
        entries: ids
            .iter()
            .map(|&bundle_seq| BundleAck {
                bundle_seq,
                arrival_us: 1_000_000,
            })
            .collect(),
    }
    .encode();
    b.dispatch_inbound_datagram(H, &dg);
}

fn send_all(b: &mut IoBridge) {
    b.drain_reliable_emitter(now_std());
    assert!(b.flush_bundles(), "premise: the wire accepts");
}

#[tokio::test]
async fn a_frame_of_tiles_leaves_as_fewer_larger_plain_bundles() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 10);
    send_all(&mut b);

    assert_eq!(
        b.hooks.test.sent_log_for_test.len(),
        10,
        "records are logged pre-pack"
    );
    let frames = &b.hooks.test.sent_frames_for_test;
    assert_eq!(frames.len(), 4, "3 + 3 + 3 + 1");
    for f in frames {
        assert!(f.len() < RAW, "a frame fits the datagram limit");
        for r in frame_records(f) {
            assert_eq!(r.len(), TILE_LEN);
        }
    }
    let mut seen: Vec<u32> = b
        .hooks
        .test
        .sent_bundle_records_for_test
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();
    let mut want: Vec<u32> = b
        .hooks
        .test
        .sent_ids_for_test
        .iter()
        .map(|id| id.expect("a record id"))
        .collect();
    want.sort_unstable();
    seen.sort_unstable();
    assert_eq!(seen, want, "every record leaves exactly once");
    assert!(b.wire.pending_bundles.is_empty());
    assert!(
        b.wire.emitted_meta.is_empty(),
        "every record's meta was consumed"
    );
}

#[tokio::test]
async fn the_ledger_holds_one_transmission_per_bundle_and_an_ack_releases_every_tile() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 10);
    send_all(&mut b);
    let seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
        .collect();
    assert_eq!(seqs.len(), 4);

    assert_eq!(
        b.loss.transmission_ledger.len(),
        4,
        "one per bundle, not per record"
    );
    for (i, s) in seqs.iter().enumerate() {
        let tx = b
            .loss
            .transmission_ledger
            .peek(*s)
            .expect("recorded at seal");
        let want = if i < 3 { 3 } else { 1 };
        assert_eq!(tx.records.len(), want);
        assert!(tx.records().all(|(_, c)| matches!(c, Content::Tile(_))));
        assert_eq!(tx.wire_bytes, b.hooks.test.sent_frames_for_test[i].len());
    }
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 10);

    for s in &seqs {
        b.stamp_departure(*s, now_std());
    }
    ack_batch(&mut b, &seqs);

    assert_eq!(
        b.wire.reliable_emitter.pending_cache_entries(),
        0,
        "every tile of every acknowledged bundle is released"
    );
    assert_eq!(b.loss.transmission_ledger.len(), 0);
    assert_eq!(
        b.rate.bwe_samples_buffer.len(),
        4,
        "one BWE sample per bundle"
    );
}

#[tokio::test]
async fn a_probe_pad_is_alone_in_its_bundle() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 2);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    submit_tiles(&mut b, 2);
    send_all(&mut b);

    let frames = &b.hooks.test.sent_frames_for_test;
    assert_eq!(frames.len(), 3, "2 tiles, the pad, 2 tiles");
    assert_eq!(frame_records(&frames[0]).len(), 2);
    let pad = frame_records(&frames[1]);
    assert_eq!(pad.len(), 1);
    assert_eq!(pad[0].len(), 100);
    assert_eq!(frame_records(&frames[2]).len(), 2);
    let s = frame_seq(&frames[1]);
    let tx = b.loss.transmission_ledger.peek(s).expect("recorded");
    assert!(matches!(tx.records[0].1, Content::Pad(_)));
    assert_eq!(tx.records.len(), 1);
}

#[tokio::test]
async fn offered_bytes_equal_what_quinn_accepted_under_framing() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 10);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    send_all(&mut b);
    b.emit_frame_dimensions(1, 160, 96);
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    b.flush_bundles();

    let cum = b.hooks.test.test_wire.as_ref().unwrap().cum;
    assert!(cum > 0);
    assert_eq!(
        b.telemetry.instr.offered.total(),
        cum,
        "records + 2, the frame header and the framing as Control"
    );
    // One bundle is one datagram, however many records (and billing
    // entries) it carries.
    assert_eq!(
        b.telemetry.instr.offered.bundles,
        b.hooks.test.sent_frames_for_test.len() as u64
    );
    assert!(
        b.telemetry.instr.offered.datagrams.iter().sum::<u64>() > b.telemetry.instr.offered.bundles,
        "premise: bundles hold several records"
    );
    // Every byte billed to the bucket is a byte offered: records at the
    // drain (not run under a gate here), the rest as soft charges.
    let recs: u64 = [WireClass::Critical, WireClass::H264, WireClass::Control]
        .iter()
        .map(|c| b.telemetry.instr.offered.of(*c))
        .sum();
    assert!(recs > 0);
}

#[tokio::test]
async fn frame_dimensions_and_a_lone_datagram_leave_as_lone_plain_frames() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 2);
    b.drain_reliable_emitter(now_std());
    // The two tiles are still in the open bundle.
    assert!(b.hooks.test.sent_frames_for_test.is_empty());

    b.emit_frame_dimensions(7, 160, 96);
    let dims = ghostframe_protocol::record::build_frame_dimensions_record(7, 160, 96);
    let frames = b.hooks.test.sent_frames_for_test.clone();
    assert_eq!(
        frames.len(),
        2,
        "the open bundle, then the dimensions alone"
    );
    assert_eq!(frame_records(&frames[0]).len(), 2);
    assert_eq!(frame_records(&frames[1]), vec![dims.to_vec()]);

    let lone = [0x05u8, 9, 9, 9];
    b.send_lone_datagram_for_test(H, &lone);
    let frames = b.hooks.test.sent_frames_for_test.clone();
    assert_eq!(frames.len(), 3);
    assert_eq!(frame_records(&frames[2]), vec![lone.to_vec()]);
    // Bundle sequence numbers are one run across all of them.
    let seqs: Vec<u32> = frames.iter().map(|f| frame_seq(f)).collect();
    assert_eq!(seqs, vec![seqs[0], seqs[0] + 1, seqs[0] + 2]);
}

#[tokio::test]
async fn a_blocked_send_loses_no_record() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 10);
    b.hooks.test.test_wire.as_mut().unwrap().blocked = true;

    let stop = b.drain_reliable_emitter(now_std());
    assert!(
        matches!(stop, pacing::Stop::Rejected),
        "a standing refusal stops the drain"
    );
    b.flush_bundles();
    assert!(
        !b.wire.pending_bundles.is_empty(),
        "the refused bundle is kept"
    );
    let held: usize = b
        .wire
        .pending_bundles
        .iter()
        .map(|p| p.records.len())
        .sum::<usize>();
    assert!(held >= 3);
    assert_eq!(
        b.hooks.test.test_wire.as_ref().unwrap().cum,
        0,
        "nothing reached the wire"
    );

    b.hooks.test.test_wire.as_mut().unwrap().blocked = false;
    b.hooks.test.sent_frames_for_test.clear();
    b.hooks.test.sent_bundle_records_for_test.clear();
    // The retry goes first, then the rest of the queue.
    send_all(&mut b);
    b.drain_reliable_emitter(now_std());
    b.flush_bundles();

    let mut seen: Vec<u32> = b
        .hooks
        .test
        .sent_bundle_records_for_test
        .iter()
        .flat_map(|(_, ids)| ids.iter().copied())
        .collect();
    seen.sort_unstable();
    let before = seen.len();
    seen.dedup();
    assert_eq!(before, seen.len(), "no record is sent twice");
    assert_eq!(seen.len(), 10, "and none is lost");
    // Bundles reached the wire in sequence order.
    let seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");
}

#[tokio::test]
async fn a_lost_bundle_requests_a_retransmit_of_every_tile_in_it() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 15);
    send_all(&mut b);
    let seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
        .collect();
    assert_eq!(seqs.len(), 5);
    for s in &seqs {
        b.stamp_departure(*s, now_std());
    }
    // Bundles 1..=4 arrive; bundle 0 is overtaken by K_PKT of them.
    ack_batch(&mut b, &seqs[1..]);
    assert_eq!(b.telemetry.instr.loss_retx_requested, 0);

    b.expire_transmissions(now_std());

    assert_eq!(
        b.telemetry.instr.losses_declared, 1,
        "one verdict, for the bundle"
    );
    assert_eq!(
        b.telemetry.instr.loss_retx_requested, 3,
        "one retransmit request per tile record of the lost bundle"
    );
    // And they are built: the tick turns the requests into datagrams.
    let mut n = 0;
    b.wire
        .reliable_emitter
        .tick_loss_budgeted(now_std(), usize::MAX, usize::MAX, &mut n);
    assert_eq!(n, 3);
    assert_eq!(b.wire.reliable_emitter.stats.loss_retransmits, 3);
}

/// Whether every record of every frame sent is a well-formed record as built:
/// no id was written over any of its bytes (there is no field for one).
fn records_are_as_built(b: &IoBridge) -> bool {
    let mut n = 0;
    let ok = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .flat_map(|f| frame_records(f))
        .all(|r| {
            n += 1;
            ghostframe_protocol::record::parse_record(&r).is_ok()
        });
    ok && n > 0
}

#[tokio::test]
async fn retransmitted_record_resolves_without_wire_seq() {
    let mut b = framed_bridge();
    // A millisecond ago, so an acknowledgement at once is a real interval to
    // the rate sampler (it divides by whole microseconds).
    let left = now_std() - std::time::Duration::from_millis(1);
    submit_tiles(&mut b, 15);
    send_all(&mut b);
    let seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
        .collect();
    assert_eq!(seqs.len(), 5);
    // The record ids are the server's own: the ledger maps `(bundle_seq,
    // record_idx)` to them, and they are not in the bytes.
    let first_ids = b.hooks.test.sent_bundle_records_for_test[0].1.clone();
    assert_eq!(first_ids.len(), 3);
    for (idx, id) in first_ids.iter().enumerate() {
        assert_eq!(
            b.loss
                .transmission_ledger
                .record_for(seqs[0], idx as u8)
                .map(|r| r.0),
            Some(*id)
        );
    }
    assert_eq!(b.loss.transmission_ledger.record_for(seqs[0], 3), None);
    assert_eq!(b.loss.transmission_ledger.record_for(9_999, 0), None);
    assert!(
        records_are_as_built(&b),
        "a first send is the records as built"
    );

    // Bundle 0 is overtaken by K_PKT others and judged lost.
    for s in &seqs {
        b.stamp_departure(*s, left);
    }
    ack_batch(&mut b, &seqs[1..]);
    b.expire_transmissions(now_std());
    assert_eq!(b.telemetry.instr.losses_declared, 1);
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 3);
    let sent_before = b.hooks.test.sent_frames_for_test.len();
    let mut n = 0;
    b.wire
        .reliable_emitter
        .tick_loss_budgeted(now_std(), usize::MAX, usize::MAX, &mut n);
    assert_eq!(n, 3);
    send_all(&mut b);

    // The retransmissions travel in a new bundle, under fresh record ids, and
    // their bytes are the cached ones: nothing was patched into them.
    let resent: Vec<(u32, Vec<u32>)> =
        b.hooks.test.sent_bundle_records_for_test[sent_before..].to_vec();
    let resent_ids: Vec<u32> = resent.iter().flat_map(|(_, ids)| ids.clone()).collect();
    assert_eq!(resent_ids.len(), 3);
    assert!(resent_ids.iter().all(|id| !first_ids.contains(id)));
    assert!(
        records_are_as_built(&b),
        "a retransmission is the records as built too"
    );

    // The ORIGINAL bundle is now rebuilt by FEC (RECOVERED): its tombstone
    // names the same tiles as the retransmission, through other record ids.
    // That releases the cache entries, once.
    let hits = b.wire.reliable_emitter.stats.ack_hit;
    let misses = b.wire.reliable_emitter.stats.ack_miss;
    b.on_recovered(&[seqs[0]]);
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 0);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, hits + 3);

    // Then the retransmission's ACK finds nothing left to release: it is not
    // counted as a second release.
    let new_seqs: Vec<u32> = resent.iter().map(|(s, _)| *s).collect();
    for s in &new_seqs {
        b.stamp_departure(*s, left);
    }
    ack_batch(&mut b, &new_seqs);
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 0);
    assert_eq!(
        b.wire.reliable_emitter.stats.ack_hit,
        hits + 3,
        "the cache is released once, by RECOVERED, never again by the ACK"
    );
    assert_eq!(b.wire.reliable_emitter.stats.ack_miss, misses + 3);
}

#[tokio::test]
async fn a_retransmitted_record_is_released_once_by_its_bundles_ack() {
    let mut b = framed_bridge();
    let left = now_std() - std::time::Duration::from_millis(1);
    submit_tiles(&mut b, 15);
    send_all(&mut b);
    let seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
        .collect();
    for s in &seqs {
        b.stamp_departure(*s, left);
    }
    ack_batch(&mut b, &seqs[1..]);
    b.expire_transmissions(now_std());
    let sent_before = b.hooks.test.sent_frames_for_test.len();
    let mut n = 0;
    b.wire
        .reliable_emitter
        .tick_loss_budgeted(now_std(), usize::MAX, usize::MAX, &mut n);
    send_all(&mut b);
    let new_seqs: Vec<u32> = b.hooks.test.sent_bundle_records_for_test[sent_before..]
        .iter()
        .map(|(s, _)| *s)
        .collect();
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 3);
    let hits = b.wire.reliable_emitter.stats.ack_hit;
    for s in &new_seqs {
        b.stamp_departure(*s, left);
    }
    ack_batch(&mut b, &new_seqs);
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 0);
    assert_eq!(b.wire.reliable_emitter.stats.ack_hit, hits + 3);
    ack_batch(&mut b, &new_seqs);
    assert_eq!(
        b.wire.reliable_emitter.stats.ack_hit,
        hits + 3,
        "a second ACK of the same bundle retires nothing"
    );
}

#[tokio::test]
async fn a_recovered_bundle_releases_its_records_without_an_ack() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 3);
    send_all(&mut b);
    let seq = frame_seq(&b.hooks.test.sent_frames_for_test[0]);
    assert_eq!(b.wire.reliable_emitter.pending_cache_entries(), 3);
    assert!(records_are_as_built(&b));

    b.on_recovered(&[seq]);

    assert_eq!(
        b.wire.reliable_emitter.pending_cache_entries(),
        0,
        "RECOVERED releases the tiles by the bundle's records"
    );
    assert_eq!(b.fec.fec_in.recovered_rx, 1);
    assert_eq!(b.fec.fec_in.recovered_unknown, 0);
}

#[tokio::test]
async fn the_bandwidth_cap_runs_on_bundles_and_the_drop_plan_on_records() {
    let mut b = framed_bridge();
    // A cap that admits nothing: every bundle is consumed, not sent.
    b.hooks.loss.outbound_bandwidth_cap = Some(crate::transport::bandwidth_cap::BandwidthCap::new(
        1,
        now_std(),
    ));
    submit_tiles(&mut b, 6);
    send_all(&mut b);
    assert_eq!(
        b.hooks.test.sent_frames_for_test.len(),
        2,
        "2 bundles offered"
    );
    assert_eq!(
        b.hooks.test.test_wire.as_ref().unwrap().cum,
        0,
        "none reached quinn"
    );
    assert_eq!(b.loss.transmission_ledger.len(), 2);
    for s in b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .map(|f| frame_seq(f))
    {
        assert_eq!(
            b.loss.transmission_ledger.departed(s),
            Some(true),
            "a capped bundle departs and is lost"
        );
    }
}

#[tokio::test]
async fn a_record_dropped_by_the_plan_is_a_lost_transmission_and_is_retransmitted() {
    use crate::transport::drop_plan::{DropPlan, DropRule};
    let mut b = framed_bridge();
    // Every test tile is at (0, 0); drop the second occurrence.
    b.hooks.loss.drop_plan = Some(Arc::new(std::sync::Mutex::new(DropPlan::new(vec![
        DropRule {
            tile_x: 0,
            tile_y: 0,
            occurrences: vec![1],
        },
    ]))));
    submit_tiles(&mut b, 15);
    send_all(&mut b);
    let sent: Vec<Vec<u8>> = b.hooks.test.sent_frames_for_test.clone();
    let seqs: Vec<u32> = sent.iter().map(|f| frame_seq(f)).collect();
    let in_bundles: usize = sent.iter().map(|f| frame_records(f).len()).sum();
    assert_eq!(in_bundles, 14, "premise: one record never reached a bundle");
    let gap: Vec<u32> = (0..=*seqs.iter().max().unwrap())
        .filter(|s| !seqs.contains(s))
        .collect();
    assert_eq!(gap.len(), 1, "one bundle_seq is the dropped record's");
    let dropped = gap[0];
    assert_eq!(
        b.loss.transmission_ledger.departed(dropped),
        Some(true),
        "the dropped record is on the books and departed"
    );
    for s in &seqs {
        b.stamp_departure(*s, now_std());
    }
    // Everything after it is acknowledged: the packet threshold fires.
    let later: Vec<u32> = seqs.iter().copied().filter(|s| *s > dropped).collect();
    assert!(later.len() >= 3, "premise: enough later bundles {later:?}");
    ack_batch(&mut b, &later);
    b.expire_transmissions(now_std());
    assert!(
        b.telemetry.instr.loss_retx_requested >= 1,
        "the dropped record is retransmitted"
    );
    let mut n = 0;
    b.wire
        .reliable_emitter
        .tick_loss_budgeted(now_std(), usize::MAX, usize::MAX, &mut n);
    assert!(n >= 1);
}

#[tokio::test]
async fn forgetting_the_live_session_resets_the_packer() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 2);
    b.drain_reliable_emitter(now_std());
    assert!(
        b.hooks.test.sent_frames_for_test.is_empty(),
        "records are open"
    );
    b.forget_session(H);
    assert!(b.wire.packer.flush(0).is_none(), "the open bundle is gone");
    assert!(b.wire.pending_bundles.is_empty());
}

#[tokio::test]
async fn record_limit_sizes_the_drain_and_the_frame_path() {
    let mut b = framed_bridge();
    let limit = ghostframe_lib_packer_limit(RAW - 1);
    assert_eq!(b.inner_limit(RAW - 1), limit);
    // A record just over the limit is retired, not packed.
    let now = now_std();
    let dg = tile_bytes(limit + 1, 0);
    b.wire
        .reliable_emitter
        .submit_one(EmitKey::new(1, 0, 0, 0), dg.into(), now, None, now);
    b.drain_reliable_emitter(now);
    assert!(b.hooks.test.sent_frames_for_test.is_empty());
    assert_eq!(b.h264.stats.oversize_tile, 1);
    assert!(b.wire.emitted_meta.is_empty());
}

fn ghostframe_lib_packer_limit(max_dg: usize) -> usize {
    crate::transport::fec_tx::packer::Packer::record_limit(max_dg)
}

/// A sealed bundle of `len` bytes and no records: only its length matters
/// to the short-bundle rule.
fn sized_bundle(len: usize) -> crate::transport::fec_tx::packer::SealedBundle {
    crate::transport::fec_tx::packer::SealedBundle {
        bundle_seq: 0,
        bytes: vec![0; len],
        records: Default::default(),
        info_at: Default::default(),
        emit_us: 0,
        kind: crate::transport::fec_tx::packer::BundleKind::Plain,
        block: None,
    }
}

/// quinn accepts `len` bytes (one byte of framing) on top of a FIFO of
/// `fifo` bytes; `fifo` is what it holds afterwards.
fn accept_bundle(b: &mut IoBridge, fifo: &mut u64, len: usize) {
    let sb = sized_bundle(len);
    *fifo += len as u64 + 1;
    b.note_bundle_enqueued(H, &sb, 1, *fifo, *fifo);
}

#[tokio::test]
async fn short_bundles_back_to_back_in_a_busy_fifo_are_counted() {
    // RAW is 1000, so a 300-byte bundle is short and a 990-byte one is not.
    let mut b = framed_bridge();
    let mut fifo = 0u64;
    accept_bundle(&mut b, &mut fifo, 300);
    assert_eq!(
        b.telemetry.instr.admission.short_bundle_shared_risk, 0,
        "the FIFO was empty before the first"
    );
    accept_bundle(&mut b, &mut fifo, 300);
    assert_eq!(b.telemetry.instr.admission.short_bundle_shared_risk, 1);

    // A full-size bundle between two short ones breaks the pair.
    let mut b = framed_bridge();
    let mut fifo = 0u64;
    accept_bundle(&mut b, &mut fifo, 300);
    accept_bundle(&mut b, &mut fifo, 990);
    accept_bundle(&mut b, &mut fifo, 300);
    assert_eq!(b.telemetry.instr.admission.short_bundle_shared_risk, 0);
}

#[tokio::test]
async fn a_sealed_bundle_refused_as_too_large_gives_its_tiles_and_pad_back() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 2);
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now_std());
    b.hooks.test.test_wire.as_mut().unwrap().too_large = true;
    b.drain_reliable_emitter(now_std());
    b.flush_bundles();

    assert_eq!(
        b.hooks.test.test_wire.as_ref().unwrap().cum,
        0,
        "premise: none sent"
    );
    assert!(
        b.wire.pending_bundles.is_empty(),
        "the bundles are consumed"
    );
    assert!(
        b.loss.transmission_ledger.is_empty(),
        "forgotten, not judged"
    );
    assert_eq!(b.h264.stats.oversize_tile, 2, "each tile record is retired");
    assert_eq!(b.h264.stats.oversize_pad, 1);
}

/// A standing refusal is one refusal of one bundle, however often the drain
/// and the pump's flush look at it again, and the drain takes no record from
/// the queue while a bundle waits.
#[tokio::test]
async fn a_standing_refusal_is_counted_once_and_stops_the_drain_before_the_next_record() {
    let mut b = framed_bridge();
    submit_tiles(&mut b, 12);
    b.hooks.test.test_wire.as_mut().unwrap().blocked = true;

    let stop = b.drain_reliable_emitter(now_std());
    assert!(matches!(stop, pacing::Stop::Rejected));
    assert_eq!(
        b.wire.datagram_send_errs, 1,
        "premise: the refusal was counted"
    );
    b.flush_bundles(); // seals the open bundle behind the refused one
    let waiting = b.wire.pending_bundles.len();
    let queued = b.wire.reliable_emitter.emission_queue_len();
    assert!(
        waiting > 0 && queued > 0,
        "premise: a bundle waits, work remains"
    );
    for _ in 0..4 {
        assert!(matches!(
            b.drain_reliable_emitter(now_std()),
            pacing::Stop::Rejected
        ));
        b.flush_bundles();
    }
    assert_eq!(
        b.wire.datagram_send_errs, 1,
        "the same refusal, counted once"
    );
    assert_eq!(b.wire.pending_bundles.len(), waiting);
    assert_eq!(
        b.wire.reliable_emitter.emission_queue_len(),
        queued,
        "no record is taken while a bundle waits"
    );

    // A refusal of the next bundle is a second one.
    b.hooks.test.test_wire.as_mut().unwrap().blocked = false;
    assert!(b.flush_bundles(), "the wire takes the waiting bundle");
    b.hooks.test.test_wire.as_mut().unwrap().blocked = true;
    b.drain_reliable_emitter(now_std());
    assert_eq!(b.wire.datagram_send_errs, 2);
}

/// A record with a `wire_seq` but no parked meta (the meta table was cleared)
/// is ledgered as what its header says it is and billed as its class, not
/// sent as a content-less control frame.
#[tokio::test]
async fn a_record_without_parked_meta_is_ledgered_from_its_header() {
    use ghostframe_protocol::record::H264Fragment;
    let mut b = framed_bridge();
    let mut dg = H264Fragment {
        flags: 0,
        slots: 0,
        frame_seq: 5,
        frag_idx: 2,
        frag_total: 4,
        ref_frame_seq: 0,
        payload: &[],
    }
    .encode();
    dg.resize(120, 0);
    assert!(b.wire.emitted_meta.is_empty(), "premise: no parked meta");

    b.send_counted_framed(&dg, WireClass::H264, Some(77));
    assert!(b.flush_bundles());

    let id = frame_seq(&b.hooks.test.sent_frames_for_test[0]);
    let tx = b.loss.transmission_ledger.peek(id).expect("ledgered");
    assert_eq!(
        tx.records.as_slice(),
        &[(
            77,
            Content::H264Frag {
                frame_seq: 5,
                frag_idx: 2
            }
        )]
    );
    assert!(
        b.telemetry.instr.offered.of(WireClass::H264) >= 120,
        "billed as its class"
    );
}

/// A lone control bundle (frame dimensions) carries no record, but its
/// acknowledgement is still a delivery: one Critical sample, no probe.
#[tokio::test(start_paused = true)]
async fn an_acknowledged_lone_control_bundle_is_a_bwe_sample() {
    use crate::transport::io_bridge::bwe_glue::PassTier;
    let mut b = framed_bridge();
    b.emit_frame_dimensions(1, 160, 96);
    b.flush_bundles();
    let id = frame_seq(&b.hooks.test.sent_frames_for_test[0]);
    assert!(
        b.loss
            .transmission_ledger
            .peek(id)
            .expect("ledgered")
            .records
            .is_empty(),
        "premise: no record"
    );
    b.stamp_departure(id, now_std());
    ack_batch(&mut b, &[id]);

    assert_eq!(b.rate.bwe_samples_buffer.len(), 1);
    let s = &b.rate.bwe_samples_buffer[0];
    assert_eq!(s.tier, PassTier::Critical);
    assert!(s.probe.is_none());
    assert_eq!(
        s.size_bytes as usize,
        b.hooks.test.sent_frames_for_test[0].len()
    );
}

/// A REPAIR frame of `payload_len` bytes as the bridge will build one in D4b:
/// a sealed bundle of kind `Repair` with no records.
fn repair_bundle(
    bundle_seq: u32,
    payload_len: usize,
) -> crate::transport::fec_tx::packer::SealedBundle {
    use ghostframe_protocol::fec::frame::RepairFrame;
    let payload = vec![0x5a; payload_len];
    let bytes = RepairFrame {
        rtt_hint: 0,
        bundle_seq,
        block_id: 7,
        k: 4,
        repair_idx: 0,
        payload: &payload,
    }
    .encode();
    crate::transport::fec_tx::packer::SealedBundle {
        bundle_seq,
        bytes,
        records: Default::default(),
        info_at: Default::default(),
        emit_us: 0,
        kind: crate::transport::fec_tx::packer::BundleKind::Repair,
        block: None,
    }
}

/// D4a: a repair bundle is one ledger transmission with no records, billed
/// whole as `WireClass::Repair`, charged to the bucket for its framing only
/// (it paid its length at admission), acknowledged as one BWE sample, never
/// retransmitted on a verdict, and counted while queued.
#[tokio::test(start_paused = true)]
async fn a_repair_bundle_is_one_recordless_transmission_billed_as_repair() {
    let mut b = framed_bridge();
    b.rate.admission.refill(now_std(), 1_000_000.0, 1_000);
    let seq = b.wire.packer.alloc_seq();
    let rb = repair_bundle(seq, 200);
    let len = rb.bytes.len();
    let banked = b.rate.admission.available();

    b.queue_bundles(smallvec::smallvec![rb]);
    assert_eq!(
        b.loss.transmission_ledger.len(),
        1,
        "one ledger transmission"
    );
    assert!(
        b.loss
            .transmission_ledger
            .peek(seq)
            .unwrap()
            .records
            .is_empty()
    );
    assert_eq!(
        b.unsent_bundle_bytes(),
        len + b.live_framing_len(),
        "a queued repair counts toward the depth gate"
    );

    assert!(b.drive_pending_bundles(), "the wire accepts");
    assert!(b.wire.pending_bundles.is_empty());
    let cum = b.hooks.test.test_wire.as_ref().unwrap().cum;
    assert!(cum > 0);
    assert_eq!(b.telemetry.instr.offered.of(WireClass::Repair), len as u64);
    assert_eq!(
        b.telemetry.instr.offered.of(WireClass::Control),
        0,
        "not double billed"
    );
    assert_eq!(
        b.telemetry.instr.offered.total(),
        cum,
        "offered == quinn enqueued"
    );
    assert_eq!(
        banked - b.rate.admission.available(),
        b.live_framing_len(),
        "the bucket is charged the framing only"
    );
    assert_eq!(
        b.telemetry.instr.admission.soft_charged_bytes,
        b.live_framing_len() as u64
    );

    b.stamp_departure(seq, now_std());
    ack_batch(&mut b, &[seq]);
    assert_eq!(b.rate.bwe_samples_buffer.len(), 1, "one BWE sample");
    assert_eq!(b.rate.bwe_samples_buffer[0].size_bytes as usize, len);
}

#[tokio::test(start_paused = true)]
async fn a_lost_repair_bundle_retransmits_nothing() {
    let mut b = framed_bridge();
    let seq = b.wire.packer.alloc_seq();
    b.queue_bundles(smallvec::smallvec![repair_bundle(seq, 100)]);
    assert!(b.drive_pending_bundles());
    submit_tiles(&mut b, 15);
    send_all(&mut b);
    let tile_seqs: Vec<u32> = b
        .hooks
        .test
        .sent_frames_for_test
        .iter()
        .skip(1)
        .map(|f| frame_seq(f))
        .collect();
    b.stamp_departure(seq, now_std());
    for s in &tile_seqs {
        b.stamp_departure(*s, now_std());
    }
    // The tiles after it arrive; the repair is overtaken by K_PKT of them.
    ack_batch(&mut b, &tile_seqs);
    let before = b.wire.reliable_emitter.emission_queue_len();

    b.expire_transmissions(now_std());

    assert_eq!(
        b.telemetry.instr.losses_declared, 1,
        "premise: the verdict happened"
    );
    assert_eq!(
        b.telemetry.instr.loss_retx_requested, 0,
        "no record, no retransmit"
    );
    let mut n = 0;
    b.wire
        .reliable_emitter
        .tick_loss_budgeted(now_std(), usize::MAX, usize::MAX, &mut n);
    assert_eq!(n, 0);
    assert_eq!(b.wire.reliable_emitter.emission_queue_len(), before);
}

const GOLDEN_FRAMES: usize = 12;
/// Re-recorded when the records got explicit kinds and the 14-byte TILE header
/// (the 24-byte datagram header, its stamp and its wall-clock are gone), and
/// again when the probe-padding fixture became a real H264_FRAGMENT record. The
/// three scenes below digest to this one value, with FEC off and with the
/// adaptive controller, which is the property the digest exists to pin.
const GOLDEN_DIGEST: u64 = 0xfdf6_987d_52c6_8c13;

/// FNV-1a over every sent frame, length-prefixed. The digest was recorded at
/// the earlier tip, when a PLAIN frame began with kind byte 0x03; rev 7 writes
/// 0xc0, which is folded back to 0x03 so the digest still proves that nothing
/// but that byte changed. Nothing in a record depends on the wall clock any
/// more, so every byte is digested.
fn frames_digest(frames: &[Vec<u8>]) -> (usize, u64) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for &x in bytes {
            h ^= u64::from(x);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for f in frames {
        let mut f = f.clone();
        if f[0] == 0xc0 {
            f[0] = 0x03; // rev 7 PLAIN kind byte -> its value
        }
        eat(&(f.len() as u32).to_be_bytes());
        eat(&f);
    }
    (frames.len(), h)
}

/// The daemon's bridge is adaptive with no switch: a freshly built one has the
/// block machinery and the controller, and nothing live yet.
#[tokio::test]
async fn a_new_bridge_defaults_to_the_adaptive_controller() {
    let b = framed_bridge();
    assert_eq!(b.fec.fec_mode, crate::config::FecMode::Adaptive);
    assert!(b.fec.fec_machinery() && b.fec.fec_adapt.is_some() && b.fec.fec_live.is_none());
}

/// FEC-off byte identity. The scene is scripted and the
/// digest was recorded before any block code
/// existed. With FEC off every later step must reproduce it exactly.
#[tokio::test]
async fn fec_off_sent_frames_match_the_r6c_golden() {
    let mut b = framed_bridge();
    // The daemon is always adaptive; the golden is the off control arm.
    b.set_fec_mode_for_test(crate::config::FecMode::Off);
    submit_tiles(&mut b, 10);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    submit_tiles(&mut b, 4);
    send_all(&mut b);
    b.emit_frame_dimensions(3, 160, 96);
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    submit_tiles(&mut b, 7);
    send_all(&mut b);
    let (n, digest) = frames_digest(&b.hooks.test.sent_frames_for_test);
    println!("GOLDEN frames={n} digest={digest:#018x}");
    assert_eq!((n, digest), (GOLDEN_FRAMES, GOLDEN_DIGEST));
}

/// The send-rate tracker behind the run limit counts bundles that would join a
/// block: not pads, not control frames. The scene is the golden's.
#[tokio::test]
async fn the_run_limit_counts_only_protected_source_bundles() {
    let mut b = framed_bridge();
    b.set_fec_mode_for_test(crate::config::FecMode::Adaptive);
    submit_tiles(&mut b, 10);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    submit_tiles(&mut b, 4);
    send_all(&mut b);
    b.emit_frame_dimensions(3, 160, 96);
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    submit_tiles(&mut b, 7);
    send_all(&mut b);
    let n = b.hooks.test.sent_frames_for_test.len() as u64;
    let counted = b.fec.fec_adapt.as_ref().unwrap().sent_for_test();
    assert!(counted > 0, "premise: tile bundles were counted");
    // The scene sealed a pad bundle, a frame-dimensions frame and a lone datagram
    // besides the tiles: none of them is a source.
    assert!(counted + 3 <= n, "counted {counted} of {n} frames");
    // A new session starts the tracker over.
    b.fire_session_reset(H);
    assert_eq!(b.fec.fec_adapt.as_ref().unwrap().sent_for_test(), 0);
}

/// Adaptive mode with nothing live is FEC off, byte for byte.
#[tokio::test]
async fn adaptive_with_no_live_params_matches_the_r6c_golden() {
    let mut b = framed_bridge();
    b.set_fec_mode_for_test(crate::config::FecMode::Adaptive);
    assert!(b.fec.fec_machinery() && b.fec.fec_live.is_none(), "premise");
    submit_tiles(&mut b, 10);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    submit_tiles(&mut b, 4);
    send_all(&mut b);
    b.emit_frame_dimensions(3, 160, 96);
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    submit_tiles(&mut b, 7);
    send_all(&mut b);
    let (n, digest) = frames_digest(&b.hooks.test.sent_frames_for_test);
    println!("GOLDEN frames={n} digest={digest:#018x}");
    assert_eq!((n, digest), (GOLDEN_FRAMES, GOLDEN_DIGEST));
}

/// Adaptive mode on a clean link (loss reports with no loss arrive, the
/// controller runs) is FEC off, byte for byte.
#[tokio::test]
async fn adaptive_after_clean_loss_reports_matches_the_r6c_golden() {
    let mut b = framed_bridge();
    b.set_fec_mode_for_test(crate::config::FecMode::Adaptive);
    assert!(b.fec.fec_machinery() && b.fec.fec_live.is_none(), "premise");
    for _ in 0..3 {
        let lr = ghostframe_protocol::fec::feedback::LossReport {
            received: 5000,
            ..Default::default()
        }
        .encode();
        b.dispatch_inbound_datagram(H, &lr);
    }
    assert_eq!(
        b.fec
            .fec_adapt
            .as_ref()
            .expect("adaptive")
            .estimator()
            .reports_seen(),
        3,
        "premise: the controller saw the reports"
    );
    assert!(b.fec.fec_live.is_none());
    submit_tiles(&mut b, 10);
    let now = now_std();
    let template = frame::pad_template_for_test(100);
    let probe = ProbeTag {
        id: 1,
        min_probes: 1,
        min_bytes: 1,
        bytes_sent_before: 0,
    };
    b.wire
        .reliable_emitter
        .submit_h264_pad(&template, probe, now);
    submit_tiles(&mut b, 4);
    send_all(&mut b);
    b.emit_frame_dimensions(3, 160, 96);
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    submit_tiles(&mut b, 7);
    send_all(&mut b);
    let (n, digest) = frames_digest(&b.hooks.test.sent_frames_for_test);
    println!("GOLDEN frames={n} digest={digest:#018x}");
    assert_eq!((n, digest), (GOLDEN_FRAMES, GOLDEN_DIGEST));
}

/// Sizes are what they were before the slimmer headers: the record limit, the
/// tile payload (tile datagrams are not full, so the payload is held) and the
/// H.264 record (fragments and pads fill the datagram, so the record is held,
/// and the 6 bytes the header saved are payload: 1162 against 1156).
#[test]
fn record_sizes_unchanged() {
    // A path datagram of 1200 bytes less the 2 of WebTransport framing.
    let limit = ghostframe_lib_packer_limit(1200 - 2);
    assert_eq!(limit, 1181);
    assert_eq!(frame::tile_fragment_payload(limit), 1157);
    assert_eq!(frame::h264_fragment_payload(limit), 1162);
    // The H.264 record is the 1178 bytes the old 22-byte header and 1156
    // payload made.
    assert_eq!(
        ghostframe_protocol::record::H264_FRAGMENT_HEADER_LEN + frame::h264_fragment_payload(limit),
        1178
    );
    // The largest record of either kind fits what the packer accepts.
    let tile_max =
        ghostframe_protocol::record::TILE_RECORD_HEADER_LEN + frame::tile_fragment_payload(limit);
    let h264_max =
        ghostframe_protocol::record::H264_FRAGMENT_HEADER_LEN + frame::h264_fragment_payload(limit);
    assert!(tile_max <= limit, "{tile_max} > {limit}");
    assert!(h264_max <= limit, "{h264_max} > {limit}");
}

// ---- FRAME_INFO: one per frame, never a bundle of its own ----

mod frame_info_wire {
    use super::*;
    use crate::tile::CodecState;
    use ghostframe_protocol::frame_info::FrameInfo;
    use ghostframe_protocol::record::{Record, parse_record};
    use std::collections::HashMap;

    const W: u32 = 128;

    /// A frame of one dirty tile, committed through the production tile arm
    /// (`on_tile_done`) at `seq`, captured at `capture_us` on the server's clock.
    fn commit_one_tile_frame(b: &mut IoBridge, seq: u32, capture_us: u32) {
        commit_frame(b, seq, capture_us, true, false);
    }

    /// As above; `pixels_ok == false` is a frame whose pixels failed (it returns
    /// before sending anything) and `unchanged` an idle tick.
    fn commit_frame(b: &mut IoBridge, seq: u32, capture_us: u32, pixels_ok: bool, unchanged: bool) {
        commit_frame_naming(b, seq, capture_us, pixels_ok, unchanged, None);
    }

    /// `commit_frame` for a frame the embedder says shows the input `named`.
    fn commit_frame_naming(
        b: &mut IoBridge,
        seq: u32,
        capture_us: u32,
        pixels_ok: bool,
        unchanged: bool,
        named: Option<u32>,
    ) {
        b.hooks.test.test_commit_dg_size = Some(1200);
        b.tile.scheduler.resize(4, 4);
        b.tile.metrics_tracker.resize(4, 4);
        // An H.264 tile takes the CDF 5/3 fallback the worker already encoded.
        b.tile.metrics_tracker.get_mut(0, 0).codec_state = CodecState::H264 { frames_in_h264: 9 };
        let out = TileOut {
            pixels: if pixels_ok {
                Ok(PixelSource::Frame)
            } else {
                Err("scripted pixel failure".into())
            },
            palrle: OwnedPalRle::default(),
            cdf53_dirty: Vec::new(),
            cdf53_escalation: Vec::new(),
            cdf53_fallback: vec![(
                (0, 0),
                Cdf53Encoded {
                    present_passes: 1,
                    passes: vec![(0, vec![7u8; 8])],
                },
            )],
            timings: TileTimings::default(),
        };
        let inflight = InFlight {
            seq,
            epoch: b.sessions.session_epoch,
            meta: frame::FrameMeta {
                width: W,
                height: W,
                stride: W * 4,
                timestamp_us: capture_us,
                capture_done_ns: 0,
                capture_start_ns: 0,
                input_echo: named,
                unchanged,
            },
            max_dg_size: 1200,
            stage: frame::InFlightStage::FinishingTile {
                solid_colors: HashMap::new(),
                dirty_xy: vec![(0, 0)],
                max_frag: 1000,
                escalation_candidates: Vec::new(),
                stranded_count: 0,
                frame_palette_set_count: 0,
                trace: Default::default(),
            },
        };
        b.on_tile_done(inflight, out, vec![0x40; (W * W * 4) as usize].into(), 0);
    }

    /// Every record of every frame sent, with the index of its frame.
    fn sent_records(b: &IoBridge) -> Vec<(usize, Vec<u8>)> {
        b.hooks
            .test
            .sent_frames_for_test
            .iter()
            .enumerate()
            .flat_map(|(i, f)| frame_records(f).into_iter().map(move |r| (i, r)))
            .collect()
    }

    fn frame_infos(b: &IoBridge) -> Vec<(usize, FrameInfo)> {
        sent_records(b)
            .into_iter()
            .filter_map(|(i, r)| match parse_record(&r) {
                Ok(Record::FrameInfo { frame_seq, body }) => Some((
                    i,
                    FrameInfo::parse(frame_seq, body).expect("a readable FRAME_INFO"),
                )),
                _ => None,
            })
            .collect()
    }

    /// Review Focus 4, server side: an idle screen sends nothing, and a frame
    /// with content sends one FRAME_INFO in the bundle that carries its tile.
    #[tokio::test]
    async fn frame_info_never_makes_its_own_bundle() {
        // An idle tick: no frame has content, so nothing is queued and nothing
        // is sent. A FRAME_INFO queued with no content behind it is not sent
        // either: it waits for a record to ride with.
        let mut idle = framed_bridge();
        assert!(idle.flush_bundles());
        assert!(
            idle.hooks.test.sent_frames_for_test.is_empty(),
            "idle: no bundle"
        );
        idle.queue_frame_info(1, 10, None, None);
        assert!(idle.flush_bundles());
        assert!(
            idle.hooks.test.sent_frames_for_test.is_empty(),
            "a FRAME_INFO with nothing to ride with makes no bundle"
        );

        // A frame with one dirty tile: exactly one FRAME_INFO, in the same
        // bundle as the tile.
        let mut b = framed_bridge();
        commit_one_tile_frame(&mut b, 42, 4242);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos.len(), 1, "one FRAME_INFO: {infos:?}");
        let (frame_idx, info) = &infos[0];
        assert_eq!(info.frame_seq, 42);
        assert_eq!(info.capture_us, Some(4242));
        assert_eq!(info.input_echo, None, "the echo is a later change's");
        let tiles_in_that_bundle = sent_records(&b)
            .iter()
            .filter(|(i, r)| {
                i == frame_idx && r[0] == ghostframe_protocol::record::RECORD_KIND_TILE
            })
            .count();
        assert!(tiles_in_that_bundle >= 1, "it rides with the frame's tile");
        for (i, _) in sent_records(&b) {
            let kinds: Vec<u8> = sent_records(&b)
                .iter()
                .filter(|(j, _)| *j == i)
                .map(|(_, r)| r[0])
                .collect();
            assert_ne!(
                kinds,
                vec![ghostframe_protocol::record::RECORD_KIND_FRAME_INFO],
                "bundle {i} is a FRAME_INFO and nothing else"
            );
        }
    }

    struct NoopInjector;
    impl crate::transport::input_inject::InputInjector for NoopInjector {
        fn pointer_move(&self, _: i16, _: i16) {}
        fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
        fn wheel(&self, _: i16, _: i16) {}
        fn key(&self, _: u32, _: bool) {}
    }

    /// A bridge whose live session sent HELLO (with or without
    /// `CAP_INPUT_ECHO`) and then one stamped keypress.
    fn bridge_after_input(cap: bool, stamp: u32) -> IoBridge {
        use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
        let mut b = framed_bridge();
        b.host.input_injector = Some(Arc::new(NoopInjector));
        b.apply_hello(
            H,
            HelloMsg {
                caps: ClientCapabilities {
                    supports_h264: false,
                    input_echo: cap,
                },
            },
        );
        b.dispatch_feedback_bytes(
            H,
            &test_input::input_bytes_at(test_input::InputEvent::KeyDown { keysym: 0x61 }, stamp),
        );
        b
    }

    /// Spec 8.2 through the real dispatch and the real tile arm: the INPUT's
    /// stamp rides the first frame with content, with its stages and the
    /// heuristic source, and the next frame carries none.
    #[tokio::test]
    async fn the_first_changed_frame_after_an_input_echoes_its_stamp_once() {
        let mut b = bridge_after_input(true, 0xBEEF);
        commit_one_tile_frame(&mut b, 10, 1000);
        commit_one_tile_frame(&mut b, 11, 2000);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos.len(), 2, "{infos:?}");
        let first = &infos[0].1;
        assert_eq!(first.frame_seq, 10);
        assert_eq!(first.input_echo, Some(0xBEEF));
        assert_eq!(
            first.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_HEURISTIC)
        );
        assert!(first.stages.is_some(), "stages travel with the echo");
        let second = &infos[1].1;
        assert_eq!(second.frame_seq, 11);
        assert_eq!(
            (second.input_echo, second.stages, second.echo_source),
            (None, None, None),
            "one input, one echo"
        );
    }

    /// Spec 8.2: a frame that sends nothing (its pixels failed, or an idle
    /// tick) passes the echo on; the next changed frame carries it. Guards the
    /// call site, not `InputEcho`: `queue_frame_info` is only reached by a frame
    /// that has content.
    #[tokio::test]
    async fn a_frame_that_sends_nothing_passes_the_echo_on() {
        let mut b = bridge_after_input(true, 0xBEEF);
        commit_frame(&mut b, 10, 1000, false, false);
        commit_frame(&mut b, 11, 1100, true, true);
        commit_one_tile_frame(&mut b, 12, 1200);
        send_all(&mut b);
        let infos = frame_infos(&b);
        let by_seq = |s: u32| infos.iter().find(|(_, i)| i.frame_seq == s).map(|(_, i)| i);
        assert!(by_seq(10).is_none() && by_seq(11).is_none(), "{infos:?}");
        assert_eq!(
            by_seq(12)
                .expect("the changed frame's FRAME_INFO")
                .input_echo,
            Some(0xBEEF)
        );
    }

    fn inject_more(b: &mut IoBridge, keysym: u32, stamp: u32) {
        b.dispatch_feedback_bytes(
            H,
            &test_input::input_bytes_at(test_input::InputEvent::KeyDown { keysym }, stamp),
        );
    }

    /// A bridge whose injector hands stamps to an embedder (`names_inputs`).
    fn bridge_with_embedder_input(stamp: u32) -> IoBridge {
        use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
        struct Stamping;
        impl crate::transport::input_inject::InputInjector for Stamping {
            fn pointer_move(&self, _: i16, _: i16) {}
            fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
            fn wheel(&self, _: i16, _: i16) {}
            fn key(&self, _: u32, _: bool) {}
            fn names_inputs(&self) -> bool {
                true
            }
        }
        let mut b = framed_bridge();
        b.host.input_injector = Some(Arc::new(Stamping));
        b.apply_hello(
            H,
            HelloMsg {
                caps: ClientCapabilities {
                    supports_h264: false,
                    input_echo: true,
                },
            },
        );
        inject_more(&mut b, 0x61, stamp);
        b
    }

    /// Spec 8.5 / R18: an input delivered to an embedder is not armed for the
    /// heuristic. An unrelated frame that changes first echoes nothing; the
    /// frame the embedder names carries the stamp once, with `echo_source` 1
    /// and `stages[0]` the span from injection to the frame's processing start.
    #[tokio::test]
    async fn embedder_echo_names_its_frame() {
        let mut b = bridge_with_embedder_input(0xAAAA);
        std::thread::sleep(std::time::Duration::from_millis(10));
        commit_one_tile_frame(&mut b, 9, 900); // a cursor blink
        std::thread::sleep(std::time::Duration::from_millis(10));
        b.note_capture_start();
        // Long against the 20 ms before it, so a loaded machine that stretches
        // the earlier sleeps still leaves `s0 < s1`.
        std::thread::sleep(std::time::Duration::from_millis(150));
        commit_frame_naming(&mut b, 10, 1000, true, false, Some(0xAAAA));
        commit_one_tile_frame(&mut b, 11, 2000);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos.len(), 3, "{infos:?}");
        let by_seq = |s: u32| {
            infos
                .iter()
                .find(|(_, i)| i.frame_seq == s)
                .map(|(_, i)| i)
                .unwrap()
        };
        assert_eq!(
            by_seq(9).input_echo,
            None,
            "the unrelated frame echoes nothing"
        );
        let named = by_seq(10);
        assert_eq!(named.input_echo, Some(0xAAAA));
        assert_eq!(
            named.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_EMBEDDER)
        );
        let [s0, s1] = named.stages.expect("stages travel with the echo");
        assert!(s0 >= 20_000, "injection to processing start: {s0}");
        assert!(s1 >= 150_000, "processing start to built: {s1}");
        assert!(
            s0 < s1,
            "the 20 ms before capture < the 150 ms after: {s0} {s1}"
        );
        assert_eq!(by_seq(11).input_echo, None, "one input, one echo");
    }

    /// R18 (b): a stamp the heuristic already echoed is not echoed again when
    /// the embedder names it (an injector that does not own the input).
    #[tokio::test]
    async fn a_stamp_echoed_once_is_not_echoed_again() {
        let mut b = bridge_after_input(true, 0xAAAA);
        commit_one_tile_frame(&mut b, 9, 900);
        commit_frame_naming(&mut b, 10, 1000, true, false, Some(0xAAAA));
        send_all(&mut b);
        let infos = frame_infos(&b);
        let echoes: Vec<_> = infos
            .iter()
            .filter(|(_, i)| i.input_echo.is_some())
            .collect();
        assert_eq!(echoes.len(), 1, "{infos:?}");
        assert_eq!(
            echoes[0].1.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_HEURISTIC)
        );
    }

    /// Spec 8.5, "the heuristic is off for that input": when the embedder
    /// names the very input the heuristic holds, the heuristic's pending
    /// stamp is spent, so the next changed frame does not echo it again.
    #[tokio::test]
    async fn an_embedder_echo_spends_the_heuristics_pending_stamp() {
        let mut b = bridge_after_input(true, 0xBEEF);
        commit_frame_naming(&mut b, 10, 1000, true, false, Some(0xBEEF));
        commit_one_tile_frame(&mut b, 11, 2000);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos.len(), 2, "{infos:?}");
        assert_eq!(infos[0].1.input_echo, Some(0xBEEF));
        assert_eq!(
            infos[0].1.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_EMBEDDER)
        );
        assert_eq!(
            (infos[1].1.input_echo, infos[1].1.echo_source),
            (None, None),
            "one input, one echo: the heuristic does not take it again"
        );
    }

    /// A stamp the session never injected is not an echo: the frame falls
    /// back to the heuristic, and the pending input is not lost.
    #[tokio::test]
    async fn an_unknown_embedder_stamp_keeps_the_heuristic() {
        let mut b = bridge_after_input(true, 0xBEEF);
        commit_frame_naming(&mut b, 10, 1000, true, false, Some(0x1234));
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos[0].1.input_echo, Some(0xBEEF));
        assert_eq!(
            infos[0].1.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_HEURISTIC)
        );
    }

    /// Without `CAP_INPUT_ECHO` a named frame echoes nothing either.
    #[tokio::test]
    async fn an_embedder_echo_needs_the_cap() {
        let mut b = bridge_after_input(false, 0xBEEF);
        commit_frame_naming(&mut b, 10, 1000, true, false, Some(0xBEEF));
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(
            (infos[0].1.input_echo, infos[0].1.echo_source),
            (None, None)
        );
    }

    /// A frame that names nothing (what an older `GfFrame`, or a zeroed
    /// `has_input_echo`, becomes) keeps the heuristic: `echo_source` 0.
    #[tokio::test]
    async fn zeroed_frame_keeps_heuristic() {
        let mut b = bridge_after_input(true, 0xBEEF);
        commit_frame_naming(&mut b, 10, 1000, true, false, None);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos[0].1.input_echo, Some(0xBEEF));
        assert_eq!(
            infos[0].1.echo_source,
            Some(ghostframe_protocol::frame_info::ECHO_SOURCE_HEURISTIC)
        );
    }

    /// Without `CAP_INPUT_ECHO` the INPUT is injected and nothing is echoed.
    #[tokio::test]
    async fn no_echo_for_a_client_without_the_cap() {
        let mut b = bridge_after_input(false, 0xBEEF);
        commit_one_tile_frame(&mut b, 10, 1000);
        send_all(&mut b);
        let infos = frame_infos(&b);
        assert_eq!(infos.len(), 1, "{infos:?}");
        assert_eq!(infos[0].1.input_echo, None);
        assert_eq!(infos[0].1.stages, None);
    }

    /// The client numbers records by position in the bundle, FRAME_INFO
    /// included, so a CONTENT_REJECTED for the second tile of
    /// `[FRAME_INFO, A, B]` says `record_idx` 2 and must reach B, not miss.
    #[tokio::test]
    async fn content_rejected_behind_a_frame_info_names_the_right_tile() {
        use crate::transport::reliable_emitter::Content;
        use ghostframe_protocol::fec::repair_status::StatusRecord;
        let mut b = framed_bridge();
        b.queue_frame_info(7, 70, None, None);
        submit_tiles(&mut b, 2);
        send_all(&mut b);
        let frames = b.hooks.test.sent_frames_for_test.clone();
        assert_eq!(frames.len(), 1, "premise: one bundle");
        let kinds: Vec<u8> = frame_records(&frames[0]).iter().map(|r| r[0]).collect();
        assert_eq!(kinds, [0x03, 0x01, 0x01], "premise: [FRAME_INFO, A, B]");
        let id = frame_seq(&frames[0]);
        let key = |i: u32| Content::Tile(EmitKey::new(100 + i, 1, 2, 0));
        let at = |b: &IoBridge, idx| {
            b.loss
                .transmission_ledger
                .record_for(id, idx)
                .map(|(_, c)| c)
        };
        assert_eq!(at(&b, 0), None, "the FRAME_INFO is not content");
        assert_eq!(at(&b, 1), Some(key(0)));
        assert_eq!(at(&b, 2), Some(key(1)), "B, not past the end");
        assert_eq!(at(&b, 3), None);

        b.handle_status_record(StatusRecord::ContentRejected(vec![(id, 2)]));
        assert_eq!(b.fec.fec_in.content_rejected_tile, 1);
        assert_eq!(b.fec.fec_in.content_rejected_unknown, 0);
        // The FRAME_INFO's own position re-encodes nothing.
        b.handle_status_record(StatusRecord::ContentRejected(vec![(id, 0)]));
        assert_eq!(b.fec.fec_in.content_rejected_tile, 1);
        assert_eq!(b.fec.fec_in.content_rejected_unknown, 1);

        // After the ACK the recent-bundle ring answers the same way.
        ack_batch(&mut b, &[id]);
        assert!(b.loss.transmission_ledger.peek(id).is_none(), "premise");
        b.handle_status_record(StatusRecord::ContentRejected(vec![(id, 2)]));
        assert_eq!(b.fec.fec_in.content_rejected_tile, 2);
        assert_eq!(
            b.wire.recent_bundles.record_at(id, 2).map(|r| r.1),
            Some(key(1))
        );
        assert_eq!(b.wire.recent_bundles.record_at(id, 0), None);
    }

    /// A newer frame's FRAME_INFO does not wait for, or displace without a
    /// trace, an older one still queued: both ride, in order.
    #[tokio::test]
    async fn queued_frame_infos_all_ride_with_the_next_record() {
        let mut b = framed_bridge();
        b.queue_frame_info(7, 70, None, None);
        b.queue_frame_info(8, 80, None, None);
        submit_tiles(&mut b, 1);
        send_all(&mut b);
        let got: Vec<(u32, Option<u32>)> = frame_infos(&b)
            .iter()
            .map(|(_, i)| (i.frame_seq, i.capture_us))
            .collect();
        assert_eq!(got, [(7, Some(70)), (8, Some(80))]);
        assert_eq!(b.hooks.test.sent_frames_for_test.len(), 1, "one bundle");
    }

    /// A FRAME_INFO that does not fit beside a full record never forces a
    /// bundle of its own, and never shortens the record: it waits.
    #[tokio::test]
    async fn a_full_record_is_not_shortened_for_a_frame_info() {
        let mut b = framed_bridge();
        let limit = ghostframe_lib_packer_limit(RAW - 1);
        b.queue_frame_info(3, 30, None, None);
        let now = now_std();
        b.wire.reliable_emitter.submit_one(
            EmitKey::new(100, 1, 2, 0),
            tile_bytes(limit, 0).into(),
            now,
            None,
            now,
        );
        send_all(&mut b);
        let frames = &b.hooks.test.sent_frames_for_test;
        assert_eq!(frames.len(), 1, "only the full tile's bundle");
        assert_eq!(frame_records(&frames[0]), vec![tile_bytes(limit, 0)]);
        assert!(frame_infos(&b).is_empty(), "it waited");
    }
}
