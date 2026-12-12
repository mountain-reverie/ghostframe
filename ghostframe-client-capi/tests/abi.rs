// SPDX-License-Identifier: MIT OR Apache-2.0

use ghostframe_client::*; // crate lib name is ghostframe_client

#[test]
fn null_arguments_are_rejected_not_dereferenced() {
    // SAFETY: null is the case under test. Each call checks its pointers
    // before any dereference; `&mut out` is a valid, writable out-pointer.
    unsafe {
        assert_eq!(
            gf_client_create(std::ptr::null(), std::ptr::null_mut()),
            gf_result::GF_ERR_INVALID
        );
        let mut out: *mut gf_client = std::ptr::null_mut();
        assert_eq!(
            gf_client_create(std::ptr::null(), &mut out),
            gf_result::GF_ERR_INVALID
        );
        assert_eq!(gf_client_event_fd(std::ptr::null()), -1);
    }
}

#[test]
fn a_wrong_struct_size_is_rejected() {
    // The forward-compatibility mechanism must actually work, or a future
    // ABI change silently reads garbage out of a shorter struct.
    // SAFETY: every field is an integer, a raw pointer or a struct of those,
    // so all-zero bytes are a valid value.
    let mut cfg: gf_client_config = unsafe { std::mem::zeroed() };
    cfg.struct_size = 4; // deliberately wrong
    let mut out: *mut gf_client = std::ptr::null_mut();
    // SAFETY: `cfg` is a full-size local and `out` a writable local, so even a
    // call that ignored the wrong size field would stay in bounds. The call
    // must refuse it.
    unsafe {
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_ERR_INVALID);
    }
}

#[test]
fn version_is_reported() {
    let (mut a, mut b, mut c) = (0u32, 0u32, 0u32);
    // SAFETY: all three are live, writable `u32` locals.
    unsafe { gf_version(&mut a, &mut b, &mut c) };
    assert!(a + b + c > 0, "version is all zeroes");
}

#[test]
fn result_strings_are_non_null_and_distinct() {
    let codes = [
        gf_result::GF_OK,
        gf_result::GF_AGAIN,
        gf_result::GF_ERR_INVALID,
        gf_result::GF_ERR_STATE,
        gf_result::GF_ERR_IO,
        gf_result::GF_ERR_GPU,
    ];
    let mut seen = std::collections::HashSet::new();
    for r in codes {
        // SAFETY: `gf_result_str` takes a plain integer and has no preconditions.
        let p = unsafe { gf_result_str(r as u32) };
        assert!(!p.is_null());
        // SAFETY: `p` is non-null (asserted) and points at a NUL-terminated
        // static string, which `gf_result_str` documents.
        let s = unsafe { std::ffi::CStr::from_ptr(p) }
            .to_str()
            .expect("utf8");
        assert!(seen.insert(s.to_string()), "duplicate string for {s}");
    }
}

#[test]
fn create_and_destroy_without_connecting_is_clean() {
    let host = std::ffi::CString::new("test").unwrap();
    let dir = std::ffi::CString::new("/tmp/gf-capi-test").unwrap();
    let key = std::ffi::CString::new("").unwrap();
    // SAFETY: every field is an integer, a raw pointer or a struct of those,
    // so all-zero bytes are a valid value.
    let mut cfg: gf_client_config = unsafe { std::mem::zeroed() };
    cfg.struct_size = size_of::<gf_client_config>() as u32;
    cfg.hostname = host.as_ptr();
    cfg.state_dir = dir.as_ptr();
    cfg.authkey = key.as_ptr();
    cfg.n_export_buffers = 3;
    let mut out: *mut gf_client = std::ptr::null_mut();
    // SAFETY: `cfg` is a fully initialised config of the size it declares; its
    // three strings (`host`, `dir`, `key`) are NUL-terminated and outlive the
    // block. `out` is writable; once `create` returns OK it is a live handle
    // that is used here only before the one `destroy`, which ends its life.
    unsafe {
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_OK);
        assert!(!out.is_null());
        assert!(gf_client_event_fd(out) >= 0);
        // Draining an idle client must report GF_AGAIN, not block or error.
        let mut ev: gf_event = std::mem::zeroed();
        ev.struct_size = size_of::<gf_event>() as u32;
        assert_eq!(gf_client_next_event(out, &mut ev), gf_result::GF_AGAIN);
        gf_client_destroy(out);
    }
}

