// SPDX-License-Identifier: MIT OR Apache-2.0
//! FRAME_INFO is best-effort metadata: it names a frame's capture time, and a
//! client that never gets it loses only that. Every test feeds the real
//! `handle_datagram` ingest.

use ghostframe_client_core::{
    ClientConfig, ClientCore, Event, H264Outcome, frame_one, frame_plain,
};
use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::protocol::{FrameRefInfo, fragment_frame_ref};
use ghostframe_protocol::record::{TileRecord, build_frame_dimensions_record};

fn core() -> ClientCore {
    let mut c = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    while c.poll_transmit(0).is_some() {}
    c
}

fn info_record(frame_seq: u32, capture_us: Option<u32>) -> Vec<u8> {
    let mut v = Vec::new();
    FrameInfo {
        frame_seq,
        capture_us,
        ..FrameInfo::default()
    }
    .encode(&mut v);
    v
}

/// `(frame_seq, timestamp_us)` of every `NeedsH264` in `events`.
fn needs(events: &[Event]) -> Vec<(u32, u32)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::NeedsH264 {
                frame_seq,
                timestamp_us,
                ..
            } => Some((*frame_seq, *timestamp_us)),
            _ => None,
        })
        .collect()
}

fn idr(seq: u32, payload: usize) -> Vec<Vec<u8>> {
    fragment_frame_ref(seq, FrameRefInfo::IDR, &vec![7u8; payload], 200).unwrap()
}

#[test]
fn the_capture_time_rides_to_the_decoder() {
    let mut c = core();
    let dg = &idr(5, 100)[0];
    // Same bundle as the fragment, as the server sends it.
    let bundle = frame_plain(1, &[&info_record(5, Some(123_456)), dg]);
    assert_eq!(needs(&c.handle_datagram(&bundle, 0)), [(5, 123_456)]);
}

#[test]
fn a_frame_info_after_the_first_fragment_still_reaches_the_frame() {
    let mut c = core();
    let frags = idr(6, 450);
    assert!(frags.len() >= 3, "premise: a multi-fragment frame");
    assert!(needs(&c.handle_datagram(&frame_one(&frags[0]), 0)).is_empty());
    c.handle_datagram(&frame_one(info_record(6, Some(777))), 10);
    let mut got = Vec::new();
    for f in &frags[1..] {
        got.extend(needs(&c.handle_datagram(&frame_one(f), 20)));
    }
    assert_eq!(got, [(6, 777)]);
}

#[test]
fn lost_frame_info_loses_only_metadata() {
    let mut c = core();
    // H.264: assembles, presents (the decoder's answer is acknowledged), and
    // the presentation timestamp falls back to frame_seq.
    let ev = c.handle_datagram(&frame_one(&idr(9, 100)[0]), 0);
    assert_eq!(needs(&ev), [(9, 9)]);
    c.h264_result(9, H264Outcome::Decoded, 1_000);
    // Tiles: a frame with no FRAME_INFO still draws.
    c.handle_datagram(&frame_one(build_frame_dimensions_record(10, 64, 64)), 0);
    let tile = TileRecord {
        codec: ghostframe_protocol::protocol::Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: 10,
        tile_x: 0,
        tile_y: 0,
        generation: 1,
        payload: &[1, 2, 3, 255],
    };
    let ev = c.handle_datagram(&frame_one(tile.encode()), 0);
    assert!(
        ev.iter()
            .any(|e| matches!(e, Event::TileReady { frame_seq: 10, .. })),
        "{ev:?}"
    );
}

#[test]
fn a_frame_info_without_a_capture_time_falls_back_to_frame_seq() {
    let mut c = core();
    let bundle = frame_plain(1, &[&info_record(11, None), &idr(11, 100)[0]]);
    assert_eq!(needs(&c.handle_datagram(&bundle, 0)), [(11, 11)]);
}

#[test]
fn a_malformed_frame_info_is_dropped_and_the_frame_still_assembles() {
    let mut c = core();
    // capture_us claims 4 bytes, carries 1.
    let mut bad = info_record(12, None);
    bad.extend_from_slice(&[0x01, 4, 9]);
    let bundle = frame_plain(1, &[&bad, &idr(12, 100)[0]]);
    assert_eq!(needs(&c.handle_datagram(&bundle, 0)), [(12, 12)]);
}

#[test]
fn a_wrapping_capture_clock_does_not_disturb_the_gate() {
    // capture_us is a u32 of microseconds and wraps every ~71.6 min: a frame
    // whose capture time is smaller than its predecessor's is still decoded
    // in frame_seq order.
    let mut c = core();
    let mut got = Vec::new();
    let caps = [u32::MAX - 5_000, 3_000];
    let seqs = [20u32, 21];
    for (i, (&s, &cap)) in seqs.iter().zip(&caps).enumerate() {
        let info = if i == 0 {
            FrameRefInfo::IDR
        } else {
            FrameRefInfo::predicted(seqs[i - 1])
        };
        let dg = &fragment_frame_ref(s, info, &[3u8; 100], 1200).unwrap()[0];
        let b = frame_plain(i as u32, &[&info_record(s, Some(cap)), dg]);
        got.extend(needs(&c.handle_datagram(&b, 10_000 * i as u64)));
    }
    assert_eq!(got, [(20, u32::MAX - 5_000), (21, 3_000)]);
}

#[test]
fn held_capture_times_are_bounded() {
    // FRAME_INFO of tile frames is never consumed; a flood of them must push
    // the oldest out rather than grow, and the frame whose entry went falls
    // back to frame_seq (metadata lost, nothing else).
    let mut c = core();
    c.handle_datagram(&frame_one(info_record(50, Some(999))), 0);
    for s in 100..132u32 {
        c.handle_datagram(&frame_one(info_record(s, Some(s + 1_000_000))), 0);
    }
    assert_eq!(
        needs(&c.handle_datagram(&frame_one(&idr(50, 100)[0]), 0)),
        [(50, 50)]
    );
    // The newest are still there (a capture time that is not the frame number).
    assert_eq!(
        needs(&c.handle_datagram(
            &frame_one(
                &fragment_frame_ref(131, FrameRefInfo::predicted(50), &[1; 10], 1200).unwrap()[0]
            ),
            1
        )),
        [(131, 1_000_131)]
    );
}
