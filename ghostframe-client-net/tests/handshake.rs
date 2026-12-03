// SPDX-License-Identifier: MIT OR Apache-2.0
mod common;

use common::{
    admitting_server, client_ip, connected_session, install_gate, owner_identity, pinned_hash,
    pump, shuttle,
};
use ghostframe_client_net::{CONNECT_TIMEOUT_US, ClientNet, ClientNetConfig, ClientNetEvent};
use ghostframe_lib::transport::peer_auth::{PeerIdentity, PeerLookup, WhoIsError};
use ghostframe_lib::transport::quic::QuicServer;
use std::net::{Ipv6Addr, SocketAddr};
use std::time::Instant;

#[test]
fn quic_handshake_completes_against_the_real_server() {
    let mut server = admitting_server();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        indices_raw_enabled: true,
        supports_h264: false,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");

    pump(&mut client, &mut server, base, &mut now_us, 64);

    assert!(
        client.take_events().contains(&ClientNetEvent::Connected),
        "client must report Connected"
    );
}

#[test]
fn webtransport_session_becomes_ready() {
    // `connected_session` already asserts `SessionReady` fired and
    // `wt.is_connected()`; nothing further to check here beyond it not
    // panicking.
    let _ = connected_session();
}

/// Both ends of a real handshake must have negotiated the hybrid
/// post-quantum group, not silently fallen back to classical X25519 (which is
/// what the `ring` provider did, with no error). Read from each side's own
/// TLS state, not inferred from the config.
#[test]
fn handshake_negotiates_x25519mlkem768_on_both_ends() {
    use rustls::NamedGroup;
    let mut server = admitting_server();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        indices_raw_enabled: true,
        supports_h264: false,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    pump(&mut client, &mut server, base, &mut now_us, 64);
    assert!(client.is_connected(), "handshake must have completed");

    let group = |hd: Box<dyn std::any::Any>| {
        hd.downcast::<quinn_proto::crypto::rustls::HandshakeData>()
            .expect("rustls handshake data")
            .negotiated_key_exchange_group
    };
    assert_eq!(
        group(client.tls_handshake_data().expect("client handshake data")),
        NamedGroup::X25519MLKEM768,
        "client side"
    );
    let conn = server.connections.values().next().expect("server conn");
    let hd = conn
        .crypto_session()
        .handshake_data()
        .expect("server handshake data");
    let hd = hd
        .downcast::<quinn_proto::crypto::rustls::HandshakeData>()
        .expect("rustls handshake data");
    assert_eq!(
        hd.negotiated_key_exchange_group,
        NamedGroup::X25519MLKEM768,
        "server side"
    );
}

// ---- Tailnet peer admission (transport::peer_auth) ----
//
// These drive a real client handshake into the gate, so they see what a
// peer sees: refused before a `Connection` exists, or admitted.

fn client_for(server: &QuicServer) -> (ClientNet, Instant, u64) {
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(server),
        indices_raw_enabled: true,
        supports_h264: false,
        display: None,
    };
    let mut client = ClientNet::new(cfg, 0).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), 0)
        .expect("connect");
    (client, Instant::now(), 0)
}

fn refused(events: &[ClientNetEvent]) -> bool {
    events.iter().any(|e| match e {
        ClientNetEvent::ConnectionLost { reason } => reason.contains("refused"),
        _ => false,
    })
}

fn other_user() -> PeerIdentity {
    PeerIdentity {
        user_id: 2,
        login_name: "mallory@test".into(),
        node_name: "intruder".into(),
        tags: vec![],
    }
}

#[test]
fn a_server_given_no_identity_source_refuses_everyone() {
    let mut server = QuicServer::new().expect("QuicServer::new");
    let (mut client, base, mut now_us) = client_for(&server);
    pump(&mut client, &mut server, base, &mut now_us, 64);
    let events = client.take_events();
    assert!(!events.contains(&ClientNetEvent::Connected));
    assert!(refused(&events), "expected a refusal, got {events:?}");
    assert!(server.connections.is_empty());
}

