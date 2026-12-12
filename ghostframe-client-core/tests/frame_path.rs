// SPDX-License-Identifier: MIT OR Apache-2.0
//! Integration tests for the H.264 full-frame reassembly path
//! (`frame_assembly.rs`, wired into `ClientCore::handle_datagram`'s
//! non-tile-datagram branch).

use ghostframe_client_core::{ClientConfig, ClientCore, Event};
use ghostframe_protocol::protocol::{
    FRAME_FLAG_IDR, FRAME_FLAG_NO_REF, FrameRefInfo, fragment_frame, fragment_frame_ref,
};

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

#[test]
fn h264_frame_reassembles_to_needs_h264() {
    let mut core = test_core();
    let payload: Vec<u8> = (0..3000u32).map(|i| (i % 256) as u8).collect();
    let dgs = fragment_frame(9, true, &payload, 1200).unwrap();
    assert!(dgs.len() > 1, "payload should span multiple fragments");

    // Deliver out of order except the last one.
    let mut evs = Vec::new();
    for dg in &dgs[1..] {
        evs.extend(core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0));
    }
    assert!(evs.is_empty(), "assembly incomplete without fragment 0");
    evs.extend(core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 0));

    match &evs[..] {
        [
            Event::NeedsH264 {
                frame_seq: 9,
                // No FRAME_INFO arrived: the frame number stands in.
                timestamp_us: 9,
                is_keyframe: true,
                ref_frame_seq: 0,
                flags,
                slots: 0,
                reset_decoder: true,
                payload: p,
            },
        ] => {
            assert_eq!(*flags, FRAME_FLAG_IDR | FRAME_FLAG_NO_REF);
            assert_eq!(p, &payload);
        }
        other => panic!("unexpected events: {other:?}"),
    }
}

#[test]
fn a_malformed_fragment_index_is_dropped_not_counted() {
    let mut core = test_core();
    // Frame datagrams need only the 22-byte FrameHeader (the 24-byte floor is
    // for tiles); these fragments are 22B + 12B payload each.
    let payload: Vec<u8> = (0..24u8).collect();
    let dgs = fragment_frame(3, false, &payload, 12).unwrap();
    assert_eq!(dgs.len(), 2); // 24 bytes / 12-byte fragments -> 2 frags

    // Synthesize a fragment with frag_idx >= frag_total for this frame: reuse
    // the header bytes but bump frag_idx up to frag_total.
    let mut bad = dgs[0].clone();
    bad[8] = 0x02;
    bad[9] = 0x00; // frag_idx = 2 == frag_total (2) -> malformed, must be skipped
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&bad), 0);
    assert!(
        evs.is_empty(),
        "a malformed fragment must not be counted or emit events"
    );

    // Now deliver both real fragments; frame should still complete cleanly.
    let mut evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 0);
    evs.extend(core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[1]), 0));
    match &evs[..] {
        [
            Event::NeedsH264 {
                frame_seq: 3,
                payload: p,
                ..
            },
        ] => {
            assert_eq!(p, &payload);
        }
        other => panic!("unexpected events: {other:?}"),
    }
}

#[test]
fn h264_stale_frame_dropped_after_eviction_window() {
    let mut core = test_core();
    // Frame 1: incomplete (only fragment 0 of 2). 20-byte payload / 10-byte
    // fragments -> each datagram is 22 + 10 = 32 bytes.
    let payload1: Vec<u8> = (0..20u8).collect();
    let f1 = fragment_frame(1, false, &payload1, 10).unwrap();
    assert_eq!(f1.len(), 2);
    assert!(
        core.handle_datagram(&ghostframe_client_core::frame_one(&f1[0]), 0)
            .is_empty()
    );

    // Frames 2, 3, 4 (single-fragment each) advance latest_full_frame_seq.
    for seq in 2..=4u32 {
        let d = fragment_frame(seq, false, &[9u8; 10], 100).unwrap();
        assert_eq!(d.len(), 1);
        let _ = core.handle_datagram(&ghostframe_client_core::frame_one(&d[0]), 0);
    }

    // Frame 1's remaining fragment now arrives late; frame is stale
    // (1 < latest(4) - 2 = 2), dropped before insertion, so no event.
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&f1[1]), 0);
    assert!(
        evs.is_empty(),
        "stale frame-1 fragment must be dropped: {evs:?}"
    );
}

