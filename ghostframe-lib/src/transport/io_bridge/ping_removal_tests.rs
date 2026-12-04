// SPDX-License-Identifier: AGPL-3.0-or-later
//! The M0 ping/pong datagram is gone (review 2026-11-25, WP-7, decision D5):
//! `PING_PAYLOAD`, `PONG_PAYLOAD` and the reply no longer exist, which the
//! build proves. What this pins is the behaviour that remains: a `ping`
//! datagram that reaches dispatch is not a protocol datagram, is counted as
//! unroutable, and gets no answer.

use super::*;
use tokio::net::UnixStream;

const H: ConnectionHandle = ConnectionHandle(3);

async fn live_bridge() -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    b.sessions
        .wt_sessions
        .insert(H, WebTransportServer::default());
    b.sessions.last_hello_from = Some(H);
    b.hooks.test.test_wire = Some(bundle_tx::TestWire::default());
    b.hooks.test.forced_raw_datagram_size_for_test = Some(1000);
    b
}

#[tokio::test]
async fn a_ping_datagram_that_reaches_dispatch_is_unroutable_and_unanswered() {
    let mut b = live_bridge().await;
    // Premise: the wire counter moves when the server does send a datagram.
    b.send_lone_datagram_for_test(H, &[0x05, 1, 2, 3]);
    b.flush_bundles();
    let before = b.hooks.test.test_wire.as_ref().unwrap().cum;
    assert!(before > 0, "premise: a sent datagram is counted");

    b.dispatch_inbound_datagram(H, b"ping");
    b.flush_bundles();
    assert_eq!(
        b.hooks.test.test_wire.as_ref().unwrap().cum,
        before,
        "nothing was sent in answer"
    );
    assert_eq!(
        b.sessions.unroutable_inbound_datagrams, 1,
        "it is not a protocol datagram"
    );
}
