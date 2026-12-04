// SPDX-License-Identifier: AGPL-3.0-or-later
//! A session that ends holding a key or button down must not leave it down
//! on the operator's desktop. The bridge tracks what the live session holds
//! (`HeldInput`) and releases it through the injector when that session ends:
//! on its loss, and on a takeover (where `last_hello_from` has already moved
//! to the newcomer by the time the incumbent is evicted).
//!
//! Review 2026-11-25, AV-4.

use super::*;
use crate::transport::client_caps::{ClientCapabilities, HelloMsg};
use crate::transport::input_inject::InputInjector;
use std::sync::Mutex;
use tokio::net::UnixStream;

const CONTROL_L: u32 = 0xffe3;
const SHIFT_L: u32 = 0xffe1;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Key(u32, bool),
    Button(u8, bool),
    Other,
}

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<Call>>,
}

impl Recorder {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

impl InputInjector for Recorder {
    fn pointer_move(&self, _: i16, _: i16) {
        self.calls.lock().unwrap().push(Call::Other);
    }
    fn pointer_button(&self, _: i16, _: i16, button: u8, down: bool) {
        self.calls.lock().unwrap().push(Call::Button(button, down));
    }
    fn wheel(&self, _: i16, _: i16) {
        self.calls.lock().unwrap().push(Call::Other);
    }
    fn key(&self, keysym: u32, down: bool) {
        self.calls.lock().unwrap().push(Call::Key(keysym, down));
    }
}

fn hello() -> HelloMsg {
    HelloMsg {
        caps: ClientCapabilities {
            indices_raw_enabled: false,
            supports_h264: false,
            h264_acked_ref: false,
        },
    }
}

fn key_down(keysym: u32) -> Vec<u8> {
    let mut v = vec![0x05, 0x04];
    v.extend_from_slice(&keysym.to_be_bytes());
    v
}

fn button(button: u8, down: bool) -> Vec<u8> {
    vec![0x05, 0x02, 0x00, 0x0a, 0x00, 0x14, button, u8::from(down)]
}

async fn bridge_with(handles: &[ConnectionHandle]) -> (IoBridge, Arc<Recorder>) {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
    for &h in handles {
        bridge
            .sessions
            .wt_sessions
            .insert(h, WebTransportServer::default());
    }
    let rec = Arc::new(Recorder::default());
    bridge.host.input_injector = Some(rec.clone() as Arc<dyn InputInjector>);
    (bridge, rec)
}

/// Make `h` live and have it press Control and button 1.
fn hold_control_and_button(bridge: &mut IoBridge, h: ConnectionHandle) {
    bridge.apply_hello(h, hello());
    bridge.dispatch_feedback_bytes(h, &key_down(CONTROL_L));
    bridge.dispatch_feedback_bytes(h, &button(1, true));
}

#[tokio::test]
async fn live_session_loss_releases_held_input() {
    let a = ConnectionHandle(0);
    let (mut bridge, rec) = bridge_with(&[a]).await;
    hold_control_and_button(&mut bridge, a);
    assert_eq!(
        rec.calls(),
        vec![Call::Key(CONTROL_L, true), Call::Button(1, true)],
        "premise: the injector saw the presses and nothing else"
    );

    bridge.on_connection_gone(a, "test");

    assert_eq!(
        rec.calls()[2..],
        [Call::Key(CONTROL_L, false), Call::Button(1, false)],
        "keys are released before buttons"
    );
}

#[tokio::test]
async fn takeover_releases_the_incumbents_held_input() {
    let (a, b) = (ConnectionHandle(0), ConnectionHandle(1));
    let (mut bridge, rec) = bridge_with(&[a, b]).await;
    bridge.apply_hello(a, hello());
    bridge.dispatch_feedback_bytes(a, &key_down(SHIFT_L));

    // The first takeover is not rate-limited.
    bridge.apply_hello(b, hello());

    assert!(bridge.is_live(b), "premise: the takeover happened");
    assert_eq!(
        rec.calls(),
        vec![Call::Key(SHIFT_L, true), Call::Key(SHIFT_L, false)],
        "the incumbent's Shift is released by the takeover"
    );
}

#[tokio::test]
async fn non_live_connection_loss_releases_nothing() {
    let (a, c) = (ConnectionHandle(0), ConnectionHandle(2));
    let (mut bridge, rec) = bridge_with(&[a, c]).await;
    hold_control_and_button(&mut bridge, a);
    let before = rec.calls();

    // A connection that never sent HELLO goes away.
    bridge.on_connection_gone(c, "test");

    assert_eq!(rec.calls(), before, "the live session's input stays down");
    assert!(bridge.is_live(a));
}

#[tokio::test]
async fn refused_takeover_releases_nothing() {
    let (a, b, c) = (
        ConnectionHandle(0),
        ConnectionHandle(1),
        ConnectionHandle(2),
    );
    let (mut bridge, rec) = bridge_with(&[a, b, c]).await;
    bridge.apply_hello(a, hello());
    bridge.apply_hello(b, hello()); // allowed, stamps last_takeover_at
    bridge.dispatch_feedback_bytes(b, &key_down(CONTROL_L));
    let before = rec.calls();

    // An immediate second takeover is refused and the newcomer closed.
    bridge.apply_hello(c, hello());

    assert!(bridge.is_live(b), "premise: the incumbent is untouched");
    assert_eq!(
        rec.calls(),
        before,
        "a refused takeover must not release the incumbent's key"
    );
}

#[tokio::test]
async fn a_released_session_leaves_nothing_for_the_next_one_to_release() {
    let (a, b) = (ConnectionHandle(0), ConnectionHandle(1));
    let (mut bridge, rec) = bridge_with(&[a, b]).await;
    hold_control_and_button(&mut bridge, a);
    bridge.on_connection_gone(a, "test");
    let after_release = rec.calls().len();

    bridge.apply_hello(b, hello());
    bridge.on_connection_gone(b, "test");

    assert_eq!(
        rec.calls().len(),
        after_release,
        "the release happens once, not again for the next session"
    );
}

#[tokio::test]
async fn without_an_injector_nothing_is_tracked_or_released() {
    let a = ConnectionHandle(0);
    let (mut bridge, _rec) = bridge_with(&[a]).await;
    bridge.host.input_injector = None;
    bridge.apply_hello(a, hello());
    bridge.dispatch_feedback_bytes(a, &key_down(CONTROL_L));

    bridge.on_connection_gone(a, "test");

    // Attached afterwards, the injector must not be handed a release for a
    // press it never saw.
    let rec = Arc::new(Recorder::default());
    bridge.host.input_injector = Some(rec.clone() as Arc<dyn InputInjector>);
    bridge.release_held_input();
    assert!(rec.calls().is_empty());
}

#[tokio::test]
async fn a_repeated_hello_from_the_live_session_releases_nothing() {
    let a = ConnectionHandle(0);
    let (mut bridge, rec) = bridge_with(&[a]).await;
    hold_control_and_button(&mut bridge, a);
    let before = rec.calls();

    // The live session says HELLO again (not a takeover): it still holds
    // what it holds.
    bridge.apply_hello(a, hello());

    assert_eq!(rec.calls(), before);
    assert!(bridge.is_live(a));
}

#[tokio::test]
async fn the_event_loop_ending_releases_what_the_live_session_holds() {
    let a = ConnectionHandle(0);
    let (ours, peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
    bridge
        .sessions
        .wt_sessions
        .insert(a, WebTransportServer::default());
    let rec = Arc::new(Recorder::default());
    bridge.host.input_injector = Some(rec.clone() as Arc<dyn InputInjector>);
    hold_control_and_button(&mut bridge, a);
    assert_eq!(rec.calls().len(), 2, "premise: two presses, no release");

    let run = tokio::spawn(async move { bridge.run().await });
    drop(peer); // EOF from ghostbridge ends the loop
    tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .expect("run() returns on EOF")
        .expect("no panic")
        .expect("clean exit");

    assert_eq!(
        rec.calls()[2..],
        [Call::Key(CONTROL_L, false), Call::Button(1, false)]
    );
}
