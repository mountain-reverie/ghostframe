// SPDX-License-Identifier: AGPL-3.0-or-later
//! Every HELLO that starts a session after the first ever runs
//! `fire_session_reset`. The takeover rate limit only covers a HELLO that
//! displaces a live session; a connect, HELLO, close loop never displaces
//! anyone and used to force a full reset each time. A token bucket over
//! session starts bounds it.
//!

use super::session::{SESSION_START_BURST, SESSION_START_REFILL, StartBucket};
use super::*;
use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
use std::time::{Duration, Instant};
use tokio::net::UnixStream;

fn hello() -> HelloMsg {
    HelloMsg {
        caps: ClientCapabilities {
            supports_h264: false,
            input_echo: false,
        },
    }
}

async fn bridge_with(handles: &[ConnectionHandle]) -> IoBridge {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
    for &h in handles {
        bridge
            .sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
    }
    bridge
}

/// Take starts until the bucket refuses; how many it gave. Bounded, so a
/// bucket that never refuses fails the assertions instead of hanging.
fn drain(bucket: &mut StartBucket, now: Instant) -> u32 {
    (0..64).take_while(|_| bucket.take(now)).count() as u32
}

/// `apply_hello`, reporting whether it ran `fire_session_reset` (which sets
/// `force_dirty_frames`).
fn hello_ran_a_reset(bridge: &mut IoBridge, h: ConnectionHandle) -> bool {
    bridge.frame_path.force_dirty_frames = 0;
    bridge.apply_hello(h, hello());
    bridge.frame_path.force_dirty_frames != 0
}

#[test]
fn start_bucket_allows_the_burst_then_refills() {
    let t0 = Instant::now();
    let mut bucket = StartBucket::default();

    // The burst, all at one instant.
    for i in 0..SESSION_START_BURST {
        assert!(bucket.take(t0), "start {i} of the burst");
    }
    assert!(!bucket.take(t0), "the burst is spent");
    assert!(
        !bucket.take(t0),
        "a refusal takes nothing and refills nothing"
    );

    // Half a refill period earns half a start: not yet.
    assert!(!bucket.take(t0 + SESSION_START_REFILL / 2));
    // A whole period earns one, and only one.
    assert!(
        bucket.take(t0 + SESSION_START_REFILL),
        "one period, one start"
    );
    assert!(
        !bucket.take(t0 + SESSION_START_REFILL),
        "and no second one at the same instant"
    );
    assert!(bucket.take(t0 + SESSION_START_REFILL * 2), "another period");

    // A long idle refills to the burst and no further.
    let t2 = t0 + SESSION_START_REFILL * 1000;
    for i in 0..SESSION_START_BURST {
        assert!(bucket.take(t2), "start {i} after the idle");
    }
    assert!(!bucket.take(t2), "the cap is the burst, not the idle time");
}

/// The e2e hook: a bucket that starts empty refuses the first start it judges
/// no matter how long after creation that is, because its reference instant is
/// unset until that first `take` earns no refill (issue #525).
#[test]
fn an_empty_start_bucket_refuses_the_first_take_however_late() {
    let t0 = Instant::now();
    let mut bucket = StartBucket::empty();
    assert!(
        !bucket.take(t0 + SESSION_START_REFILL * 100),
        "no interval is credited before the first take"
    );
    // Only after that refused take does the clock start earning.
    assert!(!bucket.take(t0 + SESSION_START_REFILL * 100 + SESSION_START_REFILL / 2));
    assert!(bucket.take(t0 + SESSION_START_REFILL * 101));
}

#[tokio::test]
async fn an_empty_bucket_refuses_the_start_after_the_first_ever_session() {
    let handles: Vec<ConnectionHandle> = (0..2).map(ConnectionHandle).collect();
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
    bridge.sessions.session_starts = StartBucket::empty();
    for &h in &handles {
        bridge
            .sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
    }

    // The first session ever costs no token and is accepted as before.
    bridge.apply_hello(handles[0], hello());
    assert!(bridge.is_live(handles[0]));
    // The next start is the first one the empty bucket judges, and is refused.
    bridge.forget_session(handles[0]);
    bridge.apply_hello(handles[1], hello());
    assert!(!bridge.is_live(handles[1]), "the empty bucket refuses it");
}

