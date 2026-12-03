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
        b.wt_sessions.insert(h, WebTransportServer::default());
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
    assert_eq!(b.session_started_at, Some(now_std()));

    tokio::time::advance(Duration::from_secs(10)).await;
    let uptime = b.stats_inputs(h).uptime_s;
    assert!(
        (uptime - 10.0).abs() < 0.001,
        "uptime_s follows the paused clock: {uptime}"
    );
}

/// The gap between a disconnect and the next HELLO is virtual time as well:
/// `last_disconnect_at` is the bridge clock's reading at the eviction.
#[tokio::test(start_paused = true)]
async fn the_disconnect_stamp_is_on_the_bridge_clock() {
    let h = ConnectionHandle(2);
    let mut b = bridge_with(&[h]);
    b.apply_hello(h, hello());
    tokio::time::advance(Duration::from_secs(10)).await;
    b.evict_session(h, EvictionReason::DisplacedByNewSession);
    assert_eq!(b.last_disconnect_at, Some(now_std()));
    let started_to_gone = b
        .last_disconnect_at
        .unwrap()
        .duration_since(now_std() - Duration::from_secs(10));
    assert_eq!(started_to_gone, Duration::from_secs(10));

    tokio::time::advance(Duration::from_secs(3)).await;
    let gap = now_std().saturating_duration_since(b.last_disconnect_at.unwrap());
    assert_eq!(gap, Duration::from_secs(3), "gap_secs is virtual time");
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
    assert_eq!(b.session_started_at, Some(now_std()));
    assert_eq!(b.last_takeover_at, Some(now_std()));
}
