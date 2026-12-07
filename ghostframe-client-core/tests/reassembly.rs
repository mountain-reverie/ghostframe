// SPDX-License-Identifier: MIT OR Apache-2.0
//! Integration tests for the full datagram reassembly pipeline
//! (`ClientCore::handle_datagram`). Datagrams are generated with the
//! server-side `fragment_tile` so the tests exercise the exact wire format
//! the client sees in production.

use ghostframe_client_core::{ClientConfig, ClientCore, Event, PollOutput};
use ghostframe_protocol::protocol::{
    Codec, TILE_DATAGRAM_FLAG, TileFragmentInputs, build_frame_dimensions_datagram, fragment_tile,
};

fn test_core() -> ClientCore {
    let mut core = ClientCore::new(
        ClientConfig {
            indices_raw_enabled: true,
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    // Drain the Hello stream message so tests observe a clean outbox.
    while core.poll_transmit(0).is_some() {}
    core
}

fn tile_datagrams(
    frame_seq: u32,
    x: u8,
    y: u8,
    codec: Codec,
    pass: u8,
    payload: &[u8],
    mtu_payload: usize,
) -> Vec<Vec<u8>> {
    fragment_tile(
        &TileFragmentInputs {
            frame_seq: frame_seq | TILE_DATAGRAM_FLAG,
            tile_x: x,
            tile_y: y,
            codec,
            generation: 1,
            pass,
            timestamp_us: 0,
            repaint: false,
        },
        payload,
        mtu_payload,
    )
    .unwrap()
}

/// A CDF53 pass payload whose three channels each RLE-decode to 128 zero
/// bytes: `[u16 BE len=1][0xFF]` per channel (0xFF => 128-byte zero run).
/// A valid **pass 0** payload: present_passes prefix (bit 0 set, naming
/// only pass 0 itself) followed by the 3-channel block.
fn valid_cdf53_payload() -> Vec<u8> {
    let mut p = vec![0x00, 0x01]; // present_passes = 0x0001
    for _ in 0..3 {
        p.extend_from_slice(&[0x00, 0x01, 0xFF]);
    }
    p
}

#[test]
fn solid_tile_roundtrip_single_fragment() {
    let mut core = test_core();
    // Solid payload is BGRA [0x11, 0x22, 0x33, 0xFF].
    let dgs = tile_datagrams(1, 3, 4, Codec::Solid, 0, &[0x11, 0x22, 0x33, 0xFF], 1200);
    assert_eq!(dgs.len(), 1);
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 1_000);
    match &evs[..] {
        [
            Event::TileReady {
                frame_seq: 1,
                tile_x: 3,
                tile_y: 4,
                rgba,
            },
        ] => {
            assert_eq!(&rgba[..4], &[0x33, 0x22, 0x11, 255]); // BGRA -> RGBA
            assert_eq!(rgba.len(), 4096);
            // Every pixel is the same expanded color.
            assert_eq!(&rgba[4..8], &[0x33, 0x22, 0x11, 255]);
        }
        other => panic!("unexpected events: {other:?}"),
    }
}

#[test]
fn a_tile_split_over_several_datagrams_is_refused() {
    let mut core = test_core();
    // A valid CDF 5/3 pass 0 payload cut into three tiny fragments. A tile is one
    // datagram now: none of the fragments is stored, and none completes a tile.
    let payload = valid_cdf53_payload();
    let dgs = tile_datagrams(5, 1, 2, Codec::Cdf53, 0, &payload, 4);
    assert_eq!(dgs.len(), 3);
    for dg in dgs.iter().rev() {
        assert!(
            core.handle_datagram(&ghostframe_client_core::frame_one(dg), 100)
                .is_empty()
        );
    }
    // The same payload as one datagram completes.
    let one = tile_datagrams(5, 1, 2, Codec::Cdf53, 0, &payload, 1200);
    assert_eq!(one.len(), 1);
    assert!(
        core.handle_datagram(&ghostframe_client_core::frame_one(&one[0]), 101)
            .iter()
            .any(|e| matches!(e, Event::TileReady { frame_seq: 5, .. }))
    );
}

#[test]
fn sentinel_emits_frame_dimensions() {
    let mut core = test_core();
    let dg = build_frame_dimensions_datagram(7, 0, 1920, 1080);
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 1_000);
    match &evs[..] {
        [
            Event::FrameDimensions {
                width: 1920,
                height: 1080,
            },
        ] => {}
        other => panic!("unexpected events: {other:?}"),
    }
}

