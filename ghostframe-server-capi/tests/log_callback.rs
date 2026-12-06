// SPDX-License-Identifier: AGPL-3.0-or-later
//! `gf_log_set_callback` and `gf_log_clear_callback` on the process-global
//! subscriber. This binary has one test, in its own process, so nothing else
//! installs a subscriber and no scoped dispatcher hides what the global path
//! does. Its steps share the global, so they run in a fixed order.

use std::ffi::{c_char, c_void, CStr};
use std::fmt;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::Mutex;

type Records = Mutex<Vec<(u32, String, String)>>;

static RECORDS: Records = Mutex::new(Vec::new());
static CLEARING_RECORDS: Records = Mutex::new(Vec::new());

/// What `gf_log_set_callback` returned inside `clearing_callback`.
static SET_FROM_CALLBACK: AtomicI32 = AtomicI32::new(i32::MIN);

/// What `gf_log_clear_callback` returned inside `clearing_callback`.
static CLEAR_FROM_CALLBACK: AtomicI32 = AtomicI32::new(i32::MIN);

fn push_record(records: &Records, level: u32, target: *const c_char, message: *const c_char) {
    // SAFETY: the library passes NUL-terminated strings valid during the call.
    let (target, message) = unsafe { (CStr::from_ptr(target), CStr::from_ptr(message)) };
    records.lock().unwrap().push((
        level,
        target.to_str().unwrap().to_owned(),
        message.to_str().unwrap().to_owned(),
    ));
}

/// Records, then tries to remove itself from inside the call.
unsafe extern "C" fn clearing_callback(
    user_data: *mut c_void,
    level: u32,
    target: *const c_char,
    message: *const c_char,
) {
    // SAFETY: `user_data` is `&CLEARING_RECORDS` (see the test).
    push_record(
        unsafe { &*user_data.cast::<Records>() },
        level,
        target,
        message,
    );
    CLEAR_FROM_CALLBACK.store(ghostframe::gf_log_clear_callback(), Ordering::SeqCst);
    SET_FROM_CALLBACK.store(
        ghostframe::gf_log_set_callback(Some(clearing_callback), std::ptr::null_mut(), 1),
        Ordering::SeqCst,
    );
}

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
    // SAFETY: `user_data` is `&RECORDS` (see the test).
    push_record(
        unsafe { &*user_data.cast::<Records>() },
        level,
        target,
        message,
    );
}

/// How many times a `Counted` was formatted.
static FORMATTED: AtomicUsize = AtomicUsize::new(0);

/// A field value that counts its formatting: a record that is refused must
/// not format it.
struct Counted;

impl fmt::Debug for Counted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        FORMATTED.fetch_add(1, Ordering::SeqCst);
        f.write_str("counted")
    }
}

/// One callsite, hit in every state: its level must be read again each time.
fn same_site() {
    tracing::warn!(target: "gf_site", "same site");
}

/// The records of `same_site` that reached either callback since the last call.
fn site_records() -> usize {
    [&RECORDS, &CLEARING_RECORDS]
        .into_iter()
        .flat_map(take)
        .filter(|record| record.1 == "gf_site")
        .count()
}

fn user_data_of(records: &'static Records) -> *mut c_void {
    std::ptr::from_ref(records).cast_mut().cast::<c_void>()
}

fn take(records: &Records) -> Vec<(u32, String, String)> {
    std::mem::take(&mut *records.lock().unwrap())
}

#[test]
fn global_callback_delivers_filters_clears_and_installs_again() {
    // Installed once: records arrive, filtered, re-entrant ones dropped.
    let first = user_data_of(&RECORDS);
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(relogging_callback), first, 3),
        0
    );

    tracing::info!(target: "gf_global", port = 443, "listening");
    tracing::debug!(target: "gf_global", "above the max level");
    tracing::error!(target: "gf_global", "failed");

    let got = take(&RECORDS);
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

    // No replacement while one is installed, even by another callback.
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(relogging_callback), first, 3),
        -1
    );
    let second = user_data_of(&CLEARING_RECORDS);
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(clearing_callback), second, 5),
        -1
    );
    tracing::debug!(target: "gf_global", "still the first at level 3");
    assert!(take(&RECORDS).is_empty());

    // Cleared: nothing arrives, and clearing again is fine.
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);
    tracing::error!(target: "gf_global", "after the clear");
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);
    assert!(take(&RECORDS).is_empty());

    // Set again with another callback and a more verbose level: it gets the
    // records the first one would have refused, and the first gets nothing.
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(clearing_callback), second, 5),
        0
    );
    tracing::trace!(target: "gf_global", "at the new level");
    let got = take(&CLEARING_RECORDS);
    assert_eq!(
        got,
        [(5, "gf_global".to_owned(), "at the new level".to_owned())]
    );
    assert!(take(&RECORDS).is_empty());

    // From inside its own callback a clear refuses and changes nothing.
    assert_eq!(CLEAR_FROM_CALLBACK.load(Ordering::SeqCst), -1);
    assert_eq!(SET_FROM_CALLBACK.load(Ordering::SeqCst), -1);
    tracing::info!(target: "gf_global", "still installed");
    assert_eq!(take(&CLEARING_RECORDS).len(), 1);

    // A lower level applies from the next set on.
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);
    assert_eq!(
        ghostframe::gf_log_set_callback(Some(relogging_callback), first, 1),
        0
    );
    tracing::warn!(target: "gf_global", "above the level of the third set");
    tracing::error!(target: "gf_global", "at it");
    let got = take(&RECORDS);
    assert_eq!(got, [(1, "gf_global".to_owned(), "at it".to_owned())]);
    assert!(take(&CLEARING_RECORDS).is_empty());
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);

    // One callsite, hit in every state, follows the level as it changes, and
    // a record that is refused never formats its fields.
    let set = |max_level| {
        assert_eq!(
            ghostframe::gf_log_set_callback(Some(relogging_callback), first, max_level),
            0
        );
    };
    assert_eq!(site_records(), 0);
    set(3);
    same_site();
    assert_eq!(site_records(), 1, "set at 3");
    tracing::debug!(target: "gf_site", value = ?Counted, "above the level");
    assert_eq!(FORMATTED.load(Ordering::SeqCst), 0);
    tracing::info!(target: "gf_site", value = ?Counted, "at the level");
    assert_eq!(FORMATTED.load(Ordering::SeqCst), 1);
    assert_eq!(site_records(), 1);

    assert_eq!(ghostframe::gf_log_clear_callback(), 0);
    same_site();
    tracing::error!(target: "gf_site", value = ?Counted, "after the clear");
    assert_eq!(site_records(), 0, "after the clear");
    assert_eq!(FORMATTED.load(Ordering::SeqCst), 1);

    set(1);
    same_site();
    assert_eq!(site_records(), 0, "set at 1");
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);

    set(5);
    same_site();
    assert_eq!(site_records(), 1, "set at 5");
    assert_eq!(ghostframe::gf_log_clear_callback(), 0);
}
