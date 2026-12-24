#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The client -> server feedback stream's framing loop, which is what
//! `IoBridge::dispatch_feedback_bytes` runs on every read of the stream
//! (`FeedbackStreamReader`), behind the stream-kind byte the WebTransport layer
//! consumes with `StreamKind::from_u8`.
//!
//! The first input byte steers a chunking; the rest is the stream, whose first
//! byte is the kind. Any kind but `Feedback` yields no messages (the server
//! closes such a stream; a repair-status stream is another target's). What comes
//! out must not depend on the chunking: the same messages, then either the
//! same unread partial message or the same reason for giving up. A partial
//! message is all that is ever held back, and a stream that was failed
//! (a `len` over the cap) yields nothing more.
//!
//! Each message body decoder also runs directly on the raw bytes: none may
//! panic.

use ghostframe_protocol::feedback_stream::{
    DecodeErrorMsg, DisplayInfoMsg, DisplayModeMsg, FeedbackMsg, FeedbackStreamReader, HelloMsg,
    InputMsg, Next, ResetRequest,
};
use ghostframe_protocol::stats::StatsSubscribe;
use ghostframe_protocol::trace::TraceSubscribe;
use ghostframe_protocol::stream::{StreamKind, CLIENT_STREAM_CAP, TLV_HEADER_LEN};
use libfuzzer_sys::fuzz_target;

/// Feed `chunks` to a reader the way the server's loop does. Returns the
/// messages, whether the stream failed, and the bytes held.
fn run<'a>(chunks: impl Iterator<Item = &'a [u8]>) -> (Vec<FeedbackMsg>, bool, usize) {
    let mut reader = FeedbackStreamReader::new();
    let mut out = Vec::new();
    let mut failed = false;
    // `None` until the first byte is seen; then whether it named a feedback
    // stream.
    let mut kind: Option<bool> = None;
    for mut chunk in chunks {
        if kind.is_none() {
            let Some((&first, rest)) = chunk.split_first() else {
                continue;
            };
            kind = Some(StreamKind::from_u8(first) == Some(StreamKind::Feedback));
            chunk = rest;
        }
        if kind != Some(true) {
            continue;
        }
        reader.push(chunk);
        loop {
            match reader.next() {
                Next::Msg(m) => {
                    assert!(!failed, "a message after the stream failed");
                    out.push(m)
                }
                Next::NeedMore => {
                    assert!(
                        reader.pending_len() < TLV_HEADER_LEN + usize::from(CLIENT_STREAM_CAP)
                            || failed,
                        "retained {} bytes after NeedMore",
                        reader.pending_len()
                    );
                    break;
                }
                Next::Failed(_) => {
                    assert!(reader.is_failed());
                    failed = true;
                    break;
                }
            }
        }
    }
    (out, failed, if failed { 0 } else { reader.pending_len() })
}

fn decoders(bytes: &[u8]) {
    let _ = HelloMsg::decode_body(bytes);
    let _ = DecodeErrorMsg::decode_body(bytes);
    let _ = DisplayInfoMsg::decode_body(bytes);
    let _ = DisplayModeMsg::decode_body(bytes);
    let _ = ResetRequest::decode_body(bytes);
    let _ = StatsSubscribe::decode_body(bytes);
    let _ = TraceSubscribe::decode_body(bytes);
    let _ = InputMsg::decode_body(bytes);
}

fuzz_target!(|data: &[u8]| {
    let Some((&steer, stream)) = data.split_first() else {
        return;
    };
    decoders(stream);
    let whole = run(std::iter::once(stream));
    let chunked = run(stream.chunks(usize::from(steer).max(1)));
    assert_eq!(
        whole.1, chunked.1,
        "chunking changed whether the stream failed"
    );
    if !whole.1 {
        assert_eq!(
            whole, chunked,
            "chunking changed what the reader made of the stream"
        );
    } else {
        let n = whole.0.len().min(chunked.0.len());
        assert_eq!(whole.0[..n], chunked.0[..n]);
    }
});
