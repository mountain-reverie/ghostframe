// SPDX-License-Identifier: MIT OR Apache-2.0
//! A hostile or buggy server must not be able to drive the client into
//! unbounded allocation or out-of-grid work through the reassembly path.
//!
//! Each cap has two tests: one where the hostile input is refused, and one
//! where the largest legitimate input still goes through. The second kind is
//! what stops a cap from being tightened until it rejects real frames.
//! Every hostile test asserts on observable state ([`AssemblyStats`] and the
//! emitted events), so removing the guard it names makes it fail.

use ghostframe_client_core::{
    AssemblyStats, ClientConfig, ClientCore, Event, MAX_FRAME_DIMENSION, MAX_FRAME_FRAGMENTS,
    MAX_H264_ACCESS_UNIT_BYTES, PollOutput,
};
use ghostframe_protocol::protocol::{Codec, fragment_frame};
use ghostframe_protocol::record::{TileRecord, build_frame_dimensions_record};

fn test_core() -> ClientCore {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}
    core
}

/// Fragments of a tile pass at `(x, y)`, `pass`, cut to `mtu_payload`.
fn tile_dgs(frame_seq: u32, x: u16, y: u16, pass: u8, payload: &[u8], _mtu: usize) -> Vec<Vec<u8>> {
    vec![
        TileRecord {
            codec: Codec::Solid,
            repaint: false,
            pass,
            frame_seq,
            tile_x: x,
            tile_y: y,
            generation: 1,
            payload,
        }
        .encode(),
    ]
}

/// Overwrite the `frag_total` field of an already-built datagram, as a
/// hostile server would.
fn forge_frag_total(dg: &mut [u8], frag_total: u16) {
    dg[10..12].copy_from_slice(&frag_total.to_le_bytes());
}

fn forge_frag_idx(dg: &mut [u8], frag_idx: u16) {
    dg[8..10].copy_from_slice(&frag_idx.to_le_bytes());
}

fn stats(core: &ClientCore) -> AssemblyStats {
    core.assembly_stats()
}

// ---------------------------------------------------------------------------
// frag_total
// ---------------------------------------------------------------------------

/// A single Solid tile datagram that is complete on arrival.
fn solid_dg(frame_seq: u32, x: u16, y: u16) -> Vec<u8> {
    tile_dgs(frame_seq, x, y, 0, &[1, 2, 3, 255], 64).remove(0)
}

fn tile_ready_count(evs: &[Event]) -> usize {
    evs.iter()
        .filter(|e| matches!(e, Event::TileReady { .. }))
        .count()
}

#[test]
fn a_truncated_tile_record_is_dropped_and_rejected() {
    // A tile record is one whole record (no payload exceeds MAX_TILE_PAYLOAD),
    // so a header cut short is hostile or from a broken server: nothing to
    // decode, and the server is told the record is unusable.
    let mut core = test_core();
    for cut in [1usize, 2, 5, 13] {
        let mut dg = solid_dg(2, 0, 0);
        dg.truncate(cut);
        let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
        assert!(evs.is_empty(), "a {cut}-byte tile must be dropped: {evs:?}");
    }
    assert_eq!(
        sent(&mut core),
        (true, true),
        "a refused tile: its bundle is ACKed and the record CONTENT_REJECTED"
    );
    // Positive control: the whole record decodes, nothing refused.
    assert_eq!(
        tile_ready_count(
            &core.handle_datagram(&ghostframe_client_core::frame_one(solid_dg(2, 0, 0)), 0)
        ),
        1
    );
    assert_eq!(sent(&mut core), (true, false));
}