#[test]
fn h264_malformed_datagram_does_not_panic() {
    let mut core = test_core();
    // frag_total = 0 in an otherwise well-formed, minimum-length
    // FrameHeader (top bit of byte 0 clear -> not a tile datagram; all
    // zero -> frag_idx = 0, frag_total = 0) must be dropped, not panic on
    // `vec![None; 0]` indexing.
    let zero_total = vec![0u8; 24];
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&zero_total), 0);
    assert!(evs.is_empty());
}

#[test]
fn h264_v2_reference_info_reaches_the_event() {
    let mut core = test_core();
    let payload: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
    let info = FrameRefInfo {
        flags: 0x04 | 0x08, // mark_lt | target_is_lt
        // mark slot 1, target slot 0: the IDR (41) holds slot 0.
        slots: 0b0001,
        ref_frame_seq: 41,
    };
    // The reference (frame 41) was delivered: a P frame whose reference never
    // was is held back (`ref_break.rs`).
    for dg in fragment_frame(41, true, &[1u8; 10], 1000).unwrap() {
        core.handle_datagram(&ghostframe_client_core::frame_one(&dg), 0);
    }
    let dgs = fragment_frame_ref(42, info, &payload, 1000).unwrap();
    assert_eq!(dgs.len(), 3);
    let mut evs = Vec::new();
    for dg in &dgs {
        evs.extend(core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0));
    }
    match &evs[..] {
        [
            Event::NeedsH264 {
                frame_seq: 42,
                is_keyframe: false,
                ref_frame_seq: 41,
                flags: 0x0C,
                slots: 0b0001,
                reset_decoder: false,
                payload: p,
                ..
            },
        ] => assert_eq!(p, &payload),
        other => panic!("unexpected events: {other:?}"),
    }
}

#[test]
fn h264_final_fragment_with_zero_or_one_payload_bytes_completes_the_frame() {
    // An access unit whose length is a multiple of the fragment size + 0 or 1
    // leaves a last fragment of 22 or 23 wire bytes, below the 24-byte tile
    // floor. It must still complete the frame.
    for tail in [0usize, 1] {
        let mut core = test_core();
        let payload: Vec<u8> = (0..(100 + tail) as u32).map(|i| i as u8).collect();
        let dgs = fragment_frame(11, false, &payload, 100).unwrap();
        assert_eq!(dgs.len(), if tail == 0 { 1 } else { 2 });
        if tail == 1 {
            assert_eq!(
                dgs[1].len(),
                ghostframe_protocol::record::H264_FRAGMENT_HEADER_LEN + 1
            );
            assert!(dgs[1].len() < 24, "premise: below the tile floor");
        }
        let mut evs = Vec::new();
        for dg in &dgs {
            evs.extend(core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0));
        }
        match &evs[..] {
            [
                Event::NeedsH264 {
                    frame_seq: 11,
                    payload: p,
                    ..
                },
            ] => assert_eq!(p, &payload),
            other => panic!("tail {tail}: unexpected events: {other:?}"),
        }
    }
}

#[test]
fn h264_empty_access_unit_single_fragment_is_delivered() {
    // fragment_frame of an empty payload yields one 22-byte datagram.
    let mut core = test_core();
    let dgs = fragment_frame(12, true, &[], 100).unwrap();
    assert_eq!(
        dgs[0].len(),
        ghostframe_protocol::record::H264_FRAGMENT_HEADER_LEN
    );
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 0);
    assert!(
        matches!(&evs[..], [Event::NeedsH264 { frame_seq: 12, payload, .. }] if payload.is_empty()),
        "{evs:?}"
    );
}