#[test]
fn an_eviction_datagram_becomes_an_event() {
    let mut core = test_core();
    let dg = ghostframe_protocol::eviction::build_eviction_datagram(
        ghostframe_protocol::eviction::EvictionReason::DisplacedByNewSession,
    );

    let events = core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 1_000);

    assert!(
        events.iter().any(|e| matches!(
            e,
            Event::Evicted {
                reason: ghostframe_protocol::eviction::EvictionReason::DisplacedByNewSession
            }
        )),
        "an eviction datagram must surface as an event, not be silently \
         dropped as an unknown tile: got {events:?}"
    );
}

#[test]
fn an_eviction_datagram_is_not_rejected_and_leaves_no_assembly_state() {
    let mut core = test_core();
    let dg = ghostframe_protocol::eviction::build_eviction_datagram(
        ghostframe_protocol::eviction::EvictionReason::DisplacedByNewSession,
    );

    let _ = core.handle_datagram(&ghostframe_client_core::frame_plain(0, &[&dg]), 1_000);

    // The bundle that carried it arrived, so it is acknowledged (ACK v4);
    // the notice itself is a valid record: it must not be reported
    // CONTENT_REJECTED, as it would be if it were mistaken for broken tile
    // content.
    if let Some(t) = core.poll_timeout() {
        let _ = core.on_timeout(t);
    }
    let (mut saw_ack, mut saw_rejected) = (false, false);
    while let Some(out) = core.poll_transmit(2_000) {
        match out {
            PollOutput::Datagram(b)
                if b.first() == Some(&ghostframe_protocol::fec::feedback::FEC_ACK_V4_MSG_TYPE) =>
            {
                saw_ack = true
            }
            PollOutput::RepairStatus(_) => saw_rejected = true,
            _ => {}
        }
    }
    assert!(saw_ack, "control: the bundle is acknowledged");
    assert!(
        !saw_rejected,
        "an eviction notice must not be rejected as tile content"
    );

    // And it must not fall through into tile assembly as a Codec::Skip tile
    // at the eviction sentinel coordinates (254, 254).
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 2_000);
    assert!(
        !evs.iter().any(|e| matches!(e, Event::TileReady { .. })),
        "eviction sentinel must never reach tile assembly: {evs:?}"
    );
}

