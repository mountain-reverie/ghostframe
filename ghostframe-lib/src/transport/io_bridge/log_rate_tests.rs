// SPDX-License-Identifier: AGPL-3.0-or-later
//! Lines a client can make the server write at wire speed are warned about
//! rarely (the first and every 64th) and logged at debug otherwise. The
//! bench counts `client decode error` lines, so that one keeps its message
//! on every occurrence: only the level changes.
//!
//! (the Rust half).

use super::*;
use crate::transport::decode_error::{DecodeErrorCode, DecodeErrorMsg};
use std::sync::Mutex;
use tokio::net::UnixStream;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Default, Clone)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// One captured event.
#[derive(Debug)]
struct Line {
    level: String,
    target: String,
    message: String,
    total: Option<u64>,
}

/// Run `f` under a JSON subscriber at `filter`; the events it logged.
fn captured(filter: &str, f: impl FnOnce()) -> Vec<Line> {
    let cap = Capture::default();
    let _pin = crate::tracing_test_support::pin_dispatcher_registry();
    let guard = tracing_subscriber::fmt()
        .json()
        .with_writer(cap.clone())
        .with_target(true)
        .with_env_filter(filter)
        .set_default();
    f();
    drop(guard);
    let text = String::from_utf8(cap.0.lock().unwrap().clone()).expect("utf8");
    text.lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).expect("a JSON line");
            Line {
                level: v["level"].as_str().unwrap_or_default().to_string(),
                target: v["target"].as_str().unwrap_or_default().to_string(),
                message: v["fields"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                total: v["fields"]["total"].as_u64(),
            }
        })
        .collect()
}

