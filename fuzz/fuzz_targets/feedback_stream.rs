#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The client -> server feedback stream's framing loop, which is what
//! `IoBridge::dispatch_feedback_bytes` runs on every read of the stream
//! (`FeedbackStreamReader`).
//!
//! The first input byte steers a chunking; the rest is the stream. What comes
//! out must not depend on the chunking: the same messages, then either the
//! same unread partial message or the same reason for giving up. A partial
//! message is all that is ever held back, and a stream that was given up on
//! leaves nothing behind.
//!
//! Each message decoder also runs directly on the raw bytes: none may panic,
//! and each accepts only its own type byte (the reader checks lengths before
//! it calls them, so this is what catches a decoder that stopped checking).

use ghostframe_protocol::feedback::ReceiverFeedback;
use ghostframe_protocol::feedback_stream::{
    DecodeErrorMsg, DisplayInfoMsg, DisplayModeMsg, FeedbackMsg, FeedbackStreamReader, Garbage,
    HelloMsg, InputMsg, Next, ResetRequest, DECODE_ERROR_MSG_TYPE, DISPLAY_INFO_MSG_TYPE,
    DISPLAY_MODE_MSG_TYPE, FEEDBACK_MSG_TYPE, FEEDBACK_TAIL_MAX, HELLO_MSG_TYPE, INPUT_MSG_TYPE,
    RESET_REQUEST_MSG_TYPE,
};
use libfuzzer_sys::fuzz_target;

/// Feed `chunks` to a reader the way the server's loop does and stop at the
/// first garbage (what follows it is a different stream once its rest is
/// dropped). Returns the messages, the garbage if any, and the bytes held.
fn run<'a>(chunks: impl Iterator<Item = &'a [u8]>) -> (Vec<FeedbackMsg>, Option<Garbage>, usize) {
    let mut reader = FeedbackStreamReader::new();
    let mut out = Vec::new();
    for chunk in chunks {
        reader.push(chunk);
        loop {
            match reader.next() {
                Next::Msg(m) => out.push(m),
                Next::NeedMore => {
                    assert!(
                        reader.pending_len() < FEEDBACK_TAIL_MAX,
                        "retained {} bytes after NeedMore",
                        reader.pending_len()
                    );
                    break;
                }
                Next::Garbage(g) => {
                    assert_eq!(reader.pending_len(), 0, "garbage left bytes behind");
                    return (out, Some(g), 0);
                }
            }
        }
    }
    (out, None, reader.pending_len())
}

fn decoders(bytes: &[u8]) {
    let first = bytes.first().copied();
    if HelloMsg::decode(bytes).is_some() {
        assert_eq!(first, Some(HELLO_MSG_TYPE));
    }
    if DecodeErrorMsg::decode(bytes).is_some() {
        assert_eq!(first, Some(DECODE_ERROR_MSG_TYPE));
    }
    if DisplayInfoMsg::decode(bytes).is_some() {
        assert_eq!(first, Some(DISPLAY_INFO_MSG_TYPE));
    }
    if DisplayModeMsg::decode(bytes).is_some() {
        assert_eq!(first, Some(DISPLAY_MODE_MSG_TYPE));
    }
    if ResetRequest::decode(bytes).is_some() {
        assert_eq!(first, Some(RESET_REQUEST_MSG_TYPE));
    }
    if ReceiverFeedback::decode(bytes).is_some() {
        assert_eq!(first, Some(FEEDBACK_MSG_TYPE));
    }
    if let Some((_, consumed)) = InputMsg::decode(bytes) {
        assert_eq!(first, Some(INPUT_MSG_TYPE));
        assert!(consumed <= bytes.len());
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&steer, stream)) = data.split_first() else {
        return;
    };
    decoders(stream);
    let whole = run(std::iter::once(stream));
    let chunked = run(stream.chunks(usize::from(steer).max(1)));
    assert_eq!(
        whole, chunked,
        "chunking changed what the reader made of the stream"
    );
});