#[test]
fn result_str_survives_a_value_that_is_not_a_gf_result() {
    // A C caller can hand over any integer; a Rust enum by value would make
    // that undefined behaviour.
    for bad in [6u32, 1000, u32::MAX] {
        // SAFETY: `gf_result_str` takes a plain integer and has no preconditions.
        let p = unsafe { gf_result_str(bad) };
        // SAFETY: it returns a non-null, NUL-terminated static string for any input.
        let s = unsafe { std::ffi::CStr::from_ptr(p) }.to_str().unwrap();
        assert_eq!(s, "GF_ERR_UNKNOWN");
    }
}

fn make_client() -> *mut gf_client {
    let host = std::ffi::CString::new("test").unwrap();
    let dir = std::ffi::CString::new("/tmp/gf-capi-test").unwrap();
    let key = std::ffi::CString::new("").unwrap();
    // SAFETY: every field is an integer, a raw pointer or a struct of those,
    // so all-zero bytes are a valid value.
    let mut cfg: gf_client_config = unsafe { std::mem::zeroed() };
    cfg.struct_size = size_of::<gf_client_config>() as u32;
    cfg.hostname = host.as_ptr();
    cfg.state_dir = dir.as_ptr();
    cfg.authkey = key.as_ptr();
    let mut out: *mut gf_client = std::ptr::null_mut();
    assert_eq!(
        // SAFETY: `cfg` is initialised at its declared size and its strings are
        // NUL-terminated and live to the end of the function; `out` is writable.
        unsafe { gf_client_create(&cfg, &mut out) },
        gf_result::GF_OK
    );
    out
}

#[test]
fn a_wrong_event_or_frame_struct_size_is_rejected_without_writing() {
    let c = make_client();
    // SAFETY: `c` is a live handle from `make_client`, destroyed once at the
    // end. `gf_event` and `gf_frame` are plain C data whose zero bytes are a
    // valid value; the deliberately short `struct_size` makes each call refuse
    // before writing to them.
    unsafe {
        let mut ev: gf_event = std::mem::zeroed();
        ev.struct_size = 8;
        ev.width = 0xdead;
        assert_eq!(gf_client_next_event(c, &mut ev), gf_result::GF_ERR_INVALID);
        assert_eq!(ev.width, 0xdead, "rejected call wrote to the struct");
        let mut fr: gf_frame = std::mem::zeroed();
        fr.struct_size = 8;
        assert_eq!(
            gf_client_acquire_frame(c, &mut fr),
            gf_result::GF_ERR_INVALID
        );
        gf_client_destroy(c);
    }
}

#[test]
fn oversized_and_misaligned_config_arrays_are_rejected() {
    let host = std::ffi::CString::new("test").unwrap();
    let dir = std::ffi::CString::new("/tmp/gf-capi-test").unwrap();
    let key = std::ffi::CString::new("").unwrap();
    let mods = [0u64; 4];
    // SAFETY: every field is an integer, a raw pointer or a struct of those,
    // so all-zero bytes are a valid value.
    let mut cfg: gf_client_config = unsafe { std::mem::zeroed() };
    cfg.struct_size = size_of::<gf_client_config>() as u32;
    cfg.hostname = host.as_ptr();
    cfg.state_dir = dir.as_ptr();
    cfg.authkey = key.as_ptr();
    let mut out: *mut gf_client = std::ptr::null_mut();
    // SAFETY: `cfg` is initialised at its declared size and its strings are
    // NUL-terminated and live past the block. The oversized count and the
    // misaligned array pointer are the cases under test: `create` validates
    // both before it reads the array. The one valid call reads 1 `u64` from
    // `mods`, which has 4. `out` is writable, and the handle the last call
    // returns is destroyed once. `add(1)` stays inside `mods` (32 bytes).
    unsafe {
        cfg.n_export_buffers = 1_000_000;
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_ERR_INVALID);
        cfg.n_export_buffers = 3;
        cfg.n_preferred_modifiers = u32::MAX;
        cfg.preferred_modifiers = mods.as_ptr();
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_ERR_INVALID);
        cfg.n_preferred_modifiers = 1;
        cfg.preferred_modifiers = (mods.as_ptr() as *const u8).add(1).cast();
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_ERR_INVALID);
        cfg.preferred_modifiers = mods.as_ptr();
        assert_eq!(gf_client_create(&cfg, &mut out), gf_result::GF_OK);
        gf_client_destroy(out);
    }
}

