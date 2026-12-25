#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The stats stream's wire: `StatsSubscribe`, the server frame reader, and the
//! schema and sample payloads. A sample is decoded against a schema, so the
//! target decodes a schema from the input and, when it is valid, decodes the
//! rest of the input as a sample of it.

use ghostframe_protocol::stats::{ServerFrameReader, StatsSample, StatsSchema, StatsSubscribe};
use ghostframe_protocol::trace::{
    TraceEventWire, TraceRecordWire, TraceSubscribe, SERVER_MSG_TRACE_EVENT,
    SERVER_MSG_TRACE_RECORD,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = StatsSubscribe::decode_body(data);
    let _ = TraceSubscribe::decode_body(data);
    let _ = TraceRecordWire::decode_payload(data);
    if let Ok(wire) = TraceRecordWire::decode_payload(data) {
        let frame = wire.try_encode_frame().expect("a decoded wire re-encodes");
        assert_eq!(frame[0], SERVER_MSG_TRACE_RECORD);
        let again = TraceRecordWire::decode_payload(&frame[3..]).expect("re-decodes");
        assert_eq!(again, wire);
    }

    let _ = TraceEventWire::decode_payload(data);
    if let Ok(wire) = TraceEventWire::decode_payload(data) {
        let frame = wire.try_encode_frame().expect("a decoded event re-encodes");
        assert_eq!(frame[0], SERVER_MSG_TRACE_EVENT);
        let again = TraceEventWire::decode_payload(&frame[3..]).expect("re-decodes");
        assert_eq!(again, wire);
        if let Some(event) = wire.into_event() {
            let rebuilt = TraceEventWire::from_event(wire.frame_seq, &event);
            let frame = rebuilt.try_encode_frame().expect("a valid event re-encodes");
            assert_eq!(frame[0], SERVER_MSG_TRACE_EVENT);
            assert_eq!(
                TraceEventWire::decode_payload(&frame[3..])
                    .expect("re-decodes")
                    .into_event(),
                Some(event)
            );
        }
    }

    // The reader must make progress on any input and never hold more than a
    // frame's worth.
    let mut reader = ServerFrameReader::default();
    reader.push(data);
    let mut frames = 0usize;
    while let Some(next) = reader.next_frame() {
        frames += 1;
        assert!(frames <= data.len(), "the reader invented frames");
        if next.is_err() {
            break;
        }
    }

    // First two bytes: how much of the rest is the schema.
    let (split, rest) = match data {
        [a, b, rest @ ..] => (usize::from(u16::from_le_bytes([*a, *b])), rest),
        _ => return,
    };
    let split = split.min(rest.len());
    let (schema_bytes, sample_bytes) = rest.split_at(split);
    if let Ok(schema) = StatsSchema::decode_payload(schema_bytes) {
        if let Ok(sample) = StatsSample::decode_payload(sample_bytes, &schema) {
            // A decoded sample re-encodes to something that decodes and
            // re-encodes to the same bytes (compared as bytes: a float
            // sample may be NaN, which is not equal to itself).
            if let Ok(wire) = sample.try_encode_frame() {
                let again = StatsSample::decode_payload(&wire[3..], &schema)
                    .expect("a frame this build encoded decodes")
                    .try_encode_frame()
                    .expect("and encodes again");
                assert_eq!(wire, again);
            }
        }
    }
});
