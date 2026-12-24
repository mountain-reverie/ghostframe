// SPDX-License-Identifier: MIT OR Apache-2.0
//! Browser diagnostics toggle, snapshot privacy and local export.
//! Run with `wasm-pack test --headless --chrome ghostframe-client-wasm`.
#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::rc::Rc;

use ghostframe_client_core::echo::InputLatency;
use ghostframe_client_core::{ClientConfig, ClientCore};
use ghostframe_client_wasm::app::client::{diagnostics_snapshot, set_diagnostics_capture};
use ghostframe_client_wasm::app::diagnostics;
use ghostframe_web_ui::{CoreBackend, DiagnosticsHooks, Logging, mount_stats_panel};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(catch, js_namespace = window, js_name = eval)]
    fn window_eval(src: &str) -> Result<(), JsValue>;
}

const STORAGE_KEY: &str = "ghostframe.statsPanel.open";
// Built at run time so the source does not name a developer home path.
const HOME: &str = concat!("/", "home/alice/x");

fn document() -> web_sys::Document {
    web_sys::window().unwrap().document().unwrap()
}

fn snapshot_json() -> String {
    let value = diagnostics_snapshot().expect("snapshot");
    let json = value.as_string().expect("snapshot is a JSON string");
    // Must be valid JSON for the download/JS consumer.
    js_sys::JSON::parse(&json).expect("snapshot parses as JSON");
    json
}

async fn settle() {
    // Let Leptos' queued microtasks/effects run without depending on leptos
    // in this integration test crate.
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        let _ = web_sys::window()
            .unwrap()
            .set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, 0);
    });
    let _ = JsFuture::from(promise).await;
}

/// Spy on the network entry points and on the local Blob download path.
fn install_spies() {
    window_eval(
        r#"
        window.__gfDx = {
            calls: [], blobs: [], downloads: [],
            origFetch: window.fetch,
            origOpen: XMLHttpRequest.prototype.open,
            origBeacon: navigator.sendBeacon,
            origCreate: URL.createObjectURL,
            origRevoke: URL.revokeObjectURL,
            origClick: HTMLAnchorElement.prototype.click,
        };
        window.fetch = function() {
            window.__gfDx.calls.push('fetch');
            return window.__gfDx.origFetch.apply(this, arguments);
        };
        XMLHttpRequest.prototype.open = function() {
            window.__gfDx.calls.push('xhr');
            return window.__gfDx.origOpen.apply(this, arguments);
        };
        navigator.sendBeacon = function() {
            window.__gfDx.calls.push('beacon');
            return false;
        };
        URL.createObjectURL = function(blob) {
            const url = window.__gfDx.origCreate.call(URL, blob);
            window.__gfDx.blobs.push({ blob: blob, url: url });
            return url;
        };
        URL.revokeObjectURL = function(url) {
            return window.__gfDx.origRevoke.call(URL, url);
        };
        HTMLAnchorElement.prototype.click = function() {
            window.__gfDx.downloads.push({ href: this.href, download: this.download });
        };
        "#,
    )
    .unwrap();
}