fn bridge() -> (IoBridge, UnixStream) {
    let (ours, peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    (IoBridge::new_with_stream_for_test(ours, server), peer)
}

fn decode_error(i: u16) -> DecodeErrorMsg {
    // The metrics grid is empty in a fresh bridge, so every one of these is
    // out of the grid and returns early: cheap, and independent of the decode-error path's
    // palette state.
    DecodeErrorMsg {
        codec: 2,
        tile_x: i % 200,
        tile_y: i / 200,
        error_code: DecodeErrorCode::IndexOob as u8,
    }
}

const DECODE_ERROR: &str = "client decode error";

#[tokio::test]
async fn decode_error_warns_are_rate_limited_but_every_one_is_logged() {
    let (mut b, _peer) = bridge();

    // The bench and the e2e harness run at debug.
    let lines = captured("ghostframe::bench=debug", || {
        for i in 0..200 {
            b.handle_decode_error(decode_error(i));
        }
    });

    let all: Vec<&Line> = lines.iter().filter(|l| l.message == DECODE_ERROR).collect();
    assert_eq!(all.len(), 200, "the bench contract: one line per error");
    assert!(
        all.iter().all(|l| l.target == "ghostframe::bench"),
        "all on the bench target"
    );
    let warns: Vec<u64> = all
        .iter()
        .filter(|l| l.level == "WARN")
        .map(|l| l.total.expect("a total"))
        .collect();
    assert_eq!(warns, [1, 64, 128, 192], "warn on the first and every 64th");
    assert_eq!(
        all.iter().filter(|l| l.level == "DEBUG").count(),
        196,
        "the other 196 are at debug, with the same message"
    );
    assert_eq!(
        all.iter().map(|l| l.total.unwrap()).collect::<Vec<_>>(),
        (1..=200).collect::<Vec<_>>(),
        "every line carries its running total, in order"
    );
}

#[tokio::test]
async fn a_stock_deploy_sees_one_decode_error_line_in_64() {
    let (mut b, _peer) = bridge();

    // The daemon's default filter (`ghostframe=info`) drops debug.
    let lines = captured("ghostframe=info", || {
        for i in 0..200 {
            b.handle_decode_error(decode_error(i));
        }
    });

    let seen = lines.iter().filter(|l| l.message == DECODE_ERROR).count();
    assert_eq!(seen, 4, "a flood is four lines in a stock journal");
}

fn input_unknown_subkind() -> [u8; 4] {
    // INPUT (0x03), len 1, sub-kind 0xee.
    [0x03, 0x01, 0x00, 0xee]
}

#[tokio::test]
async fn unknown_input_subkinds_are_rate_limited() {
    let (mut b, _peer) = bridge();
    let h = ConnectionHandle(0);
    b.sessions
        .wt_sessions
        .insert(h, WebTransportServer::default());
    b.sessions.last_hello_from = Some(h);

    let lines = captured("trace", || {
        for _ in 0..200 {
            b.dispatch_feedback_bytes(h, &input_unknown_subkind());
        }
    });

    let ours: Vec<&Line> = lines
        .iter()
        .filter(|l| l.message.starts_with("unknown INPUT sub-kind"))
        .collect();
    assert_eq!(ours.len(), 200, "premise: every one reached the arm");
    let warns: Vec<u64> = ours
        .iter()
        .filter(|l| l.level == "WARN")
        .map(|l| l.total.unwrap())
        .collect();
    assert_eq!(warns, [1, 64, 128, 192]);
}

#[tokio::test]
async fn unknown_feedback_types_are_rate_limited() {
    let (mut b, _peer) = bridge();
    let h = ConnectionHandle(0);
    b.sessions
        .wt_sessions
        .insert(h, WebTransportServer::default());
    b.sessions.last_hello_from = Some(h);

    let lines = captured("trace", || {
        for _ in 0..200 {
            b.dispatch_feedback_bytes(h, &[0xee, 0x00, 0x00]);
        }
    });

    let ours: Vec<&Line> = lines
        .iter()
        .filter(|l| {
            l.message
                .starts_with("unknown feedback-stream message type")
        })
        .collect();
    assert_eq!(ours.len(), 200, "premise: every one reached the arm");
    let warns: Vec<u64> = ours
        .iter()
        .filter(|l| l.level == "WARN")
        .map(|l| l.total.unwrap())
        .collect();
    assert_eq!(warns, [1, 64, 128, 192]);
}

#[tokio::test]
async fn unknown_stream_kinds_are_rate_limited() {
    use quinn_proto::{Dir, Side, StreamId};
    let (mut b, _peer) = bridge();
    let h = ConnectionHandle(0);
    b.sessions
        .wt_sessions
        .insert(h, WebTransportServer::default());
    b.sessions.last_hello_from = Some(h);

    // A client that opens a bad stream, finishes it and opens the next, with
    // the bridge draining after each one: one drain per stream, as in a flood
    // that the run loop sees one iteration at a time.
    let lines = captured("trace", || {
        for i in 0..200u64 {
            let sid = StreamId::new(Side::Client, Dir::Bi, i);
            b.sessions
                .wt_sessions
                .get_mut(&h)
                .unwrap()
                .test_feed_feedback_stream(sid, &[0x7B, 0x01]);
            b.dispatch_drained_feedback();
        }
    });

    assert_eq!(b.inbound_diag.unknown_stream_kinds, 200, "premise: counted");
    let ours: Vec<&Line> = lines
        .iter()
        .filter(|l| {
            l.message
                .starts_with("client stream with an unknown stream-kind")
        })
        .collect();
    assert_eq!(ours.len(), 200, "premise: every one reached the arm");
    let warns: Vec<u64> = ours
        .iter()
        .filter(|l| l.level == "WARN")
        .map(|l| l.total.unwrap())
        .collect();
    assert_eq!(warns, [1, 64, 128, 192]);
}

#[tokio::test]
async fn a_malformed_feedback_body_is_counted() {
    let (mut b, _peer) = bridge();
    let h = ConnectionHandle(0);
    b.sessions
        .wt_sessions
        .insert(h, WebTransportServer::default());
    b.sessions.last_hello_from = Some(h);
    // RESET_REQUEST (0x06) with an undefined reason byte, then a good HELLO
    // behind it: the stream stays in step.
    b.dispatch_feedback_bytes(h, &[0x06, 0x05, 0x00, 0xEE, 0, 0, 0, 0]);
    assert_eq!(b.inbound_diag.feedback_malformed, 1);
    b.dispatch_feedback_bytes(h, &[0x06, 0x01, 0x00, 0x01]);
    assert_eq!(b.inbound_diag.feedback_malformed, 2, "a short body too");
}

#[test]
fn a_sporadic_warn_after_a_quiet_spell_is_not_swallowed() {
    let mut at = None;
    // The first, then nothing until the 64th.
    assert!(IoBridge::warn_due(1, &mut at));
    for total in 2..64 {
        assert!(!IoBridge::warn_due(total, &mut at), "total {total}");
    }
    assert!(IoBridge::warn_due(64, &mut at));
    assert!(!IoBridge::warn_due(65, &mut at));

    // Ten seconds on, with the count nowhere near a multiple of 64: a
    // sporadic error on a long-running daemon is still warned about.
    at = Some(std::time::Instant::now() - LOG_WARN_INTERVAL - std::time::Duration::from_millis(1));
    assert!(IoBridge::warn_due(70, &mut at));
    assert!(!IoBridge::warn_due(71, &mut at), "and the window restarts");
}