#[test]
fn a_peer_of_another_user_is_refused_before_a_connection_exists() {
    let mut server = QuicServer::new().expect("QuicServer::new");
    install_gate(&mut server, Ok(other_user()), true);
    let (mut client, base, mut now_us) = client_for(&server);
    pump(&mut client, &mut server, base, &mut now_us, 64);
    let events = client.take_events();
    assert!(!events.contains(&ClientNetEvent::Connected));
    assert!(refused(&events), "expected a refusal, got {events:?}");
    assert!(server.connections.is_empty());
    assert!(server.take_accepted().is_empty(), "nothing was accepted");
}

#[test]
fn a_peer_the_tailnet_does_not_know_is_refused() {
    let mut server = QuicServer::new().expect("QuicServer::new");
    install_gate(&mut server, Err(WhoIsError::NotFound), true);
    let (mut client, base, mut now_us) = client_for(&server);
    pump(&mut client, &mut server, base, &mut now_us, 64);
    assert!(refused(&client.take_events()));
    assert!(server.connections.is_empty());
}

/// Drive a client into a server whose identity source is NOT immediate,
/// so its Initial is held, then resolve the lookup with `answer`.
/// Returns the client's events after resolution and the server.
fn held_then_resolved(answer: PeerLookup) -> (Vec<ClientNetEvent>, QuicServer) {
    let mut server = QuicServer::new().expect("QuicServer::new");
    // The source's own answer is never consulted here: the test resolves
    // the lookup by hand, as the I/O bridge does when its task finishes.
    install_gate(&mut server, Err(WhoIsError::Failed("unused".into())), false);
    let (mut client, base, mut now_us) = client_for(&server);
    pump(&mut client, &mut server, base, &mut now_us, 8);

    assert!(server.connections.is_empty(), "held, not accepted");
    assert_eq!(server.held_incoming_count(), 1);
    let lookups = server.take_peer_lookups();
    assert_eq!(lookups.len(), 1, "one lookup for the one peer");
    assert_eq!(lookups[0].0, client_ip());
    assert!(server.take_peer_lookups().is_empty(), "not asked twice");
    assert!(
        !client
            .take_events()
            .iter()
            .any(|e| matches!(e, ClientNetEvent::ConnectionLost { .. })),
        "a held client is not told anything yet"
    );

    let now = base + std::time::Duration::from_micros(now_us);
    for (_dst, bytes) in server.resolve_peer(client_ip(), &answer, now) {
        client.handle_udp(
            &bytes,
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443),
            now_us,
        );
    }
    assert_eq!(server.held_incoming_count(), 0);
    pump(&mut client, &mut server, base, &mut now_us, 64);
    (client.take_events(), server)
}

#[test]
fn a_held_connection_is_admitted_when_its_lookup_finds_the_owner() {
    let (events, server) = held_then_resolved(Ok(owner_identity()));
    assert!(
        events.contains(&ClientNetEvent::Connected),
        "expected Connected, got {events:?}"
    );
    assert_eq!(server.connections.len(), 1);
}

#[test]
fn a_held_connection_is_refused_when_its_lookup_finds_someone_else() {
    let (events, server) = held_then_resolved(Ok(other_user()));
    assert!(!events.contains(&ClientNetEvent::Connected));
    assert!(refused(&events), "expected a refusal, got {events:?}");
    assert!(server.connections.is_empty());
}

#[test]
fn a_held_connection_is_refused_when_its_lookup_fails() {
    let (events, server) = held_then_resolved(Err(WhoIsError::Failed("lookup timed out".into())));
    assert!(refused(&events), "expected a refusal, got {events:?}");
    assert!(server.connections.is_empty());
}

// While lookups are outstanding, held Initials are bounded: more clients
// from one peer than may be held are dropped, not queued.
#[test]
fn held_connections_are_bounded_per_peer() {
    let mut server = QuicServer::new().expect("QuicServer::new");
    install_gate(&mut server, Err(WhoIsError::Failed("unused".into())), false);
    let mut clients: Vec<_> = (0..10).map(|_| client_for(&server)).collect();
    for (client, base, now_us) in clients.iter_mut() {
        pump(client, &mut server, *base, now_us, 4);
    }
    let held = server.held_incoming_count();
    assert!(held > 0 && held < 10, "held {held} of 10");
    assert!(server.held_overflow() > 0, "the rest were dropped");
    assert_eq!(server.take_peer_lookups().len(), 1, "still one lookup");
    assert!(server.connections.is_empty());
}

