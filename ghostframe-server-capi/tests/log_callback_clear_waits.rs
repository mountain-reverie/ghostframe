// SPDX-License-Identifier: AGPL-3.0-or-later
//! `gf_log_clear_callback` waits for the callbacks running on other threads,
//! and callbacks on several threads run at once. Own binary, so that it has
//! the process-global subscriber to itself (see `log_callback.rs`); its steps
//! share the global, so they run in a fixed order.

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Barrier, Mutex};
use std::time::Duration;

/// Long enough that only a hang exceeds it.
const GENEROUS: Duration = Duration::from_secs(60);

/// How long a clear that must be waiting is given to wrongly return. A clear
/// that returns early fails the test at once; a slow machine can only make
/// the test miss that, never fail.
const SETTLE: Duration = Duration::from_millis(300);

static ENTERED: Mutex<Option<Sender<()>>> = Mutex::new(None);
static RELEASE: Mutex<Option<Receiver<()>>> = Mutex::new(None);
static PAIR: Mutex<Option<&'static Barrier>> = Mutex::new(None);
static CALLS: AtomicUsize = AtomicUsize::new(0);
static BLOCKED_CALL_RETURNED: AtomicBool = AtomicBool::new(false);

/// `pair` waits for another thread inside the callback at the same time;
/// `block` tells the test it is inside, then waits until the test lets it go.
unsafe extern "C" fn steering_callback(
    _user_data: *mut c_void,
    _level: u32,
    _target: *const c_char,
    message: *const c_char,
) {
    CALLS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: the library passes a NUL-terminated string valid during the call.
    let message = unsafe { CStr::from_ptr(message) }.to_str().unwrap();
    match message {
        "pair" => {
            let barrier = PAIR.lock().unwrap().unwrap();
            barrier.wait();
        }
        "block" => {
            let entered = ENTERED.lock().unwrap().take().unwrap();
            let release = RELEASE.lock().unwrap().take().unwrap();
            entered.send(()).unwrap();
            release.recv_timeout(GENEROUS).unwrap();
            BLOCKED_CALL_RETURNED.store(true, Ordering::SeqCst);
        }
        _ => {}
    }
}

#[test]
fn callbacks_run_concurrently_and_clear_waits_for_them() {
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(steering_callback), std::ptr::null_mut(), 3),
        0
    );

    // Two threads inside the callback at once: each waits for the other.
    let barrier: &'static Barrier = Box::leak(Box::new(Barrier::new(2)));
    *PAIR.lock().unwrap() = Some(barrier);
    let (done_tx, done_rx) = channel();
    for _ in 0..2 {
        let done = done_tx.clone();
        std::thread::spawn(move || {
            tracing::info!(target: "gf_wait", "pair");
            done.send(()).unwrap();
        });
    }
    for _ in 0..2 {
        done_rx
            .recv_timeout(GENEROUS)
            .expect("records on two threads must run the callback at the same time");
    }

    // A clear called while a callback runs returns only after it did.
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *ENTERED.lock().unwrap() = Some(entered_tx);
    *RELEASE.lock().unwrap() = Some(release_rx);
    let logger = std::thread::spawn(|| tracing::info!(target: "gf_wait", "block"));
    entered_rx.recv_timeout(GENEROUS).unwrap();

    let (starting_tx, starting_rx) = channel();
    let (cleared_tx, cleared_rx) = channel();
    let clearer = std::thread::spawn(move || {
        starting_tx.send(()).unwrap();
        let rc = ghostframe::gf_log_clear_callback();
        cleared_tx
            .send((rc, BLOCKED_CALL_RETURNED.load(Ordering::SeqCst)))
            .unwrap();
    });
    starting_rx.recv_timeout(GENEROUS).unwrap();
    assert!(
        cleared_rx.recv_timeout(SETTLE).is_err(),
        "clear returned while the callback was still running"
    );

    release_tx.send(()).unwrap();
    let (rc, callback_had_returned) = cleared_rx.recv_timeout(GENEROUS).unwrap();
    assert_eq!(rc, 0);
    assert!(callback_had_returned);
    logger.join().unwrap();
    clearer.join().unwrap();

    let calls = CALLS.load(Ordering::SeqCst);
    tracing::info!(target: "gf_wait", "after the clear");
    assert_eq!(CALLS.load(Ordering::SeqCst), calls);
}
