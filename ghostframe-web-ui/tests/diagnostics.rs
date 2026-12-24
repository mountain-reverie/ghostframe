// SPDX-License-Identifier: MIT OR Apache-2.0
//! The diagnostics toggle and local JSON download in a real browser.
//! Run with `just test-web-ui` (headless Chrome through wasm-pack).
#![cfg(target_arch = "wasm32")]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ghostframe_client_core::{ClientConfig, ClientCore};
use ghostframe_web_ui::{CoreBackend, DiagnosticsHooks, Logging, mount_stats_panel};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

// `Window::eval` is no longer exported by web-sys; binding it as an exempt
// function keeps the test free of an extra dependency.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = window, js_name = eval)]
    fn window_eval(src: &str) -> Result<(), JsValue>;
}

const STORAGE_KEY: &str = "ghostframe.statsPanel.open";
const DEBUG_KEY: &str = "ghostframe.debugLog";
const SNAPSHOT_JSON: &str = r#"{"schema_version":1,"source":"ghostframe-browser","capture":{"mode":"off"},"recent_errors":[]}"#;

fn document() -> web_sys::Document {
    web_sys::window().unwrap().document().unwrap()
}

fn clear_storage() {
    let s = web_sys::window().unwrap().local_storage().unwrap().unwrap();
    s.remove_item(STORAGE_KEY).unwrap();
    s.remove_item(DEBUG_KEY).unwrap();
}

fn set_storage(key: &str, value: &str) {
    web_sys::window()
        .unwrap()
        .local_storage()
        .unwrap()
        .unwrap()
        .set_item(key, value)
        .unwrap();
}

fn stored(key: &str) -> Option<String> {
    let s = web_sys::window().unwrap().local_storage().unwrap().unwrap();
    s.get_item(key).unwrap()
}

fn has_diagnostics_storage_key() -> bool {
    let s = web_sys::window().unwrap().local_storage().unwrap().unwrap();
    (0..s.length().unwrap_or(0))
        .filter_map(|i| s.key(i).ok().flatten())
        .any(|k| k.contains("diagnostic"))
}

fn now_us() -> u64 {
    (web_sys::window().unwrap().performance().unwrap().now() * 1000.0) as u64
}

fn new_core() -> Rc<RefCell<ClientCore>> {
    let mut core = ClientCore::new(ClientConfig::default(), now_us());
    while core.poll_transmit(0).is_some() {} // the Hello
    Rc::new(RefCell::new(core))
}

thread_local! {
    static CAPTURING: Cell<bool> = const { Cell::new(false) };
    static SNAPSHOTS: Cell<u32> = const { Cell::new(0) };
}

fn test_capturing() -> bool {
    CAPTURING.with(|c| c.get())
}
fn test_set_capturing(on: bool) {
    CAPTURING.with(|c| c.set(on));
}
fn test_snapshot_json() -> String {
    SNAPSHOTS.with(|c| c.set(c.get() + 1));
    SNAPSHOT_JSON.to_string()
}

fn test_hooks() -> (DiagnosticsHooks, Rc<Cell<u32>>) {
    CAPTURING.with(|c| c.set(false));
    SNAPSHOTS.with(|c| c.set(0));
    let snapshots = Rc::new(Cell::new(SNAPSHOTS.with(|c| c.get())));
    let hooks = DiagnosticsHooks {
        capturing: test_capturing,
        set_capturing: test_set_capturing,
        snapshot_json: test_snapshot_json,
    };
    (hooks, snapshots)
}

fn mount_with(
    core: &Rc<RefCell<ClientCore>>,
    logging: Logging,
    diagnostics: DiagnosticsHooks,
) -> web_sys::HtmlElement {
    let container: web_sys::HtmlElement =
        document().create_element("div").unwrap().unchecked_into();
    document().body().unwrap().append_child(&container).unwrap();
    let backend = Rc::new(CoreBackend::new_with_diagnostics(
        core.clone(),
        logging,
        diagnostics,
    ));
    mount_stats_panel(container.clone(), backend).expect("mounts");
    container
}

fn query(container: &web_sys::HtmlElement, selector: &str) -> web_sys::Element {
    container
        .query_selector(selector)
        .unwrap()
        .unwrap_or_else(|| panic!("missing {selector}"))
}

fn tab(container: &web_sys::HtmlElement) -> web_sys::HtmlElement {
    query(container, ".gf-tab").unchecked_into()
}

async fn settle() {
    leptos::task::tick().await;
    leptos::task::tick().await;
}

async fn sleep_ms(ms: i32) {
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, ms);
    });
    let _ = JsFuture::from(promise).await;
}

