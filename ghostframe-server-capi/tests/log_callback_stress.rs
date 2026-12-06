// SPDX-License-Identifier: AGPL-3.0-or-later
//! Records on several threads while the callback is set and cleared over and
//! over: no call may reach a callback that is not the installed one, or any
//! callback while none is installed. Own binary, so that it has the
//! process-global subscriber to itself (see `log_callback.rs`). Bounded by
//! iterations, not by time.

use std::ffi::{c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CYCLES: usize = 300;
const LOGGERS: usize = 4;

/// The generation `user_data` the installed callback was given, `0` between a
/// clear and the next set.
static INSTALLED_GENERATION: AtomicUsize = AtomicUsize::new(0);
static CLEARED: AtomicBool = AtomicBool::new(true);
static VIOLATIONS: AtomicUsize = AtomicUsize::new(0);
static DELIVERED: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn checking_callback(
    user_data: *mut c_void,
    _level: u32,
    _target: *const c_char,
    _message: *const c_char,
) {
    DELIVERED.fetch_add(1, Ordering::SeqCst);
    let stale = user_data as usize != INSTALLED_GENERATION.load(Ordering::SeqCst);
    if stale || CLEARED.load(Ordering::SeqCst) {
        VIOLATIONS.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn no_callback_runs_outside_its_set_and_clear() {
    let stop = Arc::new(AtomicBool::new(false));
    let loggers: Vec<_> = (0..LOGGERS)
        .map(|_| {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    tracing::info!(target: "gf_stress", "record");
                }
            })
        })
        .collect();

    for generation in 1..=CYCLES {
        INSTALLED_GENERATION.store(generation, Ordering::SeqCst);
        CLEARED.store(false, Ordering::SeqCst);
        assert_eq!(
            ghostframe::gf_log_set_callback(Some(checking_callback), generation as *mut c_void, 3),
            0
        );
        std::thread::yield_now();
        assert_eq!(ghostframe::gf_log_clear_callback(), 0);
        CLEARED.store(true, Ordering::SeqCst);
    }

    stop.store(true, Ordering::SeqCst);
    for logger in loggers {
        logger.join().unwrap();
    }
    assert_eq!(VIOLATIONS.load(Ordering::SeqCst), 0);
    assert!(
        DELIVERED.load(Ordering::SeqCst) > 0,
        "the loggers never reached a callback"
    );
}