#[test]
fn cdf53_ack_deferred_until_prevalidation() {
    let mut core = test_core();

    // Valid CDF53 pass: prevalidation succeeds -> TileReady + deferred ACK.
    let dgs = tile_datagrams(1, 2, 3, Codec::Cdf53, 0, &valid_cdf53_payload(), 1200);
    assert_eq!(dgs.len(), 1);

    // No ACK datagram is emitted synchronously during handle_datagram (the
    // ACK batcher buffers a single entry until its deadline).
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 1_000);
    assert!(
        evs.iter().any(|e| matches!(e, Event::TileReady { .. })),
        "valid cdf53 must produce TileReady: {evs:?}"
    );
    assert!(
        core.poll_transmit(1_000).is_none(),
        "no ACK should flush before the batcher deadline"
    );

    // Drive the ACK batcher deadline; the flushed ACK batch datagram (0x03)
    // now appears.
    let deadline = core.poll_timeout().expect("ack batcher deadline pending");
    let _ = core.on_timeout(deadline);
    let ack = core
        .poll_transmit(deadline)
        .expect("ACK datagram after deadline");
    match ack {
        // The bundle's ACK v4 batch rides the Datagram channel as 0x08;
        // decode-error messages ride the Stream channel.
        PollOutput::Datagram(buf) => assert_eq!(
            buf[0],
            ghostframe_protocol::fec::feedback::FEC_ACK_V4_MSG_TYPE,
            "expected AckBatch datagram"
        ),
        other => panic!("expected ACK datagram, got {other:?}"),
    }
    // Drain any trailing outputs.
    while core.poll_transmit(deadline).is_some() {}

    // Corrupt CDF53 pass (truncated: only one channel present) ->
    // prevalidation fails: a Stream decode-error message is emitted and NO
    // ACK entry is queued for it.
    let corrupt = tile_datagrams(2, 4, 5, Codec::Cdf53, 0, &[0x00, 0x01, 0xFF], 1200);
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&corrupt[0]), 2_000);
    assert!(
        evs.iter().any(|e| matches!(e, Event::DecodeError { .. })),
        "corrupt cdf53 must produce DecodeError event: {evs:?}"
    );

    // The decode-error Stream message [0x04, codec, x, y, code] is queued.
    let mut saw_stream_error = false;
    let mut saw_ack = false;
    while let Some(out) = core.poll_transmit(2_000) {
        match out {
            PollOutput::Stream(b) if b.first() == Some(&0x04) => saw_stream_error = true,
            PollOutput::Datagram(b)
                if b.first() == Some(&ghostframe_protocol::fec::feedback::FEC_ACK_V4_MSG_TYPE) =>
            {
                saw_ack = true
            }
            _ => {}
        }
    }
    // Flush any pending batcher deadlines and re-check for a stray ACK
    // datagram (a NACK is 0x05, which is fine and not an ACK).
    if let Some(t) = core.poll_timeout() {
        let _ = core.on_timeout(t);
        while let Some(out) = core.poll_transmit(t) {
            if let PollOutput::Datagram(b) = out
                && b.first() == Some(&0x04)
            {
                saw_ack = true;
            }
        }
    }
    assert!(saw_stream_error, "expected decode-error stream message");
    assert!(!saw_ack, "corrupt cdf53 must not produce an ACK");
}

// ── datagram_counts: the e2e gates' measurement ──────────────────────────────

/// `datagram_counts` must split datagrams the way `handle_datagram` dispatches
/// them, because five e2e tests decide pass/fail on those two numbers.
///
/// Both tile and frame datagrams are built by the **server's** `fragment_tile`
/// / `fragment_frame`, so the discriminator under test is the one production
/// actually sets. Asserting against a hand-written byte with bit 31 flipped
/// would pass just as happily if the classifier were reading the wrong bit.
#[test]
fn datagram_counts_split_tile_and_frame_as_the_dispatch_does() {
    use ghostframe_protocol::protocol::fragment_frame;

    let mut core = test_core();
    assert_eq!(
        core.datagram_counts(),
        (0, 0),
        "a fresh core has counted nothing"
    );

    // One tile, fragmented small enough to span several datagrams: the
    // counter is per datagram, not per tile.
    //
    // The payload is deliberately not a decodable pass. A datagram counts
    // because it arrived and was classified, not because its tile decoded --
    // otherwise the counts would silently under-report exactly on the lossy
    // and malformed sessions where they matter most. Moving the increment
    // below the decode would fail this.
    let tile = tile_datagrams(1, 0, 0, Codec::Cdf53, 0, &[0x5Au8; 200], 32);
    assert!(
        tile.len() > 1,
        "tile payload should span multiple datagrams"
    );
    for dg in &tile {
        core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0);
    }
    assert_eq!(
        core.datagram_counts(),
        (tile.len() as u64, 0),
        "every tile datagram counts on the tile side, and none on the frame side"
    );

    let frame = fragment_frame(7, 0, true, &[0x41u8; 3000], 1200).unwrap();
    assert!(
        frame.len() > 1,
        "frame payload should span multiple datagrams"
    );
    for dg in &frame {
        core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0);
    }
    assert_eq!(
        core.datagram_counts(),
        (tile.len() as u64, frame.len() as u64),
        "frame datagrams must not be attributed to the tile side"
    );
}

