// SPDX-License-Identifier: AGPL-3.0-or-later
//! A browser reports a bare QUIC close as "Connection lost." and never reads
//! the code, so the server's own close codes (0x6701 to 0x6705) reach the page
//! only in a CLOSE_WEBTRANSPORT_SESSION capsule on the CONNECT stream. Each
//! place the bridge closes a session writes that capsule first, and gives the
//! capsule `CLOSE_CAPSULE_GRACE` to leave before the QUIC close (quinn drops
//! queued stream data once the connection is closing).
//!
//! These tests run the real bridge against a real quinn client over
//! `quic_pair`, and read what the client sees on the CONNECT stream.
//!
//! Review 2026-12 (lane D4, item 3): Chromium rejects `closed` on a bare close.

use super::session::{
    close_reason, CloseDeadline, CLOSE_CAPSULE_GRACE, CLOSE_CODE_ACCESS_REVOKED, HELLO_DEADLINE,
};
use super::session::{
    CLOSE_CODE_EVICTED, CLOSE_CODE_SESSION_START_RATE_LIMITED, CLOSE_CODE_TAKEOVER_RATE_LIMITED,
};
use super::*;
use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
use crate::transport::quic_pair::Pair;
use quinn_proto::{Dir, StreamId};
use std::time::Duration;
use tokio::net::UnixStream;

fn hello() -> HelloMsg {
    HelloMsg {
        caps: ClientCapabilities {
            indices_raw_enabled: false,
            supports_h264: false,
            h264_acked_ref: false,
        },
    }
}

/// A bridge that owns the server side of a real handshaken connection, the
/// client end of it, and the CONNECT stream the session is on.
struct Rig {
    bridge: IoBridge,
    pair: Pair,
    handle: ConnectionHandle,
    sid: StreamId,
}

impl Rig {
    fn new() -> Self {
        let mut pair = Pair::new(100_000);
        // The accepted CONNECT stream (see `webtransport::tests::open_connect_stream`
        // for why the accept is not optional).
        let sid = pair.client.streams().open(Dir::Bi).expect("a stream");
        pair.client.send_stream(sid).write(&[0u8]).expect("room");
        pair.step_all(Duration::from_millis(5));
        assert_eq!(pair.server_conn().streams().accept(Dir::Bi), Some(sid));
        let handle = pair.server_handle;
        let (ours, _peer) = UnixStream::pair().expect("pair");
        let server = std::mem::replace(&mut pair.server, QuicServer::new().expect("placeholder"));
        let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
        let mut wt = WebTransportServer::new();
        wt.set_session_stream_for_test(sid);
        bridge.sessions.wt_sessions.insert(handle, wt);
        Self {
            bridge,
            pair,
            handle,
            sid,
        }
    }

    /// Move packets both ways for `dt` of the pair's clock. The bridge's
    /// server is swapped into the pair for the step, since `Pair` drives its
    /// own.
    fn step(&mut self, dt: Duration) {
        std::mem::swap(&mut self.pair.server, &mut self.bridge.server);
        self.pair.step_all(dt);
        std::mem::swap(&mut self.pair.server, &mut self.bridge.server);
    }

    /// Everything the client has read from the CONNECT stream, and whether it
    /// ended.
    fn connect_stream(&mut self) -> (Vec<u8>, bool) {
        let mut rs = self.pair.client.recv_stream(self.sid);
        let Ok(mut chunks) = rs.read(true) else {
            return (Vec::new(), false);
        };
        let (mut bytes, mut fin) = (Vec::new(), false);
        loop {
            match chunks.next(usize::MAX) {
                Ok(Some(c)) => bytes.extend_from_slice(&c.bytes),
                Ok(None) => {
                    fin = true;
                    break;
                }
                Err(_) => break,
            }
        }
        let _ = chunks.finalize();
        (bytes, fin)
    }

