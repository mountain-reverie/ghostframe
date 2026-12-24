// SPDX-License-Identifier: MIT OR Apache-2.0
//! The input-to-display latency echo (spec section 8), end to end through the
//! core: a FRAME_INFO that names an input arrives in a bundle with the frame's
//! tile, the core reports it, and the platform's presentation turns it into a
//! latency on its own clock. Every test feeds the real `handle_datagram`.

use ghostframe_client_core::echo::{EchoTracker, FrameEcho, InputLatency};
use ghostframe_client_core::{ClientConfig, ClientCore, Event, PollOutput, frame_plain};
use ghostframe_protocol::feedback_stream::{CAP_INPUT_ECHO, HELLO_MSG_TYPE};
use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::protocol::Codec;
use ghostframe_protocol::record::{TileRecord, build_frame_dimensions_record};

fn core() -> ClientCore {
    ClientCore::new(ClientConfig::default(), 0)
}

fn info(frame_seq: u32, echo: Option<(u32, [u32; 2], u8)>) -> Vec<u8> {
    let mut v = Vec::new();
    FrameInfo {
        frame_seq,
        capture_us: Some(5),
        input_echo: echo.map(|e| e.0),
        stages: echo.map(|e| e.1),
        echo_source: echo.map(|e| e.2),
    }
    .encode(&mut v);
    v
}

fn tile(frame_seq: u32) -> Vec<u8> {
    TileRecord {
        codec: Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq,
        tile_x: 0,
        tile_y: 0,
        generation: 1,
        payload: &[1, 2, 3, 255],
    }
    .encode()
}

/// What a platform does with the core's events: hold echoes, mark the content
/// it draws.
fn feed(tracker: &mut EchoTracker, events: &[Event]) {
    for ev in events {
        match ev {
            Event::InputEcho(e) => tracker.note(*e),
            Event::TileReady { frame_seq, .. } => tracker.content_applied(*frame_seq),
            _ => {}
        }
    }
}

fn ingest(c: &mut ClientCore, bundle_seq: u32, records: &[&[u8]], at_us: u64) -> Vec<Event> {
    c.handle_datagram(&frame_plain(bundle_seq, records), at_us)
}

#[test]
fn latency_is_measured_on_first_presentation() {
    let mut c = core();
    let mut t = EchoTracker::default();
    let dims = build_frame_dimensions_record(10, 64, 64);
    // The server echoed the INPUT stamped 1_000 µs on this client's clock, with
    // 300 µs from injection to capture and 200 µs to the FRAME_INFO.
    let events = ingest(
        &mut c,
        1,
        &[&dims, &info(10, Some((1_000, [300, 200], 0))), &tile(10)],
        20_000,
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::TileReady { frame_seq: 10, .. })),
        "premise: the tile arrived: {events:?}"
    );
    assert!(
        events.contains(&Event::InputEcho(FrameEcho {
            frame_seq: 10,
            input_echo: 1_000,
            stages: [300, 200],
            echo_source: 0,
        })),
        "{events:?}"
    );
    feed(&mut t, &events);
    // Nothing is presented yet: no latency.
    // Presented 25_000 µs after the client's clock zero.
    let got = t.presented(25_000);
    assert_eq!(
        got,
        [InputLatency {
            total_us: 24_000,
            server_us: 500,
            echo_source: 0,
            frame_seq: 10,
            input_echo: 1_000,
            stages: [300, 200],
        }],
        "total = present - stamp, on the client's clock"
    );
    assert_eq!(got[0].network_and_client_us(), 23_500);
    // Measured once: the next presentation of the same frame's content says nothing.
    assert!(t.presented(40_000).is_empty());
}

#[test]
fn only_the_echoing_frames_content_presents_the_echo() {
    let mut c = core();
    let mut t = EchoTracker::default();
    let dims = build_frame_dimensions_record(10, 64, 64);
    // An echo for frame 10 arrives, but the tile that draws belongs to frame 11
    // (a frame with no echo): the echo is not presented by it.
    let ev = ingest(
        &mut c,
        1,
        &[&dims, &info(10, Some((1_000, [1, 1], 0)))],
        10_000,
    );
    feed(&mut t, &ev);
    let ev = ingest(&mut c, 2, &[&info(11, None), &tile(11)], 11_000);
    assert!(
        !ev.iter().any(|e| matches!(e, Event::InputEcho(_))),
        "a FRAME_INFO without input_echo reports none: {ev:?}"
    );
    feed(&mut t, &ev);
    assert!(t.presented(12_000).is_empty());
    // Frame 10's own content arrives later and presents it.
    let ev = ingest(&mut c, 3, &[&tile(10)], 13_000);
    feed(&mut t, &ev);
    assert_eq!(t.presented(14_000).len(), 1);
}

#[test]
fn the_hello_asks_for_the_echo() {
    let mut c = core();
    let mut hello = None;
    while let Some(out) = c.poll_transmit(0) {
        if let PollOutput::Stream(b) = out
            && b.first() == Some(&HELLO_MSG_TYPE)
        {
            hello = Some(b);
        }
    }
    let hello = hello.expect("a HELLO on the feedback stream");
    // [type u8][len u16][caps u8]
    assert_eq!(hello.len(), 4, "{hello:?}");
    assert_ne!(
        hello[3] & CAP_INPUT_ECHO,
        0,
        "CAP_INPUT_ECHO set: {hello:?}"
    );
}
