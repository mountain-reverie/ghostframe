// SPDX-License-Identifier: AGPL-3.0-or-later
//! `frame_seq` is a full 32-bit serial number (`ghostframe_protocol::seq`): the
//! server's counter wraps `0xFFFF_FFFF -> 0`, and every ordering the bridge
//! makes of frame numbers survives the wrap.

use super::h264_tx::H264Tx;
use super::*;
use tokio::net::UnixStream;

fn pixel_frame() -> FrameSubmission {
    FrameSubmission {
        width: 32,
        height: 32,
        stride: 32 * 4,
        pixels: vec![0; 32 * 32 * 4].into(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: crate::frame_damage::Content::Pixels,
        damage: crate::frame_damage::FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    }
}

impl IoBridge {
    /// Put the process-wide frame counter anywhere in the space.
    fn set_frame_seq_for_test(&mut self, v: u32) {
        self.frame_path.frame_seq = v;
    }
}

#[tokio::test]
async fn the_frame_counter_wraps_at_u32_max_and_uses_bit_31() {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let (_tx, rx) = mpsc::channel(1);
    let mut bridge = IoBridge::new_with_frames_for_test(ours, server, rx);

    for (start, want) in [
        (0xFFFF_FFFDu32, [0xFFFF_FFFE, 0xFFFF_FFFF, 0, 1, 2]),
        // Bit 31 is part of the number, not a flag to be masked off.
        (
            0x7FFF_FFFD,
            [
                0x7FFF_FFFE,
                0x7FFF_FFFF,
                0x8000_0000,
                0x8000_0001,
                0x8000_0002,
            ],
        ),
    ] {
        bridge.set_frame_seq_for_test(start);
        let mut seen = Vec::new();
        for _ in 0..5 {
            bridge.process_frame(pixel_frame());
            seen.push(bridge.frame_path.frame_seq);
        }
        assert_eq!(seen, want, "from {start:#x}");
    }
}

/// Tracker frames sent across the wrap: `first`, then `n` successors.
fn tracked(first: u32, n: usize) -> (H264Tx, Vec<u32>) {
    let mut tx = H264Tx::default();
    let mut seqs = Vec::new();
    let mut s = first;
    for _ in 0..n {
        tx.tracker.on_frame_sent(s, false, 1);
        seqs.push(s);
        s = ghostframe_protocol::seq::next(s);
    }
    (tx, seqs)
}

#[test]
fn the_stall_flag_counts_frames_at_or_after_an_idr_across_the_wrap() {
    // An IDR just before the wrap, then four frames, two of them past it.
    let (mut tx, seqs) = tracked(0xFFFF_FFFE, 5);
    assert_eq!(seqs, [0xFFFF_FFFE, 0xFFFF_FFFF, 0, 1, 2]);
    tx.last_idr_seq = Some(0xFFFF_FFFE);
    assert_eq!(tx.tracker.unresolved(tx.in_flight_floor()), 5);

    // A newer IDR past the wrap supersedes the ones before it.
    tx.last_idr_seq = Some(1);
    assert_eq!(tx.tracker.unresolved(tx.in_flight_floor()), 2);
}

#[test]
fn the_floor_is_the_serially_newer_of_the_idr_and_the_abandon_point() {
    let mut tx = H264Tx::default();
    assert_eq!(
        tx.in_flight_floor(),
        None,
        "nothing set: every frame counts"
    );

    tx.ignore_before = Some(0xFFFF_FFFF);
    assert_eq!(tx.in_flight_floor(), Some(0xFFFF_FFFF));
    // 1 is two frames after 0xFFFF_FFFF, though it is the smaller u32.
    tx.last_idr_seq = Some(1);
    assert_eq!(tx.in_flight_floor(), Some(1));
    tx.last_idr_seq = Some(0xFFFF_FFFE);
    assert_eq!(tx.in_flight_floor(), Some(0xFFFF_FFFF));
}

#[test]
fn a_session_can_start_anywhere_in_the_space() {
    // The counter is process-wide: the first frame of a session is wherever
    // the daemon has got to. With no floor set, all of it is in flight.
    for first in [0x5000_0000u32, 0xFFFF_FFF0, 7] {
        let (tx, seqs) = tracked(first, 10);
        assert_eq!(
            tx.tracker.unresolved(tx.in_flight_floor()),
            10,
            "{first:#x}"
        );
        let (mut tx, _) = (tx, seqs);
        tx.ignore_before = Some(first);
        assert_eq!(tx.tracker.unresolved(tx.in_flight_floor()), 10);
    }
}

#[tokio::test(start_paused = true)]
async fn leaving_h264_mode_keeps_the_serially_newest_abandon_point() {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    let now = std::time::Instant::now();
    assert_eq!(b.h264.ignore_before, None);
    b.abandon_h264_inflight(0xFFFF_FFFF, now);
    assert_eq!(b.h264.ignore_before, Some(0xFFFF_FFFF));
    // A later abandon past the wrap moves the point forward, though 1 is the
    // smaller number...
    b.abandon_h264_inflight(1, now);
    assert_eq!(b.h264.ignore_before, Some(1));
    // ...and an older one never moves it back.
    b.abandon_h264_inflight(0xFFFF_FFFF, now);
    assert_eq!(b.h264.ignore_before, Some(1));
}

/// The server's probe cache and emission queue order frames serially too.
mod cache {
    use crate::transport::reliable_emitter::ReliableTileEmitter;
    use crate::transport::reliable_emitter::cache::CacheEntry;
    use crate::transport::reliable_emitter::h264::{H264Cache, H264Submit};
    use bytes::Bytes;
    use ghostframe_protocol::protocol::fragment_frame;
    use ghostframe_protocol::record::H264_FRAGMENT_HEADER_LEN as FRAME_HEADER_SIZE;
    use std::time::Instant;

    /// `0xFFFF_FFFE, 0xFFFF_FFFF, 0, 1`: two frames either side of the wrap.
    const WINDOW: [u32; 4] = [0xFFFF_FFFE, 0xFFFF_FFFF, 0, 1];

    fn entry(len: usize) -> CacheEntry {
        let now = Instant::now();
        CacheEntry {
            datagram: Bytes::from(vec![0u8; len]),
            queued_at: now,
            first_sent_at: now,
            last_sent_at: now,
            attempts: 0,
            loss_attempts: 0,
            latest_ws: 0,
            probe: None,
        }
    }

    fn cache_over_the_wrap() -> H264Cache {
        let mut c = H264Cache::new();
        for f in WINDOW {
            c.insert(f, 0, false, entry(10));
            c.insert(f, 1, false, entry(10));
        }
        c
    }

    #[test]
    fn an_idr_past_the_wrap_supersedes_only_the_frames_before_it() {
        let mut c = cache_over_the_wrap();
        // Frame 0 is an IDR: 0xFFFF_FFFE and 0xFFFF_FFFF are older, 0 and 1
        // are not, though they are the smaller numbers.
        assert_eq!(c.drop_before(0), 4);
        assert_eq!((c.len(), c.frames(), c.bytes_outstanding()), (4, 2, 40));
        assert!(c.get(0xFFFF_FFFE, 0).is_none() && c.get(0xFFFF_FFFF, 1).is_none());
        assert!(c.get(0, 0).is_some() && c.get(1, 1).is_some());
        assert_eq!(c.drop_before(0), 0, "idempotent");
    }

    #[test]
    fn dropping_from_a_frame_across_the_wrap_forgets_the_later_ones() {
        let mut c = cache_over_the_wrap();
        // A frame found undecodable at 0xFFFF_FFFF: it and 0 and 1 go.
        assert_eq!(c.drop_from(0xFFFF_FFFF), 6);
        assert_eq!((c.len(), c.frames(), c.bytes_outstanding()), (2, 1, 20));
        assert!(c.get(0xFFFF_FFFE, 0).is_some());
        assert_eq!(c.drop_from(0xFFFF_FFFF), 0);
    }

    #[test]
    fn trimming_keeps_the_newest_frames_across_the_wrap() {
        let mut c = cache_over_the_wrap();
        // The two newest are 0 and 1, not the two largest numbers.
        assert_eq!(c.trim_to(2), 4);
        assert_eq!((c.len(), c.frames(), c.bytes_outstanding()), (4, 2, 40));
        assert!(c.get(0, 0).is_some() && c.get(1, 0).is_some());
        assert!(c.get(0xFFFF_FFFE, 0).is_none() && c.get(0xFFFF_FFFF, 0).is_none());
    }

    #[test]
    fn an_idr_past_the_wrap_purges_the_queue_of_the_frames_before_it() {
        const FRAG: usize = 100;
        let t = Instant::now();
        let mut e = ReliableTileEmitter::new(t);
        for f in WINDOW {
            let dgs = fragment_frame(f, false, &[0u8; FRAG], FRAG).unwrap();
            assert_eq!(dgs.len(), 1);
            e.submit_h264_fragment(
                H264Submit {
                    frame_seq: f,
                    frag_idx: 0,
                    is_idr: false,
                    bytes: Bytes::from(dgs.into_iter().next().unwrap()),
                    queued_at: t,
                    probe: None,
                },
                t,
            );
        }
        let per = FRAME_HEADER_SIZE + FRAG;
        assert_eq!(e.queued_h264_bytes(), 4 * per, "premise: all four queued");

        let removed = e.supersede_h264_before(0);
        assert_eq!(removed.len(), 2, "the two frames before the wrap");
        assert_eq!(e.queued_h264_bytes(), 2 * per, "frames 0 and 1 stay");
        assert_eq!(e.h264.frames(), 2);
        assert!(e.h264.get(0, 0).is_some() && e.h264.get(1, 0).is_some());
    }
}
