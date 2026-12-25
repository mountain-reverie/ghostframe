// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native client receipt of server trace records: subscribe on capture
//! toggle, bounded storage, clear on off.

use ghostframe_client_core::trace::SERVER_TRACE_RING_CAPACITY;
use ghostframe_client_core::{ClientConfig, ClientCore, PollOutput};
use ghostframe_protocol::trace::{
    ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind, TraceEventWire,
    TraceRecordWire,
};

fn test_core() -> ClientCore {
    let mut core = ClientCore::new(ClientConfig::default(), 0);
    while core.poll_transmit(0).is_some() {}
    core
}

fn record(frame_seq: u32) -> ServerTraceRecord {
    ServerTraceRecord {
        frame_seq,
        input_echo: 0x0B0A_0908,
        echo_source: 1,
        capture_us: 0x0F0E_0D0C,
        stages: [120, 340],
        ..Default::default()
    }
}

fn record_frame(record: &ServerTraceRecord) -> Vec<u8> {
    TraceRecordWire::from_record(record).encode_frame()
}

fn entry(record: ServerTraceRecord) -> ServerTraceEntry {
    ServerTraceEntry::new(record)
}

#[test]
fn trace_capture_toggle_queues_subscribe_on_native() {
    let mut core = test_core();
    assert!(core.server_trace_records().is_empty(), "off is the default");
    core.set_trace_capture(true);
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x08, 1, 0, 1]))
    );
    // Re-setting the same state does not spam a second subscribe.
    core.set_trace_capture(true);
    assert_eq!(core.poll_transmit(0), None);
    core.set_trace_capture(false);
    assert_eq!(
        core.poll_transmit(0),
        Some(PollOutput::Stream(vec![0x08, 1, 0, 0]))
    );
}

#[test]
fn server_trace_record_is_stored_only_while_capturing_and_cleared_on_off() {
    let mut core = test_core();
    let frame = record_frame(&record(17));
    core.handle_server_stream(&frame, 10);
    assert!(
        core.server_trace_records().is_empty(),
        "records are ignored while capture is off"
    );

    core.set_trace_capture(true);
    // Split across two reads: the server frame reader reassembles it.
    let (a, b) = frame.split_at(frame.len() / 2);
    core.handle_server_stream(a, 20);
    assert!(core.server_trace_records().is_empty(), "partial frame held");
    core.handle_server_stream(b, 20);
    assert_eq!(core.server_trace_records(), &[entry(record(17))]);

    core.set_trace_capture(false);
    assert!(
        core.server_trace_records().is_empty(),
        "turning capture off clears server records"
    );
    core.handle_server_stream(&record_frame(&record(18)), 30);
    assert!(
        core.server_trace_records().is_empty(),
        "and stops storing them"
    );
}

#[test]
fn server_trace_ring_is_bounded_and_keeps_newest() {
    let mut core = test_core();
    core.set_trace_capture(true);
    total_pushes(&mut core, SERVER_TRACE_RING_CAPACITY + 7);
    let got = core.server_trace_records();
    assert_eq!(got.len(), SERVER_TRACE_RING_CAPACITY);
    assert_eq!(got[0].record.frame_seq, 7, "oldest dropped first");
    assert_eq!(
        got[SERVER_TRACE_RING_CAPACITY - 1].record.frame_seq,
        (SERVER_TRACE_RING_CAPACITY + 6) as u32,
        "newest last"
    );
}

fn total_pushes(core: &mut ClientCore, count: usize) {
    for i in 0..count {
        core.handle_server_stream(&record_frame(&record(i as u32)), 40);
    }
}

#[test]
fn unknown_and_malformed_server_frames_keep_the_stream_in_step() {
    let mut core = test_core();
    core.set_trace_capture(true);
    let mut wire = vec![0x7E, 2, 0, 0xAA, 0xBB]; // unknown type
    wire.extend_from_slice(&[0x03, 2, 0, 0xAA, 0xBB]); // truncated trace payload
    wire.extend_from_slice(&record_frame(&record(5)));
    core.handle_server_stream(&wire, 50);
    assert_eq!(core.server_trace_records(), &[entry(record(5))]);
    assert_eq!(core.stats().samples_rejected(), 1);
}