fn remove_spies() {
    let _ = window_eval(
        r#"
        if (window.__gfDx) {
            window.fetch = window.__gfDx.origFetch;
            XMLHttpRequest.prototype.open = window.__gfDx.origOpen;
            navigator.sendBeacon = window.__gfDx.origBeacon;
            URL.createObjectURL = window.__gfDx.origCreate;
            URL.revokeObjectURL = window.__gfDx.origRevoke;
            HTMLAnchorElement.prototype.click = window.__gfDx.origClick;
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

fn spy_get(name: &str) -> JsValue {
    let dx = js_sys::Reflect::get(&js_sys::global(), &JsValue::from_str("__gfDx")).unwrap();
    js_sys::Reflect::get(&dx, &JsValue::from_str(name)).unwrap()
}

fn spy_array(name: &str) -> js_sys::Array {
    js_sys::Array::from(&spy_get(name))
}

fn spy_network_calls() -> usize {
    spy_array("calls").length() as usize
}

#[wasm_bindgen_test]
fn diagnostics_exports_are_opt_in_local_and_scrub_secrets() {
    // Explicit off at start: every page load starts off, never persisted.
    set_diagnostics_capture(false).unwrap();
    assert!(!diagnostics::capturing());
    install_spies();
    let _guard = SpyGuard;

    let off = snapshot_json();
    assert!(off.contains("\"schema_version\""), "{off}");
    assert!(off.contains("\"source\":\"ghostframe-browser\""), "{off}");
    assert!(off.contains("\"mode\":\"off\""), "{off}");
    assert!(off.contains("\"traces\":[]"), "{off}");
    assert_eq!(spy_network_calls(), 0, "snapshot makes no request");

    // Synthetic secrets reach the bounded error/detail rings and are scrubbed
    // before export.
    diagnostics::note_error(&format!(
        "failed {HOME} key=tskey-auth-SYNTHETIC123 key2=sk-secret12345 ip=10.0.0.7 \
         gh=ghp_short123 pat=github_pat_short123 xa=xoxa-abc sk=sk-abc akia=AKIA12345 \
         punct=ghp_short+secretPLUS123 skp=sk-abc~secretTILDE456 \
         at=ghp_short@secretAT789 colon=tskey-auth:secretCOLON012 \
         pct=sk-abc%secretPCT345 path=/tmp/.X11-unix/X0 \
         bearer=Bearer abc123 full=2001:db8:0:0:0:0:0:1 mapped=::ffff:10.0.0.7"
    ));
    set_diagnostics_capture(true).unwrap();
    assert!(diagnostics::capturing());
    diagnostics::note_latency(InputLatency {
        total_us: 1,
        server_us: 0,
        echo_source: 0,
        frame_seq: 1,
        input_echo: 2,
        stages: [0, 0],
    });
    let on = snapshot_json();
    assert!(on.contains("\"mode\":\"capture\""), "{on}");
    assert!(on.contains("\"detail_entries\":1"), "{on}");
    for secret in [
        HOME,
        "tskey-auth-SYNTHETIC123",
        "sk-secret12345",
        "10.0.0.7",
        "ghp_short123",
        "github_pat_short123",
        "xoxa-abc",
        "sk-abc",
        "AKIA12345",
        "ghp_short+secretPLUS123",
        "secretPLUS123",
        "sk-abc~secretTILDE456",
        "secretTILDE456",
        "ghp_short@secretAT789",
        "secretAT789",
        "tskey-auth:secretCOLON012",
        "secretCOLON012",
        "sk-abc%secretPCT345",
        "secretPCT345",
        "abc123",
        "2001:db8:0:0:0:0:0:1",
        "/tmp/.X11-unix/X0",
        "::ffff:10.0.0.7",
    ] {
        assert!(!on.contains(secret), "leaked {secret:?} in {on}");
    }
    assert!(on.contains("Bearer <TOKEN>"), "{on}");
    assert_eq!(
        spy_network_calls(),
        0,
        "enabling or snapshotting never sends telemetry"
    );

    // Off clears detailed capture; baseline context stays available.
    set_diagnostics_capture(false).unwrap();
    let after = snapshot_json();
    assert!(after.contains("\"mode\":\"off\""), "{after}");
    assert!(after.contains("\"detail_entries\":0"), "{after}");
    assert!(after.contains("\"recent_errors\":[{"), "{after}");
    assert_eq!(spy_network_calls(), 0);
}

fn hooks() -> DiagnosticsHooks {
    DiagnosticsHooks {
        capturing: diagnostics::capturing,
        set_capturing: diagnostics::set_capture,
        snapshot_json: diagnostics::snapshot_json,
    }
}

fn now_us() -> u64 {
    (web_sys::window().unwrap().performance().unwrap().now() * 1000.0) as u64
}

fn new_core() -> Rc<RefCell<ClientCore>> {
    let mut core = ClientCore::new(ClientConfig::default(), now_us());
    while core.poll_transmit(0).is_some() {}
    Rc::new(RefCell::new(core))
}

fn query(container: &web_sys::HtmlElement, selector: &str) -> web_sys::Element {
    container
        .query_selector(selector)
        .unwrap()
        .unwrap_or_else(|| panic!("missing {selector}"))
}

#[wasm_bindgen_test]
async fn panel_toggle_and_download_use_the_real_local_snapshot() {
    set_diagnostics_capture(false).unwrap();
    let storage = web_sys::window().unwrap().local_storage().unwrap().unwrap();
    storage.remove_item(STORAGE_KEY).unwrap();
    storage.set_item(STORAGE_KEY, "1").unwrap();
    install_spies();
    let _guard = SpyGuard;

    diagnostics::note_error(&format!("synthetic {HOME} tskey-auth-SYNTHETIC789"));
    let container: web_sys::HtmlElement =
        document().create_element("div").unwrap().unchecked_into();
    document().body().unwrap().append_child(&container).unwrap();
    let backend = Rc::new(CoreBackend::new_with_diagnostics(
        new_core(),
        Logging::load(),
        hooks(),
    ));
    mount_stats_panel(container.clone(), backend).expect("mounts");
    settle().await;

    let checkbox: web_sys::HtmlInputElement =
        query(&container, "[data-testid=\"diagnostics-capture-toggle\"]").unchecked_into();
    assert!(!checkbox.checked());
    assert!(!diagnostics::capturing());
    checkbox.click();
    settle().await;
    assert!(checkbox.checked());
    assert!(diagnostics::capturing());
    assert_eq!(spy_network_calls(), 0, "toggle is local only");

    let button: web_sys::HtmlButtonElement =
        query(&container, "[data-testid=\"diagnostics-download-button\"]").unchecked_into();
    button.click();
    settle().await;

    let blobs = spy_array("blobs");
    assert_eq!(blobs.length(), 1);
    let entry = blobs.get(0);
    let blob = js_sys::Reflect::get(&entry, &JsValue::from_str("blob"))
        .unwrap()
        .dyn_into::<web_sys::Blob>()
        .unwrap();
    let text = JsFuture::from(blob.text())
        .await
        .unwrap()
        .as_string()
        .unwrap();
    assert!(text.contains("\"schema_version\":1"), "{text}");
    assert!(text.contains("\"source\":\"ghostframe-browser\""), "{text}");
    assert!(text.contains("\"mode\":\"capture\""), "{text}");
    for secret in [HOME, "tskey-auth-SYNTHETIC789"] {
        assert!(!text.contains(secret), "leaked {secret:?} in {text}");
    }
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
    assert_eq!(spy_network_calls(), 0, "download stays local");
    set_diagnostics_capture(false).unwrap();
}

#[wasm_bindgen_test]
fn browser_capture_has_ttl_and_expiry_clears_detail() {
    set_diagnostics_capture(false).unwrap();
    assert!(!diagnostics::capturing());
    diagnostics::note_latency(InputLatency {
        total_us: 1,
        server_us: 0,
        echo_source: 0,
        frame_seq: 1,
        input_echo: 2,
        stages: [0, 0],
    });
    set_diagnostics_capture(true).unwrap();
    assert!(diagnostics::capturing());
    let now = web_sys::window().unwrap().performance().unwrap().now();
    let bumped = now + 60_001.0;
    window_eval(&format!(
        "window.__gfOrigNow = Performance.prototype.now; \
         Performance.prototype.now = function() {{ return {bumped}; }};"
    ))
    .unwrap();
    let expired = snapshot_json();
    assert!(expired.contains("\"mode\":\"off\""), "{expired}");
    assert!(expired.contains("\"detail_entries\":0"), "{expired}");
    assert!(!diagnostics::capturing(), "TTL expiry turns capture off");
    window_eval("Performance.prototype.now = window.__gfOrigNow; delete window.__gfOrigNow;")
        .unwrap();
    assert!(!diagnostics::capturing());
}

#[wasm_bindgen_test]
fn browser_reenable_and_latency_evaluate_expiry_first() {
    set_diagnostics_capture(false).unwrap();
    window_eval(
        "window.__gfOrigNow = Performance.prototype.now; \
         window.__gfNow = 5000; \
         Performance.prototype.now = function() { return window.__gfNow; };",
    )
    .unwrap();
    let latency = InputLatency {
        total_us: 1,
        server_us: 0,
        echo_source: 0,
        frame_seq: 1,
        input_echo: 2,
        stages: [0, 0],
    };
    set_diagnostics_capture(true).unwrap();
    diagnostics::note_latency(latency);
    let on = snapshot_json();
    assert!(on.contains("\"mode\":\"capture\""), "{on}");
    assert!(on.contains("\"detail_entries\":1"), "{on}");

    // Advance past the first TTL, then re-enable without any snapshot or
    // capturing() observation in between: the expired detail ring must clear.
    window_eval("window.__gfNow = 65001;").unwrap();
    set_diagnostics_capture(true).unwrap();
    let renewed = snapshot_json();
    assert!(renewed.contains("\"mode\":\"capture\""), "{renewed}");
    assert!(renewed.contains("\"detail_entries\":0"), "{renewed}");

    // Record detail in the new window, expire it, then call note_latency
    // before re-enabling: the latency must not revive expired detail.
    diagnostics::note_latency(latency);
    window_eval("window.__gfNow = 125002;").unwrap();
    diagnostics::note_latency(latency);
    set_diagnostics_capture(true).unwrap();
    let fresh = snapshot_json();
    assert!(fresh.contains("\"mode\":\"capture\""), "{fresh}");
    assert!(fresh.contains("\"detail_entries\":0"), "{fresh}");

    window_eval(
        "Performance.prototype.now = window.__gfOrigNow; \
         delete window.__gfOrigNow; delete window.__gfNow;",
    )
    .unwrap();
    set_diagnostics_capture(false).unwrap();
}