/// Step the pair for `micros` of virtual time; whether the server saw the
/// connection end.
fn server_sees_loss_within(
    client: &mut ClientNet,
    server: &mut QuicServer,
    base: Instant,
    now_us: &mut u64,
    micros: u64,
) -> bool {
    let deadline = *now_us + micros;
    let mut lost = false;
    while *now_us < deadline && !lost {
        let now = base + std::time::Duration::from_micros(*now_us);
        shuttle(client, server, now, *now_us);
        while let Some((_, ev)) = server.poll_events() {
            lost |= matches!(ev, quinn_proto::Event::ConnectionLost { .. });
        }
        *now_us += 1_000;
    }
    lost
}

/// Negative control, and the behaviour before the fix: a client that merely
/// stops (what `--duration` did) is invisible to the server for a second.
#[test]
fn client_that_just_stops_is_not_seen_by_the_server() {
    let (mut client, mut server, _wt, mut now_us, base) = connected_session();
    assert!(!server_sees_loss_within(
        &mut client,
        &mut server,
        base,
        &mut now_us,
        1_000_000
    ));
}

/// A client that leaves on purpose must tell the server: the server's
/// connection reaches `ConnectionLost` within a second, not at its idle
/// timeout. The native net thread calls `close` on every exit.
#[test]
fn client_close_is_seen_by_the_server_promptly() {
    let (mut client, mut server, _wt, mut now_us, base) = connected_session();
    client.close(
        ghostframe_client_net::CLOSE_CODE_CLIENT_GONE,
        b"test",
        now_us,
    );
    assert!(server_sees_loss_within(
        &mut client,
        &mut server,
        base,
        &mut now_us,
        1_000_000
    ));
}

// ---- WebTransport CONNECT deadline ----

fn lost_reasons(events: &[ClientNetEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            ClientNetEvent::ConnectionLost { reason } => Some(reason.as_str()),
            _ => None,
        })
        .collect()
}

/// A server that completes QUIC but never answers the CONNECT must not hold
/// the client in `Pending` for ever. quinn's idle timeout (30 s) is reset by
/// every packet, so the bound has to be the handshake's own deadline, and it
/// has to be in `poll_timeout` or an embedder that sleeps until the next
/// deadline never wakes for it.
///
/// Only timers are driven here: time moves to whatever `poll_timeout`
/// returns. The client's periodic feedback timer fires every 100 ms, so if
/// the handshake deadline were missing from `poll_timeout` the loss would
/// still be noticed, but at the next feedback tick, not at the deadline.
/// The assertion on *when* it fires is what tells those apart.
#[test]
fn a_server_that_never_answers_the_connect_times_out_at_the_deadline() {
    let mut server = admitting_server();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        indices_raw_enabled: true,
        supports_h264: false,
        display: None,
    };
    let base = Instant::now();
    // Built at 0, connected at an odd offset: the core's feedback timer is
    // anchored at construction and ticks every 100 ms, and the CONNECT
    // deadline must not happen to land on one of those ticks, or the test
    // could not tell the deadline from a tick.
    let mut client = ClientNet::new(cfg, 0).expect("ClientNet::new");
    let mut now_us = 33_333u64;
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");

    // QUIC up, CONNECT sent, and nothing on the server side answers it (a
    // bare `QuicServer`, no `WebTransportServer`).
    let mut events = Vec::new();
    let mut connected_at = None;
    for _ in 0..64 {
        pump(&mut client, &mut server, base, &mut now_us, 1);
        events.extend(client.take_events());
        if events.contains(&ClientNetEvent::Connected) {
            // `pump` advanced the clock after the step that delivered it.
            connected_at = Some(now_us - 1_000);
            break;
        }
    }
    let connected_at = connected_at.expect("QUIC handshake completes");
    assert!(
        !events.contains(&ClientNetEvent::SessionReady),
        "the server must not have answered: {events:?}"
    );
    let deadline = connected_at + CONNECT_TIMEOUT_US;

    let mut lost_at = None;
    for _ in 0..500 {
        let t = client.poll_timeout().expect("timers are armed");
        now_us = t.max(now_us + 1);
        client.on_timeout(now_us);
        let now = base + std::time::Duration::from_micros(now_us);
        shuttle(&mut client, &mut server, now, now_us);
        let evs = client.take_events();
        let lost = lost_reasons(&evs);
        if !lost.is_empty() {
            assert_eq!(lost.len(), 1, "exactly one ConnectionLost: {evs:?}");
            assert!(lost[0].contains("timed out"), "reason: {}", lost[0]);
            lost_at = Some(now_us);
            // The server is told, not left to its idle timeout. Read its
            // events now: its draining connection is dropped soon after.
            let mut server_saw_close = false;
            while let Some((_, ev)) = server.poll_events() {
                if let quinn_proto::Event::ConnectionLost { reason } = ev {
                    server_saw_close = reason.to_string().contains("connect timeout");
                }
            }
            assert!(server_saw_close, "the server saw the CONNECTION_CLOSE");
            break;
        }
        assert!(
            now_us < deadline + 1_000_000,
            "time ran a second past the deadline with no ConnectionLost"
        );
    }
    let lost_at = lost_at.expect("ConnectionLost was reported");
    assert!(
        lost_at >= deadline,
        "fired {} us early",
        deadline - lost_at.min(deadline)
    );
    assert!(
        lost_at <= deadline + 5_000,
        "fired {} us after the deadline: the deadline is not in poll_timeout",
        lost_at - deadline
    );
    assert!(!client.is_connected());

    // Reported once.
    for _ in 0..20 {
        now_us += 50_000;
        client.on_timeout(now_us);
    }
    assert!(lost_reasons(&client.take_events()).is_empty());
}

