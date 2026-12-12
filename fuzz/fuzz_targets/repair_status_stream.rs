#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The repair-status stream (FEC v2 rev 6: RECOVERED, CONTENT_REJECTED,
//! DECLINED), read by the server with `StatusReader`.
//!
//! The first input byte steers a chunking; the rest is the stream, whose first
//! byte is the kind (`StreamKind::from_u8`): any kind but `RepairStatus` yields
//! no records, as the server closes such a stream. The records that come out must not
//! depend on it, and an error is sticky: once `push` has failed, every later
//! `push` fails too.

use ghostframe_protocol::fec::repair_status::{StatusReader, StatusRecord};
use ghostframe_protocol::stream::StreamKind;
use libfuzzer_sys::fuzz_target;

fn run<'a>(chunks: impl Iterator<Item = &'a [u8]>) -> (Vec<StatusRecord>, bool) {
    let mut reader = StatusReader::default();
    let mut out = Vec::new();
    let mut failed = false;
    // `None` until the first byte is seen; then whether it named a
    // repair-status stream.
    let mut kind: Option<bool> = None;
    for mut chunk in chunks {
        if kind.is_none() {
            let Some((&first, rest)) = chunk.split_first() else {
                continue;
            };
            kind = Some(StreamKind::from_u8(first) == Some(StreamKind::RepairStatus));
            chunk = rest;
        }
        if kind != Some(true) {
            continue;
        }
        match reader.push(chunk) {
            Ok(records) => {
                assert!(!failed, "a push succeeded after an error");
                out.extend(records.records);
            }
            Err(_) => failed = true,
        }
    }
    (out, failed)
}

fuzz_target!(|data: &[u8]| {
    let Some((&steer, stream)) = data.split_first() else {
        return;
    };
    let whole = run(std::iter::once(stream));
    let chunked = run(stream.chunks(usize::from(steer).max(1)));
    // Records delivered before an error may differ in where the error is
    // noticed, never in whether the stream failed or what came first.
    assert_eq!(
        whole.1, chunked.1,
        "chunking changed whether the stream failed"
    );
    if !whole.1 {
        assert_eq!(whole.0, chunked.0, "chunking changed the records");
    } else {
        let n = whole.0.len().min(chunked.0.len());
        assert_eq!(whole.0[..n], chunked.0[..n]);
    }
});
