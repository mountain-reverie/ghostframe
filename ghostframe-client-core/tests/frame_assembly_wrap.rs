// SPDX-License-Identifier: MIT OR Apache-2.0
//! `frame_seq` is a closed 31-bit space (`ghostframe_protocol::seq`): the
//! H.264 reassembly path must order frame numbers across the wrap
//! `0x7FFF_FFFF -> 0`, and must accept a session whose first number is
//! anywhere in the space (the server's counter is process-wide).

use ghostframe_client_core::{ClientConfig, ClientCore, Event};
use ghostframe_protocol::protocol::{FrameRefInfo, fragment_frame_ref};
use ghostframe_protocol::seq;

fn test_core() -> ClientCore {
    let mut core = ClientCore::new(
        ClientConfig {
            indices_raw_enabled: true,
            supports_h264: true,
            ..Default::default()
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}
    core
}

/// Feed one single-fragment frame; return the `frame_seq` of every
/// `NeedsH264` it produced.
fn feed(core: &mut ClientCore, frame_seq: u32, idr: bool, prev: u32) -> Vec<u32> {
    let info = if idr {
        FrameRefInfo::IDR
    } else {
        FrameRefInfo::predicted(prev)
    };
    let dgs = fragment_frame_ref(frame_seq, 0, info, &[0xAB; 40], 1200).unwrap();
    assert_eq!(dgs.len(), 1, "single fragment");
    core.handle_datagram(&ghostframe_client_core::frame_one(&dgs[0]), 0)
        .into_iter()
        .filter_map(|e| match e {
            Event::NeedsH264 { frame_seq, .. } => Some(frame_seq),
            _ => None,
        })
        .collect()
}

/// An IDR then a chain of P frames, each naming its predecessor, starting at
/// `start` and crossing whatever wrap lies in `count` frames. Returns the
/// delivered frame numbers in order.
fn run_chain(start: u32, count: usize) -> (Vec<u32>, Vec<u32>) {
    let mut core = test_core();
    let mut fed = Vec::new();
    let mut delivered = Vec::new();
    let mut s = start;
    let mut prev = start;
    for i in 0..count {
        fed.push(s);
        delivered.extend(feed(&mut core, s, i == 0, prev));
        prev = s;
        s = seq::next(s);
    }
    (fed, delivered)
}

#[test]
fn every_frame_across_the_31_bit_wrap_is_delivered_in_order() {
    // 0x7FFF_FFFD, 0x7FFF_FFFE, 0x7FFF_FFFF, 0, 1, 2
    let (fed, delivered) = run_chain(0x7FFF_FFFD, 6);
    assert_eq!(fed, [0x7FFF_FFFD, 0x7FFF_FFFE, 0x7FFF_FFFF, 0, 1, 2]);
    // Delivered is a property of the stream, not a count: every frame fed,
    // none dropped as stale, none repeated, in the order sent.
    assert_eq!(delivered, fed);
}

#[test]
fn a_session_may_start_anywhere_in_the_space() {
    // Above 2^30: measured serially against an initial 0 it reads as older
    // and the first 2^30 frames would all be dropped.
    for start in [0x5000_0000u32, 0x4000_0000, 0x7FFF_FFF0, 1] {
        let (fed, delivered) = run_chain(start, 20);
        assert_eq!(delivered, fed, "start {start:#x}");
    }
}

#[test]
fn a_late_fragment_of_an_idr_before_the_wrap_is_stale_once_its_exemption_ends() {
    let mut core = test_core();
    // An IDR before the wrap with only its first fragment held.
    let a = fragment_frame_ref(0x7FFF_FFFE, 0, FrameRefInfo::IDR, &[1u8; 20], 10).unwrap();
    assert_eq!(a.len(), 2);
    assert!(
        core.handle_datagram(&ghostframe_client_core::frame_one(&a[0]), 0)
            .is_empty()
    );
    // The stream moves past the wrap (first fragments only, so the gate has
    // fed nothing and the "already fed" check cannot be what drops A later).
    for s in [0x7FFF_FFFF, 0, 1, 2, 3] {
        let p = fragment_frame_ref(s, 0, FrameRefInfo::predicted(0), &[2u8; 20], 10).unwrap();
        assert!(
            core.handle_datagram(&ghostframe_client_core::frame_one(&p[0]), 0)
                .is_empty()
        );
    }
    // A's second fragment arrives after the IDR exemption: more than 2
    // frames behind the newest, it is dropped and must not complete A.
    let late = 10_000_000;
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&a[1]), late);
    assert!(evs.is_empty(), "stale across the wrap: {evs:?}");
}

#[test]
fn a_copy_of_a_frame_already_fed_is_not_decoded_again_after_the_wrap() {
    let mut core = test_core();
    assert_eq!(feed(&mut core, 0x7FFF_FFFF, true, 0), [0x7FFF_FFFF]);
    assert_eq!(feed(&mut core, 0, false, 0x7FFF_FFFF), [0]);
    // The retransmission that crossed its acknowledgement, and the one
    // before it: both are at or before the newest fed.
    assert!(feed(&mut core, 0, false, 0x7FFF_FFFF).is_empty());
    assert!(feed(&mut core, 0x7FFF_FFFF, false, 0x7FFF_FFFE).is_empty());
    // And the stream goes on.
    assert_eq!(feed(&mut core, 1, false, 0), [1]);
}

#[test]
fn the_newest_idr_across_the_wrap_keeps_its_exemption() {
    let mut core = test_core();
    let idr = |seq: u32| fragment_frame_ref(seq, 0, FrameRefInfo::IDR, &[5u8; 20], 10).unwrap();
    let (a, b) = (idr(0x7FFF_FFFF), idr(1));
    assert!(a.len() == 2 && b.len() == 2);
    // Two IDRs, each with only its first fragment, on either side of the wrap.
    for dg in [&a[0], &b[0]] {
        assert!(
            core.handle_datagram(&ghostframe_client_core::frame_one(dg), 0)
                .is_empty()
        );
    }
    // The stream moves on past B's eviction window.
    let mut prev = 1;
    for s in 2..=6u32 {
        let _ = feed(&mut core, s, false, prev);
        prev = s;
    }
    // B is the newest IDR (it is past the wrap, though the smaller number):
    // its late fragment is still taken, and completes it.
    let evs = core.handle_datagram(&ghostframe_client_core::frame_one(&b[1]), 0);
    assert!(
        matches!(&evs[..], [Event::NeedsH264 { frame_seq: 1, .. }]),
        "the newest IDR must complete: {evs:?}"
    );
}