    /// The close capsule on the CONNECT stream: `(code, reason)`.
    fn capsule(&mut self) -> Option<(u32, String)> {
        let (bytes, fin) = self.connect_stream();
        if bytes.is_empty() {
            return None;
        }
        assert!(fin, "the stream ends after the capsule");
        let mut buf = &bytes[..];
        let (frame, mut payload) = web_transport_proto::Frame::read(&mut buf).expect("a frame");
        assert_eq!(frame, web_transport_proto::Frame::DATA);
        match web_transport_proto::Capsule::decode(&mut payload).expect("a capsule") {
            web_transport_proto::Capsule::CloseWebTransportSession { code, reason } => {
                Some((code, reason))
            }
            other => panic!("not a close capsule: {other:?}"),
        }
    }

    /// The deadline the bridge armed for the connection.
    fn deadline(&self) -> CloseDeadline {
        *self
            .bridge
            .sessions
            .close_deadlines
            .get(&self.handle)
            .expect("a close deadline")
    }

    /// Run the bridge's close sweep at the deadline and let the client see the
    /// QUIC close.
    fn sweep_at_the_deadline(&mut self) {
        let at = self.deadline().at.max(self.pair.now);
        self.bridge.sweep_close_deadlines(at);
        self.step(Duration::from_millis(5));
    }
}

/// 0x6705: a HELLO that would start a session too fast. The capsule is
/// written now; the QUIC close waits `CLOSE_CAPSULE_GRACE`; the client reads
/// the code before it sees the connection close.
#[tokio::test(start_paused = true)]
async fn a_refused_session_start_sends_0x6705_in_a_capsule_before_the_close() {
    let mut r = Rig::new();
    r.bridge.sessions.has_seen_prior_session = true;
    while r.bridge.sessions.session_starts.take(now_std()) {}
    r.bridge.apply_hello(r.handle, hello());
    let armed_at = now_std();

    let d = r.deadline();
    assert_eq!(d.code, CLOSE_CODE_SESSION_START_RATE_LIMITED);
    assert!(
        d.at >= armed_at + CLOSE_CAPSULE_GRACE,
        "the close waits for the capsule: {:?}",
        d.at.saturating_duration_since(armed_at)
    );

    r.step(Duration::from_millis(5));
    assert_eq!(
        r.capsule(),
        Some((0x6705, close_reason(0x6705).to_owned())),
        "the code and the reason are on the CONNECT stream"
    );

    r.sweep_at_the_deadline();
    assert!(r.pair.client.is_closed(), "then the QUIC close arrives");
}

/// The order production runs them in: the sweep of a turn comes BEFORE the
/// drain that hands the capsule to quinn. A close armed with no grace would be
/// swept first and quinn would drop the capsule with the rest of the queued
/// stream data. With the grace the sweep finds nothing due, the capsule is
/// transmitted, and only then does the close fire.
#[tokio::test(start_paused = true)]
async fn the_sweep_before_the_transmit_does_not_eat_the_capsule() {
    let mut r = Rig::new();
    r.bridge.sessions.has_seen_prior_session = true;
    while r.bridge.sessions.session_starts.take(now_std()) {}
    r.bridge.apply_hello(r.handle, hello());
    // The turn: sweep (nothing is due), then the transmit.
    r.bridge.sweep_close_deadlines(now_std());
    r.step(Duration::from_millis(5));
    assert_eq!(
        r.capsule().map(|c| c.0),
        Some(0x6705),
        "the capsule arrived"
    );
    assert!(
        !r.pair.client.is_closed(),
        "and the connection is still open when it did"
    );
    // The turn after the margin: the close fires.
    tokio::time::advance(CLOSE_CAPSULE_GRACE + Duration::from_millis(1)).await;
    r.bridge.sweep_close_deadlines(now_std().max(r.pair.now));
    r.step(Duration::from_millis(5));
    assert!(r.pair.client.is_closed());
}

/// A second HELLO from a connection already refused neither writes a second
/// capsule nor pulls its close forward: the first refusal stands.
#[tokio::test(start_paused = true)]
async fn a_hello_after_a_refusal_leaves_the_refusal_alone() {
    let mut r = Rig::new();
    r.bridge.sessions.last_hello_from = Some(ConnectionHandle(99));
    r.bridge.sessions.last_takeover_at = Some(now_std());
    r.bridge.apply_hello(r.handle, hello());
    let first = r.deadline();
    r.bridge.apply_hello(r.handle, hello());
    let again = r.deadline();
    assert_eq!((first.code, first.at), (again.code, again.at));
    assert!(again.at >= now_std() + CLOSE_CAPSULE_GRACE, "still waiting");
}