#[test]
fn start_bucket_ignores_a_clock_that_goes_backwards() {
    let t0 = Instant::now() + Duration::from_secs(100);
    let mut bucket = StartBucket::default();
    // Spend the burst at t0.
    assert_eq!(drain(&mut bucket, t0), SESSION_START_BURST);
    // An earlier instant neither mints tokens (an absolute difference would
    // credit 10 s) nor moves the reference point back (which would credit
    // the same interval again later).
    assert!(!bucket.take(t0 - Duration::from_secs(10)));
    assert!(!bucket.take(t0), "back at t0: still nothing earned");
    // Half a period later: half a token, not the 10 s of the backwards step.
    assert!(!bucket.take(t0 + SESSION_START_REFILL / 2));
    assert!(bucket.take(t0 + SESSION_START_REFILL));
    assert!(!bucket.take(t0 + SESSION_START_REFILL));
}

#[tokio::test]
async fn a_reconnect_storm_is_cut_off_after_the_burst() {
    let handles: Vec<ConnectionHandle> = (0..10).map(ConnectionHandle).collect();
    let mut bridge = bridge_with(&handles).await;

    // The first session ever is not a reset and costs no token.
    assert!(!hello_ran_a_reset(&mut bridge, handles[0]));
    assert!(bridge.is_live(handles[0]));

    let mut resets = 0;
    for pair in handles.windows(2) {
        let (prev, h) = (pair[0], pair[1]);
        bridge.forget_session(prev); // the previous session leaves
        if hello_ran_a_reset(&mut bridge, h) {
            resets += 1;
            assert!(bridge.is_live(h), "a start that ran a reset is live");
        } else {
            assert!(!bridge.is_live(h), "a refused start is not live");
            assert_eq!(
                bridge.sessions.close_deadlines.get(&h).map(|d| d.code),
                Some(CLOSE_CODE_SESSION_START_RATE_LIMITED),
                "{h:?} is closed with the start-rate code"
            );
        }
    }

    assert_eq!(
        resets, SESSION_START_BURST as usize,
        "the burst's worth of resets ran, then every start was refused"
    );
    assert!(
        bridge.sessions.session_start_refusals as usize >= handles.len() - 1 - resets,
        "the refusals were counted"
    );
}

#[tokio::test]
async fn a_start_after_the_refill_is_served_again() {
    let (a, b, c) = (
        ConnectionHandle(0),
        ConnectionHandle(1),
        ConnectionHandle(2),
    );
    let mut bridge = bridge_with(&[a, b, c]).await;
    assert!(!hello_ran_a_reset(&mut bridge, a));
    // Spend the bucket two refill periods ago (the bucket reads the same
    // clock `apply_hello` does, so backdating its reference point is the same
    // as the time having passed).
    let past = now_std() - SESSION_START_REFILL - Duration::from_millis(50);
    drain(&mut bridge.sessions.session_starts, past);

    bridge.forget_session(a);
    assert!(
        hello_ran_a_reset(&mut bridge, b),
        "one period earned one start"
    );
    bridge.forget_session(b);
    assert!(
        !hello_ran_a_reset(&mut bridge, c),
        "and only one: the next is refused"
    );
}

