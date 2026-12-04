// SPDX-License-Identifier: AGPL-3.0-or-later
//! Bridge state is on tokio's clock. `session_started_at`, `last_disconnect_at`
//! and `last_takeover_at` are all stamped with `now_std()`, so `session_secs`,
//! `gap_secs` and the stats `uptime_s` follow virtual time in the browserless
//! scenes and are identical in production. A wall-clock stamp read ~0 under a
//! paused clock (and, mixed with a virtual one, could compare nonsense).
//!
//! Review 2026-11-25, LD-9.

use super::*;
use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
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

fn bridge_with(handles: &[ConnectionHandle]) -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut b = IoBridge::new_with_stream_for_test(ours, server);
    for &h in handles {
        b.sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
        b.on_connection_established(h);
    }
    b
}

/// The stamp is the bridge clock's reading, not the wall clock's: under a
/// paused clock the two differ, and `uptime_s` is the virtual 10 s.
#[tokio::test(start_paused = true)]
async fn a_session_stamp_is_on_the_bridge_clock_and_uptime_follows_virtual_time() {
    let h = ConnectionHandle(1);
    let mut b = bridge_with(&[h]);
    b.apply_hello(h, hello());
    assert_eq!(b.sessions.session_started_at, Some(now_std()));

    tokio::time::advance(Duration::from_secs(10)).await;
    let uptime = b.stats_inputs(h).uptime_s;
    assert!(
        (uptime - 10.0).abs() < 0.001,
        "uptime_s follows the paused clock: {uptime}"
    );
}

/// The spec's test: a session lasts 10 s of virtual time, and the
/// `connection lost` line says so. A wall clock reads ~0 here.
#[tokio::test(start_paused = true)]
async fn connection_lost_reports_session_secs_in_virtual_time() {
    let h = ConnectionHandle(2);
    let mut b = bridge_with(&[h]);
    b.apply_hello(h, hello());
    tokio::time::advance(Duration::from_secs(10)).await;
    let lines = crate::tracing_test_support::captured("ghostframe_lib=info", || {
        b.on_connection_gone(h, "test");
    });
    let line = lines
        .iter()
        .find(|l| l.message == "connection lost")
        .expect("the connection lost line");
    let secs = line.fields["session_secs"]
        .as_f64()
        .expect("session_secs is set for a live session");
    assert!((secs - 10.0).abs() < 0.01, "session_secs = {secs}");
    assert_eq!(b.sessions.last_disconnect_at, Some(now_std()));
}

/// The next connection reports the gap since the disconnect in virtual time,
/// from the same stamp.
#[tokio::test(start_paused = true)]
async fn connection_established_reports_gap_secs_in_virtual_time() {
    let (a, c) = (ConnectionHandle(5), ConnectionHandle(6));
    let mut b = bridge_with(&[a]);
    b.apply_hello(a, hello());
    b.on_connection_gone(a, "test");
    tokio::time::advance(Duration::from_secs(3)).await;
    b.sessions
        .wt_sessions
        .insert(c, WebTransportServer::default());
    let lines = crate::tracing_test_support::captured("ghostframe_lib=info", || {
        b.on_connection_established(c);
    });
    let line = lines
        .iter()
        .find(|l| l.message == "connection established")
        .expect("the connection established line");
    let gap = line.fields["gap_secs"].as_f64().expect("gap_secs is set");
    assert!((gap - 3.0).abs() < 0.01, "gap_secs = {gap}");
}

/// An eviction ends the session on the same clock.
#[tokio::test(start_paused = true)]
async fn the_eviction_stamp_is_on_the_bridge_clock() {
    let h = ConnectionHandle(7);
    let mut b = bridge_with(&[h]);
    b.apply_hello(h, hello());
    tokio::time::advance(Duration::from_secs(10)).await;
    b.evict_session(h, EvictionReason::DisplacedByNewSession);
    assert_eq!(b.sessions.last_disconnect_at, Some(now_std()));
    assert!(b.sessions.session_started_at.is_none());
}

/// The three `Option<Instant>` fields of one struct share one clock: a
/// takeover stamps `last_takeover_at` and `session_started_at` with the same
/// reading (they were on two clocks).
#[tokio::test(start_paused = true)]
async fn all_three_session_stamps_share_one_clock() {
    let (a, c) = (ConnectionHandle(3), ConnectionHandle(4));
    let mut b = bridge_with(&[a, c]);
    b.apply_hello(a, hello());
    tokio::time::advance(Duration::from_secs(60)).await;
    b.apply_hello(c, hello());
    assert_eq!(b.sessions.session_started_at, Some(now_std()));
    assert_eq!(b.sessions.last_takeover_at, Some(now_std()));
}