/// Anything that is not a protocol tile/frame datagram must leave both
/// counters alone. A counter that drifts upward on ping/pong would make
/// `tile_seen` true on a session that never received a tile -- the exact
/// false pass these gates exist to prevent.
#[test]
fn datagram_counts_ignore_non_protocol_traffic() {
    let mut core = test_core();

    core.handle_datagram(&ghostframe_client_core::frame_one(b""), 0);
    core.handle_datagram(&ghostframe_client_core::frame_one(b"pong"), 0);
    // Long enough to pass the ping/pong guard, one byte short of a frame
    // header (22): neither a tile nor a frame datagram.
    core.handle_datagram(&ghostframe_client_core::frame_one([0u8; 21]), 0);
    assert_eq!(
        core.datagram_counts(),
        (0, 0),
        "empty, ping/pong and header-less datagrams are not protocol datagrams"
    );
}

/// One Solid tile datagram for `(x, 0)` whose header carries `sent_us` as
/// the sender's emit stamp, the way the server's emitter writes it.
fn stamped_solid(frame_seq: u32, x: u8, sent_us: u32) -> Vec<u8> {
    let mut dg = tile_datagrams(frame_seq, x, 0, Codec::Solid, 0, &[1, 2, 3, 255], 1200)
        .pop()
        .expect("one fragment");
    dg[12..16].copy_from_slice(&sent_us.to_be_bytes());
    dg
}

fn suspension_reported(core: &mut ClientCore, now_us: u64) -> bool {
    ghostframe_protocol::feedback::ReceiverFeedback::decode(&core.encode_feedback(now_us))
        .expect("feedback decodes")
        .suspension_detected
}

/// The wiring from the datagram header to the suspension flag: the stamp
/// the core reads is the one at `[12..16]`, and a sentinel in between does
/// not stand in for a tile datagram.
///
/// A static screen, then one change nine seconds later, must not tell the
/// server the path was suspended -- it answers that by forcing H.264.
#[test]
fn content_after_an_idle_screen_is_not_reported_as_a_suspension() {
    let mut core = test_core();
    core.handle_datagram(
        &ghostframe_client_core::frame_one(stamped_solid(1, 0, 1_000_000)),
        50_000,
    );
    // The sender was quiet for 9.4 s; so, therefore, was the link.
    core.handle_datagram(
        &ghostframe_client_core::frame_one(stamped_solid(2, 1, 10_400_000)),
        9_450_000,
    );
    assert!(!suspension_reported(&mut core, 9_500_000));

    // A frame-dimensions sentinel arriving late carries the capture clock,
    // not an emit stamp, and must not be read as one.
    let sentinel = build_frame_dimensions_datagram(3, 7, 64, 64);
    core.handle_datagram(&ghostframe_client_core::frame_one(&sentinel), 12_000_000);
    assert!(!suspension_reported(&mut core, 12_050_000));

    // Whereas the path sitting on a datagram is still reported: sent 10 ms
    // after the last tile datagram, delivered 3 s after it.
    core.handle_datagram(
        &ghostframe_client_core::frame_one(stamped_solid(4, 2, 10_410_000)),
        12_450_000,
    );
    assert!(suspension_reported(&mut core, 12_500_000));
}

// ---- repaint hold (#478) ----

fn drain_datagrams(core: &mut ClientCore) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(o) = core.poll_transmit(0) {
        if let PollOutput::Datagram(b) = o {
            out.push(b);
        }
    }
    out
}