#[test]
fn capture_toggle_off_clears_only_server_records_and_resubscribes() {
    let mut core = test_core();
    core.set_trace_capture(true);
    let _ = core.poll_transmit(0);
    core.handle_server_stream(&record_frame(&record(1)), 60);
    assert_eq!(core.server_trace_records().len(), 1);
    core.clear_server_trace_records();
    assert!(core.server_trace_records().is_empty());
    assert!(
        core.trace_samples().is_empty(),
        "clearing server records does not alter client samples"
    );
    core.set_trace_capture(false);
    core.set_trace_capture(true);
    let outputs: Vec<_> = std::iter::from_fn(|| core.poll_transmit(0)).collect();
    assert_eq!(
        outputs,
        vec![
            PollOutput::Stream(vec![0x08, 1, 0, 0]),
            PollOutput::Stream(vec![0x08, 1, 0, 1]),
        ]
    );
}

#[test]
fn partial_trace_frame_across_re_enable_is_skipped_and_stream_stays_in_step() {
    let mut core = test_core();
    let old = record_frame(&record(1));
    let (head, tail) = old.split_at(5);
    core.set_trace_capture(true);
    core.handle_server_stream(head, 70);
    assert!(core.server_trace_records().is_empty());

    // Transition off and back on while the trace frame is still partial.
    core.set_trace_capture(false);
    core.set_trace_capture(true);
    core.handle_server_stream(tail, 80);
    assert!(
        core.server_trace_records().is_empty(),
        "a record begun before re-enable must not enter the new snapshot"
    );

    // The next complete frame parses normally, proving the partial frame was
    // consumed rather than left to desynchronise the stream.
    core.handle_server_stream(&record_frame(&record(2)), 90);
    assert_eq!(core.server_trace_records(), &[entry(record(2))]);
}

#[test]
fn clearing_server_trace_records_discards_a_partial_trace_frame() {
    let mut core = test_core();
    core.set_trace_capture(true);
    let old = record_frame(&record(1));
    let (head, tail) = old.split_at(5);
    core.handle_server_stream(head, 70);
    core.clear_server_trace_records();
    core.handle_server_stream(tail, 80);
    assert!(
        core.server_trace_records().is_empty(),
        "a frame begun before clear must not enter the cleared snapshot"
    );
    core.handle_server_stream(&record_frame(&record(2)), 90);
    assert_eq!(core.server_trace_records(), &[entry(record(2))]);
}

#[test]
fn resetting_the_return_stream_drops_a_partial_frame_before_the_new_stream() {
    let mut core = test_core();
    core.set_trace_capture(true);
    // Start consuming the initial subscription/hello stream so only the
    // reset-related parser state remains.
    while core.poll_transmit(0).is_some() {}
    let frame = record_frame(&record(1));
    let (head, _tail) = frame.split_at(5);
    core.handle_server_stream(head, 70);
    core.reset_server_stream_parser();
    core.handle_server_stream(&record_frame(&record(2)), 80);
    assert_eq!(core.server_trace_records(), &[entry(record(2))]);
}

#[test]
fn server_trace_events_attach_to_their_core_entry_and_drop_unmatched() {
    let mut core = test_core();
    core.set_trace_capture(true);
    let record = record(7);
    let event = ServerTraceEvent {
        kind: TraceEventKind::Loss,
        offset_us: 55,
        bundle_seq: Some(3),
        reason: Some(1),
        ..Default::default()
    };
    // An event before its record has no entry to attach to and is ignored.
    core.handle_server_stream(
        &TraceEventWire::from_event(record.frame_seq, &event).encode_frame(),
        10,
    );
    assert!(core.server_trace_records().is_empty());
    core.handle_server_stream(&record_frame(&record), 20);
    core.handle_server_stream(
        &TraceEventWire::from_event(record.frame_seq, &event).encode_frame(),
        30,
    );
    assert_eq!(
        core.server_trace_records(),
        &[ServerTraceEntry {
            record,
            events: vec![event],
        }]
    );
    assert_eq!(
        core.stats().samples_rejected(),
        0,
        "a valid event without a matching frame is ignored, not rejected"
    );
    core.set_trace_capture(false);
    assert!(core.server_trace_records().is_empty());
}
