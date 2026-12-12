// SPDX-License-Identifier: AGPL-3.0-or-later
//! A join credential in the process environment is refused, as the daemon
//! refuses it, instead of reaching tsnet. One test, in its own process: it
//! sets environment variables, which no other test may race with.
//!
//! The option structs below are built without an `authkey` field: this file
//! stops compiling if the C API takes a key again.

use std::ffi::{CString, c_char, c_void};

use ghostframe::{
    GF_LOGIN_KEY_IN_ENVIRONMENT, GfLoginOptions, GfServerOptions, gf_login, gf_server_new,
    gf_server_new_with_options,
};

unsafe extern "C" fn no_url(_: *mut c_void, _: *const c_char) {}

#[test]
fn a_join_credential_in_the_environment_is_refused_by_every_entry_point() {
    let dir = std::env::temp_dir().join(format!("gf-capi-key-env-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dir_c = CString::new(dir.to_string_lossy().into_owned()).unwrap();
    let host = c"host".as_ptr();
    let ctl = c"".as_ptr();

    for var in ["TS_AUTHKEY", "TS_AUTH_KEY", "TS_CLIENT_SECRET"] {
        // SAFETY: this is the only test in the process, so no other thread
        // reads or writes the environment meanwhile.
        unsafe { std::env::set_var(var, "tskey-secret-value") };

        // SAFETY: the strings are valid C strings that outlive each call.
        let h = unsafe { gf_server_new(host, dir_c.as_ptr(), ctl) };
        assert!(h.is_null(), "gf_server_new accepted {var}");

        let o = GfServerOptions {
            struct_size: size_of::<GfServerOptions>() as u32,
            hostname: host,
            state_dir: dir_c.as_ptr(),
            control_url: ctl,
            input: std::ptr::null(),
            display: std::ptr::null(),
            input_stamped: std::ptr::null(),
        };
        // SAFETY: `o` is a complete struct with valid strings.
        let h = unsafe { gf_server_new_with_options(&o) };
        assert!(h.is_null(), "gf_server_new_with_options accepted {var}");

        let l = GfLoginOptions {
            struct_size: size_of::<GfLoginOptions>() as u32,
            hostname: host,
            state_dir: dir_c.as_ptr(),
            control_url: ctl,
            on_url: Some(no_url),
            user_data: std::ptr::null_mut(),
        };
        // SAFETY: `l` is a complete struct with valid strings.
        let rc = unsafe { gf_login(&l) };
        assert_eq!(rc, GF_LOGIN_KEY_IN_ENVIRONMENT, "{var}");
        assert!(!dir.exists(), "{var}: the state directory was touched");

        // SAFETY: as above.
        unsafe { std::env::remove_var(var) };
    }
}