#[test]
fn input_and_display_mode_before_connect_report_state_error() {
    let c = make_client();
    // SAFETY: `c` is a live handle from `make_client`, destroyed once at the
    // end; the one null handle is the case under test and is checked first.
    unsafe {
        assert_eq!(
            gf_client_request_display_mode(c, 1280, 720),
            gf_result::GF_ERR_STATE
        );
        assert_eq!(gf_client_push_key(c, 65, 1), gf_result::GF_ERR_STATE);
        assert_eq!(gf_client_push_wheel(c, 0, 1), gf_result::GF_ERR_STATE);
        assert_eq!(
            gf_client_request_display_mode(std::ptr::null(), 1, 1),
            gf_result::GF_ERR_INVALID
        );
        gf_client_destroy(c);
    }
}

/// Presentation feedback is accepted before connect (it carries over), and
/// values that are not a display's are refused.
#[test]
fn presentation_feedback_before_connect_is_accepted_and_bad_values_refused() {
    let c = make_client();
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec. `c` is a live handle from
    // `make_client`, destroyed once at the end; the null handle is the case
    // under test and is checked first.
    unsafe {
        assert_eq!(libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts), 0);
        let now_ns = ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;
        let refresh = 16_666_667;
        assert_eq!(
            gf_client_presentation_feedback(c, now_ns - 5_000_000, refresh),
            gf_result::GF_OK
        );
        assert_eq!(
            gf_client_presentation_feedback(c, now_ns, 0),
            gf_result::GF_ERR_INVALID,
            "0 is wp_presentation's unknown refresh"
        );
        assert_eq!(
            gf_client_presentation_feedback(c, now_ns + 10_000_000_000, refresh),
            gf_result::GF_ERR_INVALID,
            "ten seconds ahead"
        );
        assert_eq!(
            gf_client_presentation_feedback(std::ptr::null(), now_ns, refresh),
            gf_result::GF_ERR_INVALID
        );
        gf_client_destroy(c);
    }
}

#[test]
fn release_of_a_frame_never_acquired_is_inert() {
    let c = make_client();
    // SAFETY: `c` is a live handle from `make_client`, destroyed once at the
    // end. Unknown ids and a null handle are the cases under test: the call
    // looks the id up and does nothing when it is not held.
    unsafe {
        gf_client_release_frame(c, 0);
        gf_client_release_frame(c, 12345);
        gf_client_release_frame(std::ptr::null(), 0);
        gf_client_destroy(c);
    }
}

#[test]
fn calls_from_many_threads_on_one_handle_are_safe() {
    // The threading contract: everything but destroy is callable
    // concurrently. Under the old `&mut` shim this was aliasing UB.
    struct P(*mut gf_client);
    // SAFETY: the handle is only used through the library's own entry points,
    // which the threading contract makes callable from any thread at once.
    // Nothing destroys it until every thread has been joined.
    unsafe impl Send for P {}
    // SAFETY: as for `Send`: shared use is the contract under test.
    unsafe impl Sync for P {}
    let c = make_client();
    let p = std::sync::Arc::new(P(c));
    // SAFETY: `c` is a live handle from `make_client`.
    let fd = unsafe { gf_client_event_fd(c) };
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let p = p.clone();
            std::thread::spawn(move || {
                for i in 0..500u32 {
                    // SAFETY: `p.0` stays a live handle until the main thread
                    // has joined this thread; the calls are concurrent-safe by
                    // contract. `gf_event` and `gf_frame` are plain C data
                    // whose zero bytes are valid, with `struct_size` set.
                    unsafe {
                        let mut ev: gf_event = std::mem::zeroed();
                        ev.struct_size = size_of::<gf_event>() as u32;
                        assert_eq!(gf_client_next_event(p.0, &mut ev), gf_result::GF_AGAIN);
                        let mut fr: gf_frame = std::mem::zeroed();
                        fr.struct_size = size_of::<gf_frame>() as u32;
                        assert_eq!(gf_client_acquire_frame(p.0, &mut fr), gf_result::GF_AGAIN);
                        gf_client_release_frame(p.0, i);
                        assert_eq!(gf_client_event_fd(p.0), fd);
                        assert_eq!(gf_client_push_key(p.0, i, 1), gf_result::GF_ERR_STATE);
                    }
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    // SAFETY: every thread that used `c` has been joined, so this is the
    // last use of the handle and it is destroyed exactly once.
    unsafe { gf_client_destroy(c) };
}
