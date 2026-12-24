// SPDX-License-Identifier: MIT OR Apache-2.0
//! The browser client's DOM UI. Leptos lives here and nowhere else in the
//! workspace: swapping the framework means rewriting this crate.
//!
//! The video path (WebTransport, WebCodecs, WebGPU, input) stays
//! framework-free. This crate draws the stats panel beside it and talks to
//! the core only through [`PanelBackend`].

use std::rc::Rc;

use ghostframe_client_core::StatsView;
use leptos::prelude::*;
use wasm_bindgen::JsValue;

pub mod backend;
pub mod components;
pub mod format;
mod logging;
pub mod spark;
mod storage;

pub use backend::CoreBackend;
pub use logging::Logging;

/// The panel's view of the browser's local diagnostics capture state.
///
/// The wasm client owns the bounded capture rings and scrubbing; this keeps
/// the panel independent of it. None of these calls may open a network
/// connection or persist the capture flag.
#[derive(Clone, Copy)]
pub struct DiagnosticsHooks {
    pub capturing: fn() -> bool,
    pub set_capturing: fn(bool),
    /// The allowlisted, scrubbed snapshot as a JSON string for download.
    pub snapshot_json: fn() -> String,
}

/// What the panel needs from the session, and all it may touch.
pub trait PanelBackend {
    /// Everything to draw, as of now.
    fn view(&self) -> StatsView;
    /// The panel opened (`true`) or closed (`false`): start or stop the
    /// server's samples.
    fn set_subscribed(&self, on: bool);
    /// Whether console debug logging is enabled.
    fn debug_log(&self) -> bool;
    /// Turn console debug logging on or off.
    fn set_debug_log(&self, on: bool);
    /// Whether local diagnostics capture is currently on (never persisted).
    fn diagnostics_capturing(&self) -> bool;
    /// Turn local diagnostics capture on or off (off clears detail).
    fn set_diagnostics_capturing(&self, on: bool);
    /// The current diagnostics snapshot as JSON, built only on download.
    fn diagnostics_snapshot_json(&self) -> String;
}

/// Mount the stats panel into `container`. The panel lives until the page
/// does.
///
/// An error here must never break the stream: the caller logs it and carries
/// on without a panel.
pub fn mount_stats_panel(
    container: web_sys::HtmlElement,
    backend: Rc<dyn PanelBackend>,
) -> Result<(), JsValue> {
    let diagnostics_backend = backend.clone();
    let handle = mount_to(container.clone(), move || {
        view! { <components::StatsPanel backend=backend /> }
    });
    handle.forget();
    components::attach_diagnostics_controls(&container, diagnostics_backend)
}
