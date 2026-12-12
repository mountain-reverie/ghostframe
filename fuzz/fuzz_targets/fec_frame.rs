#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The server -> client framing every datagram goes through: `fec::frame`.
//!
//! No input may panic `parse`, `records`, `parse_record` (every record kind,
//! the reserved and unknown ones included), `FrameInfo::parse` or
//! `source_from_symbol`, and a FRAME_INFO that reads must survive its own
//! encode/parse round trip. A frame
//! `parse` accepts must survive an encode/parse round trip unchanged. A
//! header field that `encode` writes to a different bit than `parse` reads
//! fails the round trip, and so does a `parse` that admits a header `encode`
//! cannot express.

use ghostframe_protocol::fec::frame::{parse, records, source_from_symbol, Frame};
use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::record::{parse_record, Record};
use libfuzzer_sys::fuzz_target;

/// One record, as the receiver reads it: never a panic, and a FRAME_INFO that
/// reads is stable under encode and parse again.
fn check_record(bytes: &[u8]) {
    let Ok(Record::FrameInfo { frame_seq, body }) = parse_record(bytes) else {
        return;
    };
    if let Ok(info) = FrameInfo::parse(frame_seq, body) {
        let mut out = Vec::new();
        info.encode(&mut out);
        let Ok(Record::FrameInfo { frame_seq, body }) = parse_record(&out) else {
            panic!("an encoded FRAME_INFO does not parse as one");
        };
        assert_eq!(FrameInfo::parse(frame_seq, body), Ok(info));
    }
}

fuzz_target!(|data: &[u8]| {
    if let Ok(frame) = parse(data) {
        let body = match frame {
            Frame::Source(f) => f.records,
            Frame::Plain(f) => f.records,
            Frame::Repair(f) => f.payload,
        };
        // Walking the records must stop at the first error and never panic.
        let mut errors = 0;
        for r in records(body) {
            match r {
                Err(_) => errors += 1,
                Ok(bytes) => check_record(bytes),
            }
        }
        assert!(errors <= 1, "records() continued past an error");

        let wire = match frame {
            Frame::Source(f) => f.encode(),
            Frame::Repair(f) => f.encode(),
            Frame::Plain(f) => f.encode(),
        };
        assert_eq!(
            parse(&wire),
            Ok(frame),
            "parse(encode(parse(x))) != parse(x)"
        );
    }
    // A rebuilt coded symbol is parsed the same way, whatever it holds.
    let _ = source_from_symbol(data);
});
