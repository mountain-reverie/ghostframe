// SPDX-License-Identifier: MIT OR Apache-2.0
//! The panel's window onto the core.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use ghostframe_client_core::{ClientCore, StatsView};

use crate::{DiagnosticsControl, Logging, PanelBackend};

/// Microseconds on the page's `performance.now()` clock: the clock the Rust
/// client (`ghostframe-client-wasm/src/app`) gives every `now_us` it passes the core, so staleness compares like with
/// like.
fn now_us() -> u64 {
    web_sys::window()
        .and_then(|w| w.performance())
        .map(|p| (p.now() * 1000.0) as u64)
        .unwrap_or(0)
}

/// A [`PanelBackend`] over the core the wasm module shares with the panel.
///
/// The core sits in an `Rc<RefCell<..>>` because both the client loop
/// (`ghostframe-client-wasm`'s `app/client.rs`) and the panel's timer and
/// click handlers own it. Those callbacks run as separate browser tasks, and
/// the client holds no borrow of the core across an `.await`, so a borrow
/// here should not overlap one there. The `try_` forms exist anyway: a failed
/// borrow must cost one refresh, not trap the module.
pub struct CoreBackend {
    core: Rc<RefCell<ClientCore>>,
    /// The last view that was read, served if a borrow fails.
    last: RefCell<StatsView>,
    /// Subscribe requests that could not be queued; see `set_subscribed`.
    dropped: Cell<u32>,
    logging: Logging,
    /// The browser's local diagnostics state, if the client wired one.
    diagnostics: Option<Rc<dyn DiagnosticsControl>>,
}

impl CoreBackend {
    pub fn new(core: Rc<RefCell<ClientCore>>, logging: Logging) -> Self {
        Self {
            core,
            last: RefCell::new(StatsView::default()),
            dropped: Cell::new(0),
            logging,
            diagnostics: None,
        }
    }

    /// A backend with the browser diagnostics control wired in (the wasm
    /// client passes its local, unpersisted state here).
    pub fn new_with_diagnostics(
        core: Rc<RefCell<ClientCore>>,
        logging: Logging,
        diagnostics: Rc<dyn DiagnosticsControl>,
    ) -> Self {
        Self {
            diagnostics: Some(diagnostics),
            ..Self::new(core, logging)
        }
    }

    /// Subscribe requests lost to a busy core. Zero in practice.
    pub fn dropped_requests(&self) -> u32 {
        self.dropped.get()
    }
}

impl PanelBackend for CoreBackend {
    fn view(&self) -> StatsView {
        // Read the clock first: `performance.now()` is a JS call, and the
        // borrow below must not span one.
        let now = now_us();
        if let Ok(core) = self.core.try_borrow() {
            let view = core.stats().view(now);
            *self.last.borrow_mut() = view.clone();
            return view;
        }
        self.last.borrow().clone()
    }

    fn set_subscribed(&self, on: bool) {
        match self.core.try_borrow_mut() {
            Ok(mut core) => core.set_stats_subscribed(on),
            Err(_) => {
                self.dropped.set(self.dropped.get().saturating_add(1));
                web_sys::console::warn_1(
                    &"stats panel: core busy, subscribe request dropped".into(),
                );
            }
        }
    }

    fn debug_log(&self) -> bool {
        self.logging.enabled()
    }

    fn set_debug_log(&self, on: bool) {
        self.logging.set(on);
    }

    fn diagnostics_capturing(&self) -> bool {
        self.diagnostics.as_ref().is_some_and(|d| d.capturing())
    }

    fn set_diagnostics_capturing(&self, on: bool) {
        if let Some(d) = &self.diagnostics {
            d.set_capturing(on);
        }
    }

    fn diagnostics_snapshot_json(&self) -> String {
        match &self.diagnostics {
            Some(d) => d.snapshot_json(),
            None => "{}".to_string(),
        }
    }
}