fn payload_core() -> ClientCore {
    let mut core = ClientCore::new(
        ClientConfig {
            indices_raw_enabled: true,
            supports_h264: true,
            tile_delivery: ghostframe_client_core::TileDelivery::Payload,
            ..Default::default()
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}
    core
}

/// One CDF 5/3 pass datagram of tile (2, 3), generation 1; pass 0 names
/// passes 0..=2.
fn cdf_pass_record(frame_seq: u32, pass: u8, repaint: bool) -> Vec<u8> {
    let mut payload = Vec::new();
    if pass == 0 {
        payload.extend_from_slice(&[0x00, 0x07]);
    }
    for _ in 0..3 {
        payload.extend_from_slice(&[0x00, 0x01, 0xFF]);
    }
    let dgs = fragment_tile(
        &TileFragmentInputs {
            frame_seq: frame_seq | TILE_DATAGRAM_FLAG,
            tile_x: 2,
            tile_y: 3,
            codec: Codec::Cdf53,
            generation: 1,
            pass,
            timestamp_us: 0,
            repaint,
        },
        &payload,
        1200,
    )
    .unwrap();
    assert_eq!(dgs.len(), 1);
    dgs.into_iter().next().unwrap()
}

fn cdf_pass(frame_seq: u32, pass: u8, repaint: bool) -> Vec<u8> {
    ghostframe_client_core::frame_one(cdf_pass_record(frame_seq, pass, repaint))
}

/// The bundle_seqs named by every ACK v4 batch queued by `now_us`.
fn acked_bundle_seqs(core: &mut ClientCore, now_us: u64) -> Vec<u32> {
    core.on_timeout(now_us);
    let mut seqs = Vec::new();
    for b in drain_datagrams(core) {
        if b[0] == 0x08 {
            seqs.extend(
                ghostframe_protocol::fec::feedback::BundleAckBatch::decode(&b)
                    .unwrap()
                    .entries
                    .iter()
                    .map(|e| e.bundle_seq),
            );
        }
    }
    seqs.sort_unstable();
    seqs
}

fn pass_flags(evs: &[Event]) -> Vec<(u8, bool)> {
    use ghostframe_client_core::TileData;
    evs.iter()
        .filter_map(|e| match e {
            Event::TilePayload {
                data:
                    TileData::Cdf53 {
                        pass_idx,
                        new_generation,
                        ..
                    },
                ..
            } => Some((*pass_idx, *new_generation)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_marked_repaint_tile_is_acknowledged_on_arrival_but_drawn_once() {
    let mut core = payload_core();
    // Out of order: 0, 2, then 1, each in its own bundle.
    let send = |core: &mut ClientCore, bundle: u32, pass: u8, now: u64| {
        core.handle_datagram(
            &ghostframe_client_core::frame_plain(
                bundle,
                &[cdf_pass_record(9, pass, true).as_slice()],
            ),
            now,
        )
    };
    let e0 = send(&mut core, 5001, 0, 1_000);
    let e2 = send(&mut core, 5002, 2, 2_000);
    // Every held datagram is acknowledged while it is still held.
    assert_eq!(acked_bundle_seqs(&mut core, 20_000), vec![5001, 5002]);
    assert!(pass_flags(&e0).is_empty(), "held: {e0:?}");
    assert!(pass_flags(&e2).is_empty(), "held: {e2:?}");
    let e1 = send(&mut core, 5003, 1, 21_000);
    assert_eq!(
        pass_flags(&e1),
        vec![(0, true), (1, false), (2, false)],
        "released whole, in pass order, first flagged"
    );
    // The ACK batch repeats earlier entries; the last bundle is now named too.
    assert!(acked_bundle_seqs(&mut core, 40_000).contains(&5003));
    let s = core.cdf53_coverage_summary();
    assert_eq!((s.tiles, s.complete), (1, 1));
    let h = core.repaint_hold_stats();
    assert_eq!((h.holds, h.released_complete, h.timeouts), (1, 1, 0));
}

#[test]
fn a_held_marked_tile_is_released_by_the_timeout_without_a_driver_change() {
    let mut core = payload_core();
    assert!(
        pass_flags(&core.handle_datagram(&cdf_pass(9, 0, true), 1_000)).is_empty(),
        "held"
    );
    let deadline = core.poll_timeout().unwrap();
    assert!(deadline <= 1_000 + 5_000_000);
    // Not yet at the bound.
    assert!(pass_flags(&core.on_timeout(1_000 + 4_999_999)).is_empty());
    let out = core.on_timeout(1_000 + 5_000_000);
    assert_eq!(pass_flags(&out), vec![(0, true)]);
    assert_eq!(core.repaint_hold_stats().timeouts, 1);
}

#[test]
fn an_unmarked_tile_is_never_held() {
    let mut core = payload_core();
    let e = core.handle_datagram(&cdf_pass(9, 0, false), 1_000);
    assert_eq!(pass_flags(&e), vec![(0, true)]);
    assert_eq!(core.repaint_hold_stats().holds, 0);
}

#[test]
fn a_frame_size_change_clears_held_tiles() {
    let mut core = payload_core();
    let dims =
        |w, h| ghostframe_client_core::frame_one(build_frame_dimensions_datagram(7, 0, w, h));
    core.handle_datagram(&dims(1920, 1080), 500);
    assert!(pass_flags(&core.handle_datagram(&cdf_pass(9, 0, true), 1_000)).is_empty());
    core.handle_datagram(&dims(1280, 720), 1_500);
    // Nothing left to time out, and the deadline no longer includes the hold.
    assert!(core.on_timeout(1_000 + 5_000_001).is_empty());
    assert_eq!(core.repaint_hold_stats().timeouts, 0);
}

/// A marked pass 0 is held; the tile's other content (a record built by
/// `other`) then arrives and must drop the hold, not leave it to fire at the
/// bound over the newer picture.
fn superseded_by(other: Vec<u8>) {
    let mut core = payload_core();
    assert!(pass_flags(&core.handle_datagram(&cdf_pass(9, 0, true), 1_000)).is_empty());
    assert_eq!(core.repaint_hold_stats().holds, 1);
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(other), 2_000);
    assert!(
        evs.iter().any(|e| matches!(e, Event::TilePayload { .. })),
        "the new content is delivered: {evs:?}"
    );
    assert_eq!(core.repaint_hold_stats().superseded, 1);
    let out = core.on_timeout(1_000 + 5_000_000);
    assert!(pass_flags(&out).is_empty(), "nothing released: {out:?}");
    assert_eq!(core.repaint_hold_stats().timeouts, 0);
}

fn tile_2_3(codec: Codec, payload: &[u8]) -> Vec<u8> {
    tile_2_3_at(10, codec, payload)
}

fn tile_2_3_at(frame_seq: u32, codec: Codec, payload: &[u8]) -> Vec<u8> {
    fragment_tile(
        &TileFragmentInputs {
            frame_seq: frame_seq | TILE_DATAGRAM_FLAG,
            tile_x: 2,
            tile_y: 3,
            codec,
            generation: 2,
            pass: 0,
            timestamp_us: 0,
            repaint: false,
        },
        payload,
        1200,
    )
    .unwrap()
    .remove(0)
}

#[test]
fn a_solid_tile_supersedes_a_held_repaint() {
    superseded_by(tile_2_3(Codec::Solid, &[1, 2, 3, 0xFF]));
}

#[test]
fn a_palrle_tile_supersedes_a_held_repaint() {
    // Bundled palette 0 with one entry, then 64 runs of 16 of index 0.
    let mut p = vec![0x01u8, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xFF];
    p.extend(std::iter::repeat_n(0x0Fu8, 64));
    superseded_by(tile_2_3(Codec::PalRle, &p));
}

/// Content from a frame older than the hold's must not drop the hold: the held
/// tile is the newer picture. Mutation: drop the `frame_seq_is_newer` check in
/// `RepaintHold::supersede` and these fail.
fn not_superseded_by(other: Vec<u8>) {
    let mut core = payload_core();
    // The held repaint is from frame 9; the stale content from frame 8.
    assert!(pass_flags(&core.handle_datagram(&cdf_pass(9, 0, true), 1_000)).is_empty());
    core.handle_datagram(&ghostframe_client_core::frame_one(other), 2_000);
    assert_eq!(core.repaint_hold_stats().superseded, 0);
    // The hold is still there: it releases at its bound.
    let out = core.on_timeout(2_000 + 5_000_000);
    assert_eq!(pass_flags(&out), vec![(0, true)], "{out:?}");
    assert_eq!(core.repaint_hold_stats().timeouts, 1);
}

#[test]
fn an_older_solid_tile_does_not_supersede_a_newer_hold() {
    not_superseded_by(tile_2_3_at(8, Codec::Solid, &[1, 2, 3, 0xFF]));
}

#[test]
fn an_older_palrle_tile_does_not_supersede_a_newer_hold() {
    let mut p = vec![0x01u8, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xFF];
    p.extend(std::iter::repeat_n(0x0Fu8, 64));
    not_superseded_by(tile_2_3_at(8, Codec::PalRle, &p));
}