#[tokio::test]
async fn a_refused_start_displaces_nobody_and_releases_nothing() {
    use crate::transport::input_inject::InputInjector;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<(u32, bool)>>);
    impl InputInjector for Recorder {
        fn pointer_move(&self, _: i16, _: i16) {}
        fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
        fn wheel(&self, _: i16, _: i16) {}
        fn key(&self, keysym: u32, down: bool) {
            self.0.lock().unwrap().push((keysym, down));
        }
    }

    let (a, b) = (ConnectionHandle(0), ConnectionHandle(1));
    let mut bridge = bridge_with(&[a, b]).await;
    let rec = Arc::new(Recorder::default());
    bridge.host.input_injector = Some(rec.clone() as Arc<dyn InputInjector>);
    bridge.apply_hello(a, hello());
    // The incumbent holds Control.
    bridge.dispatch_feedback_bytes(
        a,
        &test_input::input_bytes(test_input::InputEvent::KeyDown { keysym: 0xffe3 }),
    );
    assert_eq!(*rec.0.lock().unwrap(), vec![(0xffe3, true)], "premise");

    // The bucket is empty, but the takeover interval has not been touched:
    // the takeover rule passes, the start bucket refuses.
    let now = now_std();
    drain(&mut bridge.sessions.session_starts, now);
    assert!(
        bridge.sessions.last_takeover_at.is_none(),
        "premise: no takeover yet"
    );

    bridge.apply_hello(b, hello());

    assert!(bridge.is_live(a), "the incumbent is untouched");
    assert!(!bridge.is_live(b));
    assert_eq!(
        bridge.sessions.close_deadlines.get(&b).map(|d| d.code),
        Some(CLOSE_CODE_SESSION_START_RATE_LIMITED)
    );
    assert_eq!(
        *rec.0.lock().unwrap(),
        vec![(0xffe3, true)],
        "a refused start must not release the incumbent's Control"
    );
    assert!(
        bridge.sessions.last_takeover_at.is_none(),
        "a refused start is not a takeover and must not start the takeover interval"
    );
}

#[tokio::test]
async fn a_refused_takeover_spends_no_token() {
    let (a, b, c) = (
        ConnectionHandle(0),
        ConnectionHandle(1),
        ConnectionHandle(2),
    );
    let mut bridge = bridge_with(&[a, b, c]).await;
    bridge.apply_hello(a, hello());
    bridge.apply_hello(b, hello()); // an allowed takeover: one token
    bridge.apply_hello(c, hello()); // inside the takeover interval: refused
    assert!(bridge.is_live(b), "premise: the takeover was refused");
    assert_eq!(
        bridge.sessions.close_deadlines.get(&c).map(|d| d.code),
        Some(CLOSE_CODE_TAKEOVER_RATE_LIMITED),
        "premise: refused by the takeover rule, not the bucket"
    );

    let now = now_std();
    let left = drain(&mut bridge.sessions.session_starts, now);
    assert_eq!(
        left,
        SESSION_START_BURST - 1,
        "only the allowed takeover spent a token"
    );
}

#[tokio::test]
async fn the_first_session_and_a_repeated_hello_cost_no_token() {
    let a = ConnectionHandle(0);
    let mut bridge = bridge_with(&[a]).await;
    for _ in 0..(SESSION_START_BURST * 3) {
        bridge.apply_hello(a, hello());
    }
    assert!(bridge.is_live(a));
    let now = now_std();
    let left = drain(&mut bridge.sessions.session_starts, now);
    assert_eq!(left, SESSION_START_BURST, "no token was spent");
}

#[tokio::test]
async fn a_refused_connection_sending_more_hellos_changes_nothing() {
    let (a, b) = (ConnectionHandle(0), ConnectionHandle(1));
    let mut bridge = bridge_with(&[a, b]).await;
    bridge.apply_hello(a, hello());
    let now = now_std();
    drain(&mut bridge.sessions.session_starts, now);
    bridge.forget_session(a);
    bridge.apply_hello(b, hello());
    assert_eq!(
        bridge.sessions.session_start_refusals, 1,
        "premise: b was refused"
    );

    // A buffer of thousands of 2-byte HELLOs from the refused connection.
    for _ in 0..5000 {
        bridge.apply_hello(b, hello());
    }

    assert_eq!(
        bridge.sessions.session_start_refusals, 1,
        "one refusal, one count"
    );
    assert!(!bridge.is_live(b));
    assert_eq!(
        bridge.sessions.close_deadlines.get(&b).map(|d| d.code),
        Some(CLOSE_CODE_SESSION_START_RATE_LIMITED)
    );
}