/// Control for the test above: a server that does answer is not timed out,
/// however long the session then runs.
#[test]
fn an_answered_connect_is_not_timed_out() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    let _ = client.take_events();
    let end = now_us + CONNECT_TIMEOUT_US + 2_000_000;
    while now_us < end {
        now_us += 100_000;
        client.on_timeout(now_us);
        common::pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 4);
        assert!(
            lost_reasons(&client.take_events()).is_empty(),
            "an accepted session was reported lost at {now_us}"
        );
    }
    assert!(client.is_connected());
}

/// The CONNECT stream (the client's first bidi stream) as the server sees it.
fn connect_stream() -> quinn_proto::StreamId {
    quinn_proto::StreamId::new(quinn_proto::Side::Client, quinn_proto::Dir::Bi, 0)
}

/// Accept the CONNECT stream on a bare `QuicServer` (the one that has no
/// `WebTransportServer` doing it), so the test can write on it.
fn accept_connect_stream(server: &mut QuicServer) {
    let conn = server.connections.values_mut().next().expect("server conn");
    assert_eq!(
        conn.streams().accept(quinn_proto::Dir::Bi),
        Some(connect_stream()),
        "the client's CONNECT stream is waiting to be accepted"
    );
}

/// An encoded `200` CONNECT response.
fn ok_response() -> Vec<u8> {
    let mut buf = bytes::BytesMut::new();
    web_transport_proto::ConnectResponse::OK
        .encode(&mut buf)
        .expect("encode");
    buf.to_vec()
}

/// Shuttle for `steps` ms of virtual time with no WebTransport server behind
/// the QUIC one, collecting what the client reports and what the server's
/// connection raises (read as it happens: a closed connection is dropped soon
/// after).
fn run_collecting(
    client: &mut ClientNet,
    server: &mut QuicServer,
    base: Instant,
    now_us: &mut u64,
    steps: usize,
) -> (Vec<ClientNetEvent>, Vec<String>) {
    let (mut client_events, mut server_lost) = (Vec::new(), Vec::new());
    for _ in 0..steps {
        let now = base + std::time::Duration::from_micros(*now_us);
        shuttle(client, server, now, *now_us);
        client_events.extend(client.take_events());
        while let Some((_, ev)) = server.poll_events() {
            if let quinn_proto::Event::ConnectionLost { reason } = ev {
                server_lost.push(reason.to_string());
            }
        }
        *now_us += 1_000;
    }
    (client_events, server_lost)
}