#[test]
fn unknown_and_reserved_record_kinds_are_skipped_counted_and_draw_nothing() {
    use ghostframe_client_core::frame_one;
    let mut core = test_core();
    // 0x7E is unassigned; 0x06 (TILE_DELTA), 0x07 (COPY) and 0x08
    // (H264_TILE_MASK) are reserved. None of them draws, none is an error.
    for kind in [0x7Eu8, 0x06, 0x07, 0x08] {
        let evs = core.handle_datagram(&frame_one([kind, 1, 2, 3, 4, 5, 6, 7]), 0);
        assert!(evs.is_empty(), "kind {kind:#x} must draw nothing: {evs:?}");
    }
    assert_eq!(
        core.record_skip_counts(),
        (3, 1, 0),
        "3 reserved, 1 unknown, 0 malformed"
    );
    // Skipped is not refused: the bundles are ACKed, and no CONTENT_REJECTED
    // asks the server to send the record again.
    assert_eq!(
        sent(&mut core),
        (true, false),
        "reserved and unknown kinds are ACKed and never CONTENT_REJECTED"
    );
    // A skipped record does not hide the tile that follows it in the bundle.
    let unknown = vec![0x7Eu8, 9, 9, 9];
    let tile = solid_dg(5, 0, 0);
    let bundle = ghostframe_client_core::frame_plain(900, &[unknown.as_slice(), tile.as_slice()]);
    let evs = core.handle_datagram(&bundle, 0);
    assert_eq!(tile_ready_count(&evs), 1, "the tile after the unknown kind");
    assert_eq!(core.record_skip_counts(), (3, 2, 0));
    assert_eq!(
        sent(&mut core),
        (true, false),
        "no rejection after the tile"
    );
}

#[test]
fn the_largest_cdf53_pass_is_one_datagram_and_completes() {
    // MAX_PASS_PAYLOAD (776 bytes): every plane byte is 0xFF, so each costs the
    // 2-byte escape; pass 0 also carries the 2-byte present_passes prefix.
    let mut core = test_core();
    let mut payload = vec![0x01, 0x00];
    for _ in 0..3 {
        let mut plane = Vec::new();
        for _ in 0..128 {
            plane.extend_from_slice(&[0x7F, 0xFF]);
        }
        payload.extend_from_slice(&(plane.len() as u16).to_le_bytes());
        payload.extend_from_slice(&plane);
    }
    assert_eq!(
        payload.len(),
        ghostframe_protocol::codec::cdf53::MAX_PASS_PAYLOAD
    );
    let dgs = [TileRecord {
        codec: Codec::Cdf53,
        repaint: false,
        pass: 0,
        frame_seq: 1,
        tile_x: 3,
        tile_y: 4,
        generation: 1,
        payload: &payload,
    }
    .encode()];
    assert_eq!(dgs.len(), 1, "it must not need fragmenting");
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 0);
    assert!(
        evs.iter().any(|e| matches!(
            e,
            Event::TileReady {
                tile_x: 3,
                tile_y: 4,
                ..
            }
        )),
        "the largest pass must complete: {evs:?}"
    );
}

/// What the core queued after `handle_datagram` calls: `(acked, rejected)`,
/// whether an ACK datagram went out for the bundles and whether a
/// CONTENT_REJECTED was queued for a record in them.
fn sent(core: &mut ClientCore) -> (bool, bool) {
    core.on_timeout(10_000_000);
    let (mut acked, mut rejected) = (false, false);
    while let Some(out) = core.poll_transmit(10_000_000) {
        match out {
            PollOutput::Datagram(d)
                if d.first() == Some(&ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE) =>
            {
                acked = true
            }
            PollOutput::RepairStatus(_) => rejected = true,
            _ => {}
        }
    }
    (acked, rejected)
}

#[test]
fn accepted_tile_is_not_rejected_but_refused_ones_are() {
    // Positive control first, or "no ACK" below proves nothing.
    let mut core = test_core();
    core.handle_datagram(
        &ghostframe_client_core::frame_one(&tile_dgs(1, 0, 0, 0, &[1u8; 64], 64)[0]),
        0,
    );
    assert_eq!(
        sent(&mut core),
        (true, false),
        "control: an accepted tile is ACKed and not rejected"
    );

    // A truncated record: refused, so the server retransmits the record
    // instead of counting it delivered.
    let mut core = test_core();
    let mut dg = tile_dgs(1, 0, 0, 0, &[1u8; 64], 64).remove(0);
    dg.truncate(9);
    core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
    assert!(sent(&mut core).1, "truncated tile not rejected");

    let mut core = test_core();
    dims_events(&mut core, 640, 480);
    core.handle_datagram(
        &ghostframe_client_core::frame_one(&tile_dgs(1, 30, 0, 0, &[1u8; 64], 64)[0]),
        0,
    );
    assert!(sent(&mut core).1, "off-grid tile not rejected");
}

