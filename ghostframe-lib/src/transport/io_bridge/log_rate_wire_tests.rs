// SPDX-License-Identifier: AGPL-3.0-or-later
//! The warns a live client can still trigger at wire speed after AV-7's first
//! four (`log_rate_tests`): an ACK v4 datagram that does not decode, and a
//! reset request saying the client has no H.264 decoder. Each warns on the
//! first occurrence and every 64th and logs the same line at debug otherwise.
//!
//! Review 2026-11-25, AV-7 (the remainder, wave C launch 2).

use super::*;
use crate::tracing_test_support::{captured, Line};
use ghostframe_protocol::feedback_stream::{ResetReason, ResetRequest};
use tokio::net::UnixStream;

fn bridge() -> (IoBridge, UnixStream) {
    let (ours, peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    (IoBridge::new_with_stream_for_test(ours, server), peer)
}

/// The totals of the lines with `message`, at `level`.
fn totals(lines: &[Line], message: &str, level: &str) -> Vec<u64> {
    lines
        .iter()
        .filter(|l| l.message == message && l.level == level)
        .map(|l| l.total.expect("a total"))
        .collect()
}

#[tokio::test]
async fn an_ack_that_does_not_decode_is_warned_about_rarely_and_always_logged() {
    let (mut b, _peer) = bridge();
    // A truncated ACK v4 (type byte and a count, no entries): it reaches the
    // decoder and fails there.
    let bad = [ghostframe_protocol::fec::feedback::FEC_ACK_V4_MSG_TYPE, 3];

    let lines = captured("ghostframe::cdf53=debug", || {
        for _ in 0..200 {
            b.dispatch_ack_v4_datagram(&bad);
        }
    });

    assert!(
        lines.iter().all(|l| l.target == "ghostframe::cdf53"),
        "the line keeps its target at both levels"
    );
    assert_eq!(
        totals(&lines, "ack_v4_decode_failed", "WARN"),
        [1, 64, 128, 192],
        "warn on the first and every 64th"
    );
    assert_eq!(
        totals(&lines, "ack_v4_decode_failed", "DEBUG").len(),
        196,
        "the rest are at debug, with the same message"
    );
}

#[tokio::test]
async fn a_no_decoder_reset_is_warned_about_rarely_and_always_logged() {
    let (mut b, _peer) = bridge();
    let msg = || ResetRequest {
        reason: ResetReason::NoDecoder,
        frame_seq: 7,
    };
    let now = now_std();
    let text = "client has no H.264 decoder; H.264 is off for this session";

    let lines = captured("ghostframe_lib=debug", || {
        for _ in 0..200 {
            b.handle_reset_request(msg(), now);
        }
    });

    assert_eq!(
        totals(&lines, text, "WARN"),
        [1, 64, 128, 192],
        "warn on the first and every 64th"
    );
    assert_eq!(totals(&lines, text, "DEBUG").len(), 196);
}

fn hello() -> crate::transport::client_caps::HelloMsg {
    crate::transport::client_caps::HelloMsg {
        caps: crate::transport::client_caps::ClientCapabilities {
            indices_raw_enabled: false,
            supports_h264: false,
            h264_acked_ref: false,
        },
    }
}

/// A HELLO refused as a takeover is a rate-limited line like the others: the
/// buffer of a refused connection holds thousands of 2-byte HELLOs and each
/// is checked again (a retry after the interval is let through), so the first
/// and every 64th warn and the rest are logged at debug.
#[tokio::test]
async fn a_refused_takeover_is_warned_about_rarely_and_always_logged() {
    let (mut b, _peer) = bridge();
    let [a, c, d] = [1, 2, 3].map(ConnectionHandle);
    for h in [a, c, d] {
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
    }
    b.apply_hello(a, hello());
    b.apply_hello(c, hello()); // an allowed takeover
    assert!(b.is_live(c), "premise: the takeover went through");

    let lines = captured("ghostframe_lib=debug", || {
        for _ in 0..200 {
            b.apply_hello(d, hello()); // refused inside the takeover interval
        }
    });

    let refused: Vec<&Line> = lines
        .iter()
        .filter(|l| {
            l.message
                .starts_with("HELLO would displace the live session")
        })
        .collect();
    let warns: Vec<u64> = refused
        .iter()
        .filter(|l| l.level == "WARN")
        .map(|l| l.total.expect("a total"))
        .collect();
    assert_eq!(warns, [1, 64, 128, 192]);
    assert_eq!(refused.len(), 200, "every one is logged");
}
