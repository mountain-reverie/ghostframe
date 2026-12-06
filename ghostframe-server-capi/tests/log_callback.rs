// SPDX-License-Identifier: AGPL-3.0-or-later
//! `gf_log_set_callback` on the process-global subscriber. This binary has
//! one test, in its own process, so nothing else installs a subscriber and
//! no scoped dispatcher hides what the global path does.

use std::ffi::{c_char, c_void, CStr};
use std::sync::Mutex;

type Records = Mutex<Vec<(u32, String, String)>>;

static RECORDS: Records = Mutex::new(Vec::new());

/// Collects the record, after logging once more from inside the callback:
/// without the library's re-entrancy guard that recurses until the stack
/// overflows.
unsafe extern "C" fn relogging_callback(
    user_data: *mut c_void,
    level: u32,
    target: *const c_char,
    message: *const c_char,
) {
    tracing::info!(target: "gf_reentrant", "logged from inside the callback");
    // SAFETY: `user_data` is `&RECORDS` (see the test) and the library passes
    // NUL-terminated strings valid during the call.
    let (records, target, message) = unsafe {
        (
            &*user_data.cast::<Records>(),
            CStr::from_ptr(target),
            CStr::from_ptr(message),
        )
    };
    records.lock().unwrap().push((
        level,
        target.to_str().unwrap().to_owned(),
        message.to_str().unwrap().to_owned(),
    ));
}

#[test]
fn global_callback_delivers_filters_installs_once_and_drops_reentrant_records() {
    let user_data = std::ptr::addr_of!(RECORDS).cast_mut().cast::<c_void>();
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(relogging_callback), user_data, 3),
        0
    );

    tracing::info!(target: "gf_global", port = 443, "listening");
    tracing::debug!(target: "gf_global", "above the max level");
    tracing::error!(target: "gf_global", "failed");

    let got = RECORDS.lock().unwrap().clone();
    let expected = [
        (3, "gf_global", "listening port=443"),
        (1, "gf_global", "failed"),
    ];
    assert_eq!(got.len(), expected.len(), "records: {got:?}");
    for (record, (level, target, message)) in got.iter().zip(expected) {
        assert_eq!(
            (record.0, record.1.as_str(), record.2.as_str()),
            (level, target, message)
        );
    }

    assert_eq!(
        ghostframe::gf_log_set_callback(Some(relogging_callback), user_data, 3),
        -1
    );
}
