#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The server -> client framing every datagram goes through: `fec::frame`.
//!
//! No input may panic `parse`, `records` or `source_from_symbol`, and a frame
//! `parse` accepts must survive an encode/parse round trip unchanged. A
//! header field that `encode` writes to a different bit than `parse` reads
//! fails the round trip, and so does a `parse` that admits a header `encode`
//! cannot express.

use ghostframe_protocol::fec::frame::{parse, records, source_from_symbol, Frame};
use libfuzzer_sys::fuzz_target;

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
            if r.is_err() {
                errors += 1;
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
