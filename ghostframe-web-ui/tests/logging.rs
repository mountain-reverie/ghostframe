// SPDX-License-Identifier: MIT OR Apache-2.0
//! The persisted console-logging toggle, in a real browser.

#![cfg(target_arch = "wasm32")]

use ghostframe_web_ui::Logging;
use wasm_bindgen::prelude::*;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

// `Window::eval` is no longer exported by web-sys; binding it as an exempt
// function keeps this test free of a js-sys dependency.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = window, js_name = eval)]
    fn window_eval(src: &str) -> Result<(), JsValue>;
}

const KEY: &str = "ghostframe.debugLog";

#[wasm_bindgen_test]
fn defaults_off_and_set_round_trips_through_storage() {
    let s = web_sys::window().unwrap().local_storage().unwrap().unwrap();
    s.remove_item(KEY).unwrap();
    let logging = Logging::load();
    assert!(!logging.enabled());
    let clone = logging.clone();
    logging.set(true);
    assert!(logging.enabled());
    assert!(clone.enabled());
    assert_eq!(s.get_item(KEY).unwrap().as_deref(), Some("1"));
    assert!(Logging::load().enabled());
    logging.set(false);
    assert_eq!(s.get_item(KEY).unwrap().as_deref(), Some("0"));
    assert!(!Logging::load().enabled());
}

#[wasm_bindgen_test]
fn a_storage_failure_does_not_break_the_toggle() {
    window_eval(
        "window.__gfGetItem = Storage.prototype.getItem; \
             window.__gfSetItem = Storage.prototype.setItem; \
             Storage.prototype.getItem = function () { throw new Error('denied'); }; \
             Storage.prototype.setItem = function () { throw new Error('denied'); };",
    )
    .unwrap();
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = window_eval(
                "Storage.prototype.getItem = window.__gfGetItem; \
                 Storage.prototype.setItem = window.__gfSetItem; \
                 delete window.__gfGetItem; \
                 delete window.__gfSetItem;",
            );
        }
    }
    let restore = Restore;
    let logging = Logging::load();
    let initially = logging.enabled();
    logging.set(true);
    let after = logging.enabled();
    drop(restore);
    assert!(!initially);
    assert!(after);
}