#[test]
fn h264_frag_total_above_cap_allocates_nothing() {
    let mut core = test_core();
    let mut dg = fragment_frame(7, true, &[1u8; 64], 64).unwrap().remove(0);
    forge_frag_total(&mut dg, u16::MAX);
    core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
    assert_eq!(stats(&core).frame_assemblies, 0);
    forge_frag_total(&mut dg, MAX_FRAME_FRAGMENTS + 1);
    core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
    assert_eq!(stats(&core).frame_assemblies, 0);
}

#[test]
fn h264_frag_total_at_cap_is_accepted() {
    let mut core = test_core();
    let mut dg = fragment_frame(7, true, &[1u8; 64], 64).unwrap().remove(0);
    forge_frag_total(&mut dg, MAX_FRAME_FRAGMENTS);
    core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
    assert_eq!(stats(&core).frame_assemblies, 1);
}

// ---------------------------------------------------------------------------
// H.264 access-unit size
// ---------------------------------------------------------------------------

fn frame_fragment(frame_seq: u32, idx: u16, total: u16, payload_len: usize) -> Vec<u8> {
    let mut dg = fragment_frame(frame_seq, false, &vec![0xAB; payload_len], payload_len)
        .unwrap()
        .remove(0);
    forge_frag_idx(&mut dg, idx);
    forge_frag_total(&mut dg, total);
    dg
}

#[test]
fn h264_access_unit_over_the_byte_cap_is_abandoned() {
    let mut core = test_core();
    // A record is length-prefixed with a u16, so fragments stay below 64 KiB.
    let chunk = 32 * 1024;
    let n = MAX_H264_ACCESS_UNIT_BYTES / chunk + 1;
    let mut evs = Vec::new();
    for i in 0..n {
        evs.extend(core.handle_datagram(
            &ghostframe_client_core::frame_one(frame_fragment(3, i as u16, n as u16, chunk)),
            0,
        ));
    }
    assert!(evs.is_empty(), "oversize access unit must not be delivered");
    assert_eq!(
        stats(&core).frame_assemblies,
        0,
        "and must not stay buffered"
    );
}