/// 0x6703: a HELLO that would displace the live session again too soon.
#[tokio::test(start_paused = true)]
async fn a_refused_takeover_sends_0x6703_in_a_capsule() {
    let mut r = Rig::new();
    let incumbent = ConnectionHandle(99);
    r.bridge.sessions.last_hello_from = Some(incumbent);
    r.bridge.sessions.last_takeover_at = Some(now_std());
    r.bridge.apply_hello(r.handle, hello());

    assert_eq!(r.deadline().code, CLOSE_CODE_TAKEOVER_RATE_LIMITED);
    assert!(r.deadline().at >= now_std() + CLOSE_CAPSULE_GRACE);
    r.step(Duration::from_millis(5));
    assert_eq!(r.capsule().map(|c| c.0), Some(0x6703));
}

/// A connection with no session to write on (the handle has a QUIC connection
/// but no `wt_sessions` entry, or the reverse) closes at once, as before: no
/// grace for a capsule that was never queued.
#[tokio::test(start_paused = true)]
async fn without_a_session_the_close_is_immediate_and_there_is_no_capsule() {
    let mut r = Rig::new();
    let now = now_std();
    r.bridge.sessions.wt_sessions.clear();
    r.bridge.sessions.has_seen_prior_session = true;
    while r.bridge.sessions.session_starts.take(now) {}
    // `apply_hello` ignores a HELLO from a connection with no session; arm the
    // close the way it would have.
    r.bridge
        .arm_close_for_test(r.handle, CLOSE_CODE_SESSION_START_RATE_LIMITED, now);
    assert_eq!(r.deadline().at, now, "no capsule, no grace");
    r.step(Duration::from_millis(5));
    assert_eq!(r.capsule(), None);
}

/// 0x6704: a peer that no longer passes the access rule. The capsule is
/// queued before `on_connection_gone` drops the session it is written on.
#[tokio::test(start_paused = true)]
async fn a_revoked_session_sends_0x6704_in_a_capsule() {
    let mut r = Rig::new();
    r.bridge.apply_hello(r.handle, hello());
    let now = now_std();
    r.bridge.revoke_session(r.handle, now);

    assert_eq!(r.deadline().code, CLOSE_CODE_ACCESS_REVOKED);
    assert!(r.deadline().at >= now + CLOSE_CAPSULE_GRACE);
    r.step(Duration::from_millis(5));
    assert_eq!(r.capsule(), Some((0x6704, close_reason(0x6704).to_owned())));
    r.sweep_at_the_deadline();
    assert!(r.pair.client.is_closed());
}

/// 0x6701: an eviction. The capsule follows the eviction notices on the same
/// session; the 1 s `EVICT_CLOSE_GRACE` is the margin.
#[tokio::test(start_paused = true)]
async fn an_evicted_session_sends_0x6701_in_a_capsule() {
    let mut r = Rig::new();
    r.bridge.apply_hello(r.handle, hello());
    r.bridge
        .evict_session(r.handle, EvictionReason::DisplacedByNewSession);
    assert_eq!(r.deadline().code, CLOSE_CODE_EVICTED);
    r.step(Duration::from_millis(5));
    assert_eq!(r.capsule(), Some((0x6701, close_reason(0x6701).to_owned())));
}

/// 0x6702 (no HELLO before the deadline) is left alone: the web client shows
/// nothing for it, and the connection may never have finished its handshake.
#[tokio::test(start_paused = true)]
async fn the_no_hello_close_is_not_given_a_capsule() {
    let mut r = Rig::new();
    let now = now_std();
    r.bridge.arm_hello_deadline(r.handle, now);
    assert_eq!(r.deadline().at, now + HELLO_DEADLINE);
    r.step(Duration::from_millis(5));
    assert_eq!(r.capsule(), None);
}