/// A client whose QUIC handshake is done and whose CONNECT sits unanswered at
/// a bare `QuicServer`.
fn unanswered_connect() -> (ClientNet, QuicServer, Instant, u64) {
    let server = admitting_server();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        indices_raw_enabled: true,
        supports_h264: false,
        display: None,
    };
    let mut server = server;
    let base = Instant::now();
    let mut client = ClientNet::new(cfg, 0).expect("ClientNet::new");
    let mut now_us = 33_333u64;
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    let mut events = Vec::new();
    for _ in 0..64 {
        pump(&mut client, &mut server, base, &mut now_us, 1);
        events.extend(client.take_events());
        if events.contains(&ClientNetEvent::Connected) {
            // Let the SETTINGS and CONNECT streams reach the server.
            pump(&mut client, &mut server, base, &mut now_us, 8);
            let _ = client.take_events();
            return (client, server, base, now_us);
        }
    }
    panic!("QUIC handshake did not complete: {events:?}");
}

/// Bytes the server writes on the CONNECT stream after the 200 must not make
/// the client announce the session again (a second `SessionReady`, and with
/// it a second `Connected` in the native net thread). The extra bytes are a
/// second, complete 200: the old code kept the first response in its buffer
/// and decoded it again on any later read.
#[test]
fn bytes_after_the_accept_do_not_report_the_session_again() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    let _ = client.take_events();
    let conn = server.connections.values_mut().next().expect("server conn");
    conn.send_stream(connect_stream())
        .write(&ok_response())
        .expect("server writes after the 200");
    common::pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 16);
    let events = client.take_events();
    assert!(
        !events.contains(&ClientNetEvent::SessionReady),
        "SessionReady reported again: {events:?}"
    );
    assert!(lost_reasons(&events).is_empty(), "{events:?}");
    assert!(client.is_connected());
}

/// The WebTransport draft: a FIN on the CONNECT stream ends the session. The
/// host is told, and the connection really ends: the client stops, the server
/// is told why, and nothing is reported a second time when the QUIC
/// connection would have timed out.
#[test]
fn a_fin_on_the_connect_stream_after_the_accept_ends_the_session() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    let _ = client.take_events();
    let conn = server.connections.values_mut().next().expect("server conn");
    conn.send_stream(connect_stream())
        .finish()
        .expect("server finishes the CONNECT stream");
    // Shuttle only: the server's WebTransport state machine has nothing to do.
    let _ = &mut wt;
    let (events, server_lost) = run_collecting(&mut client, &mut server, base, &mut now_us, 50);
    assert_eq!(
        lost_reasons(&events),
        vec!["session stream closed"],
        "{events:?}"
    );
    assert!(!client.is_connected());
    assert!(
        server_lost
            .iter()
            .any(|r| r.contains("session stream closed")),
        "the server was told why: {server_lost:?}"
    );
    // Well past quinn's 30 s idle timeout: still just the one report.
    now_us += 40_000_000;
    client.on_timeout(now_us);
    client.on_timeout(now_us + 1_000);
    assert!(lost_reasons(&client.take_events()).is_empty());
}

/// The FIN and the 200 can arrive in one read, and then no further readable
/// event is guaranteed: the session is announced and ended in one go.
#[test]
fn a_fin_in_the_same_read_as_the_accept_still_ends_the_session() {
    let (mut client, mut server, base, mut now_us) = unanswered_connect();
    accept_connect_stream(&mut server);
    let conn = server.connections.values_mut().next().expect("server conn");
    let mut stream = conn.send_stream(connect_stream());
    stream.write(&ok_response()).expect("200");
    stream.finish().expect("fin");
    let (events, server_lost) = run_collecting(&mut client, &mut server, base, &mut now_us, 50);
    let ready = events
        .iter()
        .position(|e| *e == ClientNetEvent::SessionReady);
    let lost = events
        .iter()
        .position(|e| matches!(e, ClientNetEvent::ConnectionLost { .. }));
    assert!(
        matches!((ready, lost), (Some(r), Some(l)) if r < l),
        "SessionReady then ConnectionLost: {events:?}"
    );
    assert_eq!(lost_reasons(&events), vec!["session stream closed"]);
    assert!(!client.is_connected());
    assert!(
        server_lost
            .iter()
            .any(|r| r.contains("session stream closed")),
        "{server_lost:?}"
    );
}

