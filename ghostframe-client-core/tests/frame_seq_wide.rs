// SPDX-License-Identifier: MIT OR Apache-2.0
//! `frame_seq` is a full 32-bit serial number and "no reference" is a flag
//! (`FRAME_FLAG_NO_REF`), not a value: every test here goes through the real
//! `handle_datagram` ingest, not a helper.

use ghostframe_client_core::{ClientConfig, ClientCore, Event, H264Outcome, PollOutput};
use ghostframe_protocol::protocol::{
    FRAME_FLAG_NO_REF, FrameAck, FrameRefInfo, fragment_frame_ref,
};
use ghostframe_protocol::record::{Record, parse_record};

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

/// Deliver a one-fragment frame; the `frame_seq` of each `NeedsH264` it gave.
fn send(c: &mut ClientCore, seq: u32, info: FrameRefInfo, now_us: u64) -> Vec<u32> {
    let mut out = Vec::new();
    for dg in fragment_frame_ref(seq, info, &[seq as u8; 300], 1200).unwrap() {
        for e in c.handle_datagram(&ghostframe_client_core::frame_one(&dg), now_us) {
            if let Event::NeedsH264 { frame_seq, .. } = e {
                out.push(frame_seq);
            }
        }
    }
    out
}

fn acks(c: &mut ClientCore) -> Vec<FrameAck> {
    let mut out = Vec::new();
    while let Some(o) = c.poll_transmit(0) {
        if let PollOutput::Datagram(d) = o
            && d[0] == ghostframe_protocol::protocol::FRAME_ACK_ENVELOPE
        {
            out.push(FrameAck::decode(&d).unwrap());
        }
    }
    out
}

#[test]
fn frame_seq_wraps_through_u32_max() {
    let mut c = core();
    let seqs = [0xFFFF_FFFEu32, 0xFFFF_FFFF, 0, 1];
    for (i, &s) in seqs.iter().enumerate() {
        let info = if i == 0 {
            FrameRefInfo::IDR
        } else {
            FrameRefInfo::predicted(seqs[i - 1])
        };
        let t = 10_000 * i as u64;
        assert_eq!(send(&mut c, s, info, t), [s], "frame {s:#x} assembled");
        c.h264_result(s, H264Outcome::Decoded, t);
    }
    c.on_timeout(100_000);
    let a = acks(&mut c);
    let last = a.last().expect("a frame ack went out");
    assert_eq!(last.newest_seq, 1, "the newest is 1, after the wrap");
    for s in seqs {
        assert!(last.is_decoded(s), "{s:#x} in the ack's mask: {last:?}");
    }
    assert_eq!(last.decoded_mask, 0b1111, "bits 0..3 = 1, 0, MAX, MAX-1");
    assert_eq!(last.refused_mask, 0);
}

#[test]
fn no_ref_flag_means_no_reference() {
    // Note: keyframes return early in the gate, so the IDR half below holds
    // with or without NO_REF; the P frame at seq 11 is the real NO_REF check.
    // The wire: an IDR carries the flag and a zero reference.
    let dgs = fragment_frame_ref(7, FrameRefInfo::IDR, &[1u8; 10], 1200).unwrap();
    let Ok(Record::H264Fragment(f)) = parse_record(&dgs[0]) else {
        panic!("not a fragment");
    };
    assert_ne!(f.flags & FRAME_FLAG_NO_REF, 0, "an IDR names no reference");
    assert_eq!(f.ref_frame_seq, 0);

    let mut c = core();
    // An IDR with NO_REF and ref_frame_seq 0 decodes without the reference
    // gate, though 0 is a valid frame number nobody fed.
    assert_eq!(
        send(&mut c, 0xFFFF_FFFF, FrameRefInfo::IDR, 0),
        [0xFFFF_FFFF]
    );
    c.h264_result(0xFFFF_FFFF, H264Outcome::Decoded, 0);
    // 0xFFFF_FFFF is a real reference here, not "none": a P frame naming it
    // is fed while it is the newest reference...
    assert_eq!(
        send(&mut c, 0, FrameRefInfo::predicted(0xFFFF_FFFF), 10_000),
        [0]
    );
    c.h264_result(0, H264Outcome::Decoded, 10_000);
    // ...and refused once it is not (old code read it as "no reference" and
    // fed it).
    assert!(
        send(&mut c, 1, FrameRefInfo::predicted(0xFFFF_FFFF), 20_000).is_empty(),
        "a real reference that is not the newest is checked"
    );

    // A P frame that says NO_REF is fed without a check, whatever its
    // ref_frame_seq bytes hold (ignored).
    let mut c = core();
    assert_eq!(send(&mut c, 10, FrameRefInfo::IDR, 0), [10]);
    c.h264_result(10, H264Outcome::Decoded, 0);
    let unknown = FrameRefInfo {
        flags: FRAME_FLAG_NO_REF,
        slots: 0,
        ref_frame_seq: 0,
    };
    assert_eq!(send(&mut c, 11, unknown, 10_000), [11]);
    c.h264_result(11, H264Outcome::Decoded, 10_000);
    // Once the gate waits for an IDR, a NO_REF P is refused and an IDR is not.
    assert!(send(&mut c, 13, FrameRefInfo::predicted(12), 20_000).is_empty());
    assert!(send(&mut c, 14, unknown, 30_000).is_empty());
    assert_eq!(send(&mut c, 15, FrameRefInfo::IDR, 40_000), [15]);
}

#[test]
fn the_ack_window_serial_range_is_the_full_u32_half() {
    // 0x7000_0000 is 2^30 + 0x3000_0000 - 100 ahead of 100: newer under a
    // 32-bit half range (2^31), older under the 31-bit one this replaces.
    let mut c = core();
    for (i, s) in [100u32, 0x7000_0000].into_iter().enumerate() {
        let t = 10_000 * i as u64;
        assert_eq!(send(&mut c, s, FrameRefInfo::IDR, t), [s]);
        c.h264_result(s, H264Outcome::Decoded, t);
    }
    c.on_timeout(100_000);
    let a = acks(&mut c);
    let last = a.last().expect("an ack");
    assert_eq!(
        (last.newest_seq, last.decoded_mask),
        (0x7000_0000, 1),
        "{last:?}"
    );
}