#[test]
fn h264_access_unit_exactly_at_the_cap_is_delivered() {
    let mut core = test_core();
    // A record is length-prefixed with a u16, so fragments stay below 64 KiB.
    let chunk = 32 * 1024;
    let n = MAX_H264_ACCESS_UNIT_BYTES / chunk;
    let mut evs = Vec::new();
    for i in 0..n {
        evs.extend(core.handle_datagram(
            &ghostframe_client_core::frame_one(frame_fragment(3, i as u16, n as u16, chunk)),
            0,
        ));
    }
    match &evs[..] {
        [Event::NeedsH264 { payload, .. }] => assert_eq!(payload.len(), MAX_H264_ACCESS_UNIT_BYTES),
        other => panic!("expected one NeedsH264, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// FrameDimensions
// ---------------------------------------------------------------------------

fn dims_events(core: &mut ClientCore, w: u32, h: u32) -> Vec<(u32, u32)> {
    core.handle_datagram(
        &ghostframe_client_core::frame_one(build_frame_dimensions_record(1, w, h)),
        0,
    )
    .into_iter()
    .filter_map(|e| match e {
        Event::FrameDimensions { width, height } => Some((width, height)),
        _ => None,
    })
    .collect()
}

#[test]
fn oversize_or_zero_dimensions_are_dropped() {
    for (w, h) in [
        (u32::MAX, u32::MAX),
        (MAX_FRAME_DIMENSION + 1, 1080),
        (1920, MAX_FRAME_DIMENSION + 1),
        (0, 1080),
        (1920, 0),
    ] {
        let mut core = test_core();
        assert!(dims_events(&mut core, w, h).is_empty(), "{w}x{h} must drop");
    }
}

#[test]
fn legitimate_dimensions_pass_including_the_limit() {
    for (w, h) in [
        (1920, 1080),
        (3840, 2160),
        (7680, 2160), // dual 4K side by side
        (3840, 4320), // dual 4K stacked
        (MAX_FRAME_DIMENSION, MAX_FRAME_DIMENSION),
        (1, 1),
    ] {
        let mut core = test_core();
        assert_eq!(dims_events(&mut core, w, h), vec![(w, h)], "{w}x{h}");
    }
}

#[test]
fn a_dropped_dimensions_message_does_not_change_the_grid() {
    let mut core = test_core();
    assert_eq!(dims_events(&mut core, 640, 480).len(), 1);
    assert!(dims_events(&mut core, u32::MAX, u32::MAX).is_empty());
    // Grid is still 20x15: a tile at x=30 is refused.
    assert!(
        core.handle_datagram(&ghostframe_client_core::frame_one(solid_dg(2, 30, 0)), 0)
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Tile coordinates against the grid
// ---------------------------------------------------------------------------

#[test]
fn tiles_outside_the_grid_are_refused_and_edge_tiles_are_not() {
    let mut core = test_core();
    // 650x490 -> ceil(650/32)=21 columns, ceil(490/32)=16 rows.
    assert_eq!(dims_events(&mut core, 650, 490).len(), 1);

    for (x, y) in [(21u16, 0u16), (0, 16), (200, 200), (253, 253)] {
        let evs = core.handle_datagram(&ghostframe_client_core::frame_one(solid_dg(2, x, y)), 0);
        assert_eq!(tile_ready_count(&evs), 0, "({x},{y}) is off the grid");
    }
    // The last row/column are partial tiles but legitimate.
    for (x, y) in [(20u16, 15u16), (0, 0), (20, 0), (0, 15)] {
        let evs = core.handle_datagram(&ghostframe_client_core::frame_one(solid_dg(2, x, y)), 0);
        assert_eq!(tile_ready_count(&evs), 1, "({x},{y}) is on the grid");
    }
}

#[test]
fn before_any_dimensions_tiles_are_not_refused() {
    // The dimensions datagram is unreliable; tiles that beat it must not be
    // treated as hostile.
    let mut core = test_core();
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(solid_dg(2, 100, 60)), 0);
    assert_eq!(tile_ready_count(&evs), 1);
}

// ---------------------------------------------------------------------------
// A PalRle index past the palette's count is a decode error
// ---------------------------------------------------------------------------

/// A one-datagram PalRle tile pass at `(x, y)`.
fn pal_rle_dg(frame_seq: u32, x: u16, y: u16, payload: &[u8]) -> Vec<u8> {
    vec![
        TileRecord {
            codec: Codec::PalRle,
            repaint: false,
            pass: 0,
            frame_seq,
            tile_x: x,
            tile_y: y,
            generation: 1,
            payload,
        }
        .encode(),
    ]
    .remove(0)
}

/// Bundled payload: palette 0 with `count` red entries, then `rle`.
fn bundled_pal_rle(count: u8, rle: &[u8]) -> Vec<u8> {
    let mut p = vec![0x01u8, 0x00, count];
    for _ in 0..count {
        p.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
    }
    p.extend_from_slice(rle);
    p
}

fn decode_errors(evs: &[Event]) -> Vec<(u16, u16, ghostframe_client_core::DecodeErrorCode)> {
    evs.iter()
        .filter_map(|e| match e {
            Event::DecodeError {
                tile_x,
                tile_y,
                code,
                ..
            } => Some((*tile_x, *tile_y, *code)),
            _ => None,
        })
        .collect()
}

/// Tiles handed to the consumer: pixels (`Decoded` delivery, the default) or a
/// validated payload (`Payload` delivery).
fn tile_payload_count(evs: &[Event]) -> usize {
    evs.iter()
        .filter(|e| matches!(e, Event::TilePayload { .. } | Event::TileReady { .. }))
        .count()
}

/// Event kinds only: a failed assertion must not print 4 KiB tile bodies.
fn kinds(evs: &[Event]) -> Vec<String> {
    evs.iter()
        .map(|e| format!("{e:?}").chars().take(60).collect())
        .collect()
}

#[test]
fn a_pal_rle_index_past_the_palette_count_is_reported_and_not_delivered() {
    let mut core = test_core();
    // Positive control: the same tile with every index in range is delivered
    // and not reported, so the assertions below can fail.
    let ok_rle = vec![0x0Fu8; 64]; // index 0, 64 runs of 16
    let evs = core.handle_datagram(
        &ghostframe_client_core::frame_one(pal_rle_dg(1, 1, 1, &bundled_pal_rle(1, &ok_rle))),
        0,
    );
    assert_eq!(tile_payload_count(&evs), 1, "control: {:?}", kinds(&evs));
    assert!(decode_errors(&evs).is_empty(), "control: {:?}", kinds(&evs));
    while core.poll_transmit(0).is_some() {}

    // Hostile: palette of 1, one run of index 5 (0x5F) in an otherwise valid tile.
    let mut rle = ok_rle.clone();
    rle[3] = 0x5F;
    let evs = core.handle_datagram(
        &ghostframe_client_core::frame_one(pal_rle_dg(2, 3, 2, &bundled_pal_rle(1, &rle))),
        0,
    );
    assert_eq!(
        decode_errors(&evs),
        vec![(3, 2, ghostframe_client_core::DecodeErrorCode::IndexOob)],
        "{:?}",
        kinds(&evs)
    );
    assert_eq!(tile_payload_count(&evs), 0, "{:?}", kinds(&evs));

    // The server is told, on the feedback stream: [0x02, 6, 0, codec, x u16, y u16, code].
    let mut streams = Vec::new();
    while let Some(out) = core.poll_transmit(0) {
        if let PollOutput::Stream(m) = out {
            streams.push(m);
        }
    }
    assert_eq!(
        streams,
        vec![vec![0x02, 6, 0, Codec::PalRle as u8, 3, 0, 2, 0, 5]],
        "one DECODE_ERROR(IndexOob) for tile (3,2)"
    );
}

#[test]
fn a_rejected_bundled_pal_rle_tile_leaves_its_palette_unpopulated() {
    // The point: a rejected bundled payload's upsert is not applied, so
    // a later thin tile against that palette is ThinUncachedPalette (the case
    // the server recovers from by re-bundling), not decoded against colours
    // the server never successfully delivered.
    //
    // `Payload` delivery (the browser's): `PaletteUpdated` is only emitted
    // there; `Decoded` delivery folds the palette into the decoder.
    let mut core = ClientCore::new(
        ClientConfig {
            tile_delivery: ghostframe_client_core::TileDelivery::Payload,
            ..Default::default()
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}
    let mut bad = vec![0x01u8, 0x07, 0x03]; // bundled, palette 7, count 3
    for _ in 0..3 {
        bad.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
    }
    let mut rle = vec![0x0Fu8; 64];
    rle[0] = 0x4F; // index 4 >= count 3
    bad.extend_from_slice(&rle);

    let evs = core.handle_datagram(
        &ghostframe_client_core::frame_one(pal_rle_dg(1, 0, 0, &bad)),
        0,
    );
    assert_eq!(
        decode_errors(&evs),
        vec![(0, 0, ghostframe_client_core::DecodeErrorCode::IndexOob)],
        "{:?}",
        kinds(&evs)
    );
    assert!(
        !evs.iter()
            .any(|e| matches!(e, Event::PaletteUpdated { .. })),
        "a rejected tile must not publish its palette: {:?}",
        kinds(&evs)
    );

    // A thin tile against palette 7 now has nothing cached.
    let mut thin = vec![0x00u8, 0x07];
    thin.extend(std::iter::repeat_n(0x0Fu8, 64));
    let evs = core.handle_datagram(
        &ghostframe_client_core::frame_one(pal_rle_dg(2, 1, 0, &thin)),
        10_000_000,
    );
    assert_eq!(
        decode_errors(&evs),
        vec![(
            1,
            0,
            ghostframe_client_core::DecodeErrorCode::ThinUncachedPalette
        )],
        "{:?}",
        kinds(&evs)
    );

    // Control: the same palette delivered with in-range indices IS published,
    // so "no PaletteUpdated" above is not just "never published".
    let mut good = bad.clone();
    good[3 + 12] = 0x2F; // first RLE byte: index 2 < count 3
    let evs = core.handle_datagram(
        &ghostframe_client_core::frame_one(pal_rle_dg(3, 2, 0, &good)),
        20_000_000,
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, Event::PaletteUpdated { palette_id: 7, .. })),
        "control: {:?}",
        kinds(&evs)
    );
}