/// Install local-only spies: intercept object-URL creation/revocation and
/// anchor clicks so the download stays in the page, and count network calls.
fn install_spies() {
    window_eval(
        r#"
        window.__gfDx = {
            blobs: [], downloads: [], revoked: 0, fetches: 0, xhr: 0, beacons: 0,
            origCreate: URL.createObjectURL,
            origRevoke: URL.revokeObjectURL,
            origClick: HTMLAnchorElement.prototype.click,
            origFetch: window.fetch,
            origOpen: XMLHttpRequest.prototype.open,
            origSendBeacon: navigator.sendBeacon,
        };
        URL.createObjectURL = function(blob) {
            const url = window.__gfDx.origCreate.call(URL, blob);
            window.__gfDx.blobs.push({ blob: blob, url: url, type: blob.type });
            return url;
        };
        URL.revokeObjectURL = function(url) {
            window.__gfDx.revoked += 1;
            return window.__gfDx.origRevoke.call(URL, url);
        };
        HTMLAnchorElement.prototype.click = function() {
            window.__gfDx.downloads.push({
                href: this.href,
                download: this.download,
            });
        };
        window.fetch = function() {
            window.__gfDx.fetches += 1;
            return window.__gfDx.origFetch.apply(this, arguments);
        };
        XMLHttpRequest.prototype.open = function() {
            window.__gfDx.xhr += 1;
            return window.__gfDx.origOpen.apply(this, arguments);
        };
        navigator.sendBeacon = function() {
            window.__gfDx.beacons += 1;
            return window.__gfDx.origSendBeacon.apply(navigator, arguments);
        };
        "#,
    )
    .unwrap();
}

fn remove_spies() {
    let _ = window_eval(
        r#"
        if (window.__gfDx) {
            URL.createObjectURL = window.__gfDx.origCreate;
            URL.revokeObjectURL = window.__gfDx.origRevoke;
            HTMLAnchorElement.prototype.click = window.__gfDx.origClick;
            window.fetch = window.__gfDx.origFetch;
            XMLHttpRequest.prototype.open = window.__gfDx.origOpen;
            navigator.sendBeacon = window.__gfDx.origSendBeacon;
            delete window.__gfDx;
        }
        "#,
    );
}

struct SpyGuard;
impl Drop for SpyGuard {
    fn drop(&mut self) {
        remove_spies();
    }
}

fn spy_array(name: &str) -> js_sys::Array {
    let dx = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("__gfDx")).unwrap();
    let v = js_sys::Reflect::get(&dx, &JsValue::from_str(name)).unwrap();
    js_sys::Array::from(&v)
}

fn spy_number(name: &str) -> f64 {
    let dx = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("__gfDx")).unwrap();
    js_sys::Reflect::get(&dx, &JsValue::from_str(name))
        .unwrap()
        .as_f64()
        .unwrap_or(-1.0)
}

#[wasm_bindgen_test]
async fn diagnostics_checkbox_toggles_capture_and_keeps_existing_toggles() {
    clear_storage();
    set_storage(STORAGE_KEY, "1");
    set_storage(DEBUG_KEY, "1");
    let logging = Logging::load();
    let (diag, _) = test_hooks();
    let container = mount_with(&new_core(), logging.clone(), diag);
    settle().await;

    let checkbox: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"diagnostics-capture-toggle\"]").unchecked_into();
    assert_eq!(
        checkbox.get_attribute("aria-label").as_deref(),
        Some("Capture"),
        "capture checkbox has an accessible name"
    );
    assert!(!checkbox.checked(), "capture starts off");
    assert!(!test_capturing());
    assert_eq!(
        SNAPSHOTS.with(|c| c.get()),
        0,
        "mounting builds no snapshot"
    );

    let init = web_sys::MouseEventInit::new();
    init.set_bubbles(true);
    init.set_cancelable(true);
    let ev = web_sys::MouseEvent::new_with_mouse_event_init_dict("mousedown", &init).unwrap();
    checkbox.dispatch_event(&ev).unwrap();
    assert!(
        ev.default_prevented(),
        "mousedown is cancelled for keyboard input"
    );

    checkbox.click();
    settle().await;
    assert!(checkbox.checked());
    assert!(test_capturing());
    assert_eq!(
        SNAPSHOTS.with(|c| c.get()),
        0,
        "enabling collects locally, no snapshot/export"
    );
    assert_eq!(stored(STORAGE_KEY).as_deref(), Some("1"));
    assert_eq!(stored(DEBUG_KEY).as_deref(), Some("1"));
    assert!(!has_diagnostics_storage_key(), "capture is never persisted");
    assert!(logging.enabled(), "debug log control is untouched");

    // The existing persisted debug toggle still works independently.
    let debug: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"debug-log-toggle\"]").unchecked_into();
    debug.click();
    settle().await;
    assert!(!logging.enabled());
    assert_eq!(stored(DEBUG_KEY).as_deref(), Some("0"));
    assert!(test_capturing(), "changing debug logging leaves capture on");

    checkbox.click();
    settle().await;
    assert!(!checkbox.checked());
    assert!(!test_capturing());
    assert_eq!(stored(STORAGE_KEY).as_deref(), Some("1"));

    // Opening the panel still subscribes to server stats as before.
    tab(&container).click();
    settle().await;
    assert_eq!(stored(STORAGE_KEY).as_deref(), Some("0"));
}