/// A FIN on the CONNECT stream before any answer is a failed handshake,
/// reported once, not an endless wait. The connection ends with it, so
/// quinn's idle timeout does not report it a second time half a minute later.
#[test]
fn a_fin_before_any_response_is_a_failed_handshake() {
    let (mut client, mut server, base, mut now_us) = unanswered_connect();
    accept_connect_stream(&mut server);
    let conn = server.connections.values_mut().next().expect("server conn");
    conn.send_stream(connect_stream()).finish().expect("fin");
    let (events, server_lost) = run_collecting(&mut client, &mut server, base, &mut now_us, 50);
    assert_eq!(lost_reasons(&events).len(), 1, "{events:?}");
    assert!(!events.contains(&ClientNetEvent::SessionReady));
    assert!(!client.is_connected());
    assert!(!server_lost.is_empty(), "the server was told");
    now_us += 40_000_000;
    client.on_timeout(now_us);
    client.on_timeout(now_us + 1_000);
    assert!(lost_reasons(&client.take_events()).is_empty());
}

/// A refusal (here a 403, as the real server sends to a peer it turns away)
/// is reported once and ends the connection, the same as every other way the
/// handshake can fail.
#[test]
fn a_rejection_is_reported_once_and_ends_the_connection() {
    let (mut client, mut server, base, mut now_us) = unanswered_connect();
    accept_connect_stream(&mut server);
    let mut buf = bytes::BytesMut::new();
    web_transport_proto::ConnectResponse::new(web_transport_proto::http::StatusCode::FORBIDDEN)
        .encode(&mut buf)
        .expect("encode");
    let conn = server.connections.values_mut().next().expect("server conn");
    let mut stream = conn.send_stream(connect_stream());
    stream.write(&buf).expect("403");
    stream.finish().expect("fin");
    let (events, server_lost) = run_collecting(&mut client, &mut server, base, &mut now_us, 50);
    let lost = lost_reasons(&events);
    assert_eq!(lost.len(), 1, "{events:?}");
    assert!(lost[0].contains("403"), "{lost:?}");
    assert!(!client.is_connected());
    assert!(!server_lost.is_empty(), "the server was told");
    now_us += 40_000_000;
    client.on_timeout(now_us);
    client.on_timeout(now_us + 1_000);
    assert!(lost_reasons(&client.take_events()).is_empty());
}

/// A reset of the CONNECT stream after the 200 ends the session like a FIN.
/// This goes through quinn's real `ReadError::Reset`, not the state
/// function's own test.
#[test]
fn a_reset_of_the_connect_stream_after_the_accept_ends_the_session() {
    let (mut client, mut server, base, mut now_us) = unanswered_connect();
    accept_connect_stream(&mut server);
    let conn = server.connections.values_mut().next().expect("server conn");
    conn.send_stream(connect_stream())
        .write(&ok_response())
        .expect("200");
    // The 200 is read first: a reset discards what was not yet delivered.
    let (events, _) = run_collecting(&mut client, &mut server, base, &mut now_us, 20);
    assert!(events.contains(&ClientNetEvent::SessionReady), "{events:?}");
    let conn = server.connections.values_mut().next().expect("server conn");
    conn.send_stream(connect_stream())
        .reset(quinn_proto::VarInt::from_u32(7))
        .expect("reset");
    let (events, server_lost) = run_collecting(&mut client, &mut server, base, &mut now_us, 50);
    assert_eq!(
        lost_reasons(&events),
        vec!["session stream closed"],
        "{events:?}"
    );
    assert!(!client.is_connected());
    assert!(!server_lost.is_empty(), "the server was told");
}

/// A client woken only after quinn's own idle timeout (a suspended laptop)
/// has two reasons to report the connection lost: quinn's, and the CONNECT
/// deadline. It must report it once.
#[test]
fn a_wake_up_past_both_deadlines_reports_the_loss_once() {
    let (mut client, mut server, base, mut now_us) = unanswered_connect();
    now_us += 35_000_000;
    client.on_timeout(now_us);
    let now = base + std::time::Duration::from_micros(now_us);
    shuttle(&mut client, &mut server, now, now_us);
    client.on_timeout(now_us + 1_000);
    let events = client.take_events();
    assert_eq!(lost_reasons(&events).len(), 1, "{events:?}");
}
