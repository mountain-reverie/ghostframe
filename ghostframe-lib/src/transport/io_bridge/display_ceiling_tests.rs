// SPDX-License-Identifier: AGPL-3.0-or-later
//! `DisplayController::ceiling()` is a synchronous round trip to the X
//! server. It is asked once per *applied* mode, when the debounce fires, not
//! once per DisplayMode message: a resize drag sends dozens a second, and
//! each used to block the event loop on that round trip.
//!
//! Review 2026-11-25, AV-3 (the DisplayMode half).

use super::*;
use crate::transport::display::{DisplayController, DisplayError, DisplayModeMsg};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::net::UnixStream;

/// A controller that counts `ceiling()` calls and records `set_output`.
struct CountingController {
    ceiling: (u16, u16),
    ceiling_calls: AtomicUsize,
    outputs: Mutex<Vec<(u16, u16, u16)>>,
}

impl CountingController {
    fn new(ceiling: (u16, u16)) -> Self {
        Self {
            ceiling,
            ceiling_calls: AtomicUsize::new(0),
            outputs: Mutex::new(Vec::new()),
        }
    }
}

impl DisplayController for CountingController {
    fn ceiling(&self) -> (u16, u16) {
        self.ceiling_calls.fetch_add(1, Ordering::SeqCst);
        self.ceiling
    }

    fn set_output(&self, width: u16, height: u16, scale_milli: u16) -> Result<(), DisplayError> {
        self.outputs
            .lock()
            .unwrap()
            .push((width, height, scale_milli));
        Ok(())
    }
}

fn mode_bytes(width: u16, height: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    DisplayModeMsg { width, height }.encode(&mut buf);
    buf
}

async fn live_bridge(ctl: Arc<CountingController>) -> (IoBridge, ConnectionHandle) {
    let (ours, _peer) = UnixStream::pair().expect("pair");
    let server = QuicServer::new().expect("server");
    let mut bridge = IoBridge::new_with_stream_for_test(ours, server);
    let handle = ConnectionHandle(0);
    bridge
        .sessions
        .wt_sessions
        .insert(handle, WebTransportServer::default());
    bridge.sessions.last_hello_from = Some(handle);
    bridge.host.display_controller = Some(ctl as Arc<dyn DisplayController>);
    (bridge, handle)
}

#[tokio::test]
async fn display_mode_requests_query_the_ceiling_once_per_apply() {
    let ctl = Arc::new(CountingController::new((4096, 2160)));
    let (mut bridge, handle) = live_bridge(ctl.clone()).await;

    // A resize drag: 50 requests, each above the ceiling, the last the one
    // the user settled on.
    for i in 0..50u16 {
        bridge.dispatch_feedback_bytes(handle, &mode_bytes(8000 + i, 5000 + i));
    }
    assert_eq!(
        ctl.ceiling_calls.load(Ordering::SeqCst),
        0,
        "dispatching a DisplayMode must not query the controller"
    );
    assert!(
        bridge.host.pending_display_mode.is_some(),
        "premise: the requests were stored, not dropped"
    );

    // Any time past the deadline: the real clock stamped it at dispatch.
    bridge.host.on_timeout(u64::MAX);

    assert_eq!(
        ctl.ceiling_calls.load(Ordering::SeqCst),
        1,
        "one ceiling query for the one applied mode"
    );
    assert_eq!(
        *ctl.outputs.lock().unwrap(),
        vec![(4096, 2160, DEFAULT_SCALE_MILLI)],
        "set_output receives the clamped size, not the raw request"
    );
}

#[tokio::test]
async fn a_request_before_the_deadline_asks_nothing() {
    let ctl = Arc::new(CountingController::new((4096, 2160)));
    let (mut bridge, handle) = live_bridge(ctl.clone()).await;
    bridge.dispatch_feedback_bytes(handle, &mode_bytes(1280, 800));

    bridge.host.on_timeout(0);

    assert_eq!(ctl.ceiling_calls.load(Ordering::SeqCst), 0);
    assert!(ctl.outputs.lock().unwrap().is_empty());
    assert!(
        bridge.host.pending_display_mode.is_some(),
        "still pending: the debounce has not elapsed"
    );
}