#[wasm_bindgen_test]
async fn download_button_builds_a_local_json_blob_with_no_network_request() {
    clear_storage();
    set_storage(STORAGE_KEY, "1");
    install_spies();
    let _guard = SpyGuard;
    let (diag, _) = test_hooks();
    let container = mount_with(&new_core(), Logging::load(), diag);
    settle().await;

    // Merely mounting and toggling capture must not fetch or build JSON.
    let checkbox: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"diagnostics-capture-toggle\"]").unchecked_into();
    checkbox.click();
    settle().await;
    assert_eq!(SNAPSHOTS.with(|c| c.get()), 0);
    assert_eq!(spy_array("blobs").length(), 0);
    assert_eq!(spy_number("fetches"), 0.0);
    assert_eq!(spy_number("xhr"), 0.0);
    assert_eq!(spy_number("beacons"), 0.0);

    let button: web_sys::HtmlButtonElement =
        query(&container, "[data-testid=\"diagnostics-download-button\"]").unchecked_into();
    let init = web_sys::MouseEventInit::new();
    init.set_bubbles(true);
    init.set_cancelable(true);
    let ev = web_sys::MouseEvent::new_with_mouse_event_init_dict("mousedown", &init).unwrap();
    button.dispatch_event(&ev).unwrap();
    assert!(ev.default_prevented());

    button.click();
    settle().await;

    assert_eq!(
        SNAPSHOTS.with(|c| c.get()),
        1,
        "the snapshot is built only on download"
    );
    let blobs = spy_array("blobs");
    assert_eq!(blobs.length(), 1);
    let entry = blobs.get(0);
    let blob = js_sys::Reflect::get(&entry, &JsValue::from_str("blob"))
        .unwrap()
        .unchecked_into::<web_sys::Blob>();
    let blob_type = js_sys::Reflect::get(&entry, &JsValue::from_str("type"))
        .unwrap()
        .as_string()
        .unwrap_or_default();
    assert_eq!(blob_type, "application/json");
    let text = JsFuture::from(blob.text())
        .await
        .unwrap()
        .as_string()
        .unwrap();
    assert!(text.contains("\"schema_version\""), "{text}");
    assert!(text.contains("\"source\":\"ghostframe-browser\""), "{text}");
    assert!(!text.contains("tskey-auth-SYNTHETIC"), "{text}");

    let downloads = spy_array("downloads");
    assert_eq!(downloads.length(), 1);
    let dl = downloads.get(0);
    assert_eq!(
        js_sys::Reflect::get(&dl, &JsValue::from_str("download"))
            .unwrap()
            .as_string()
            .as_deref(),
        Some("ghostframe-diagnostics.json")
    );
    let href = js_sys::Reflect::get(&dl, &JsValue::from_str("href"))
        .unwrap()
        .as_string()
        .unwrap_or_default();
    assert!(href.starts_with("blob:"), "{href}");
    assert!(spy_number("revoked") >= 1.0, "the object URL is revoked");
    assert_eq!(
        spy_number("fetches"),
        0.0,
        "download makes no fetch request"
    );
    assert_eq!(spy_number("xhr"), 0.0);
    assert_eq!(spy_number("beacons"), 0.0);
}

#[wasm_bindgen_test]
async fn diagnostics_checkbox_tracks_latest_and_expired_capture_state() {
    clear_storage();
    set_storage(STORAGE_KEY, "1");
    let (diag, _) = test_hooks();
    let container = mount_with(&new_core(), Logging::load(), diag);
    settle().await;

    let checkbox: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"diagnostics-capture-toggle\"]").unchecked_into();
    assert!(!checkbox.checked());

    // State changed by another control/JS call is reflected by the open panel.
    test_set_capturing(true);
    sleep_ms(350).await;
    assert!(
        checkbox.checked(),
        "panel syncs to externally enabled state"
    );

    // A click must toggle the latest backend state, not a stale mount-time or
    // stale DOM value.
    checkbox.set_checked(false);
    checkbox.click();
    settle().await;
    assert!(!test_capturing(), "click used the current true state");
    assert!(!checkbox.checked());

    // Simulated TTL expiry drops capture; the checkbox follows without a click.
    test_set_capturing(true);
    sleep_ms(350).await;
    assert!(checkbox.checked());
    test_set_capturing(false);
    sleep_ms(350).await;
    assert!(!checkbox.checked(), "expiry unchecks the capture checkbox");

    // Closing and reopening the panel keeps it synchronized with capture.
    tab(&container).click();
    settle().await;
    test_set_capturing(true);
    sleep_ms(350).await;
    tab(&container).click();
    settle().await;
    let checkbox: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"diagnostics-capture-toggle\"]").unchecked_into();
    assert!(
        checkbox.checked(),
        "reopened panel shows live capture state"
    );
    test_set_capturing(false);
}
