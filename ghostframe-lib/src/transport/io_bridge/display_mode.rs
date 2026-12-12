// SPDX-License-Identifier: AGPL-3.0-or-later
//! Display-mode negotiation: debouncing and applying a client's `DisplayMode`.
//!
//! Owns the `DisplayMode` clamp/align policy (`clamp_and_align_mode` and its
//! width granularity and floors), the `PendingDisplayMode` request that
//! waits out the debounce, and `IoBridge::on_timeout`, which applies it once
//! due. The `pending_display_mode` field itself stays on `IoBridge`.
//!
//! Must not: touch the session table, the pacing/BWE state or the wire
//! format; it only decides when and to what size the output is changed.

use super::*;

/// What the host provides: input injection, display control and the feedback sink.
pub(crate) struct HostIo {
    /// Production-only handle for browser-driven input injection (see
    /// `transport::input_inject`). `None` on the test paths whose
    /// `IoBridge` constructor doesn't take an injector — the
    /// `INPUT_MSG_TYPE` dispatch arm silently skips messages when this
    /// is `None`.
    pub(crate) input_injector: Option<Arc<dyn crate::transport::input_inject::InputInjector>>,
    /// What the live session holds down, so the session's end can release it
    /// (see `session.rs`, `release_held_input`). Only events applied to
    /// an injector are noted.
    pub(super) held_input: crate::transport::input_inject::HeldInput,
    /// The newest injected INPUT stamp, waiting for the first changed frame
    /// (`input_echo.rs`, spec 8.2).
    pub(super) input_echo: input_echo::InputEcho,
    /// Production handle for server-side display control (X RandR; see
    /// `transport::display::DisplayController`). `None` until `XrandrDisplay`
    /// is wired in -- the `DISPLAY_MODE_MSG_TYPE` dispatch
    /// arm silently drops requests when this is `None`, mirroring
    /// `input_injector`'s pattern.
    pub(crate) display_controller: Option<Arc<dyn crate::transport::display::DisplayController>>,
    /// Where the full compare's verdict on each frame goes, for the server's
    /// damage safety net. `None` on the paths that have no such consumer.
    pub(crate) feedback: Option<Arc<crate::feedback::FeedbackSink>>,
    /// Scale most recently advertised by `DisplayInfoMsg`. Carried forward
    /// into every subsequent `set_output` call so a later resize doesn't
    /// silently reset the user's DPI. Defaults to `DEFAULT_SCALE_MILLI`
    /// (1.0) so a client that never sends `DisplayInfo` sees no change.
    pub(super) display_scale_milli: u16,
    /// A `DisplayMode` request awaiting its debounce deadline. Overwritten
    /// (not queued) by every new `DisplayMode`, which is what collapses a
    /// resize drag's continuous stream of requests into a single applied
    /// change. `on_timeout` clears this once it fires.
    pub(super) pending_display_mode: Option<PendingDisplayMode>,
}

/// How long to wait after the last `DisplayMode` before applying it.
///
/// **A guess, not a measurement.** Roughly the pause a person makes on
/// releasing a window edge, and far longer than the 2.6-4.9 ms a resolution
/// change costs, so being wrong means latency on the last
/// resize rather than thrash. If it proves wrong, measure a real resize
/// drag rather than guessing again.
pub(super) const DISPLAY_MODE_DEBOUNCE_US: u64 = 250_000;

/// CVT rounds h_active UP to a multiple of 8 (verified: `cvt 1283 817 60 -r`
/// yields a 1288-wide mode). Align requested widths DOWN to this instead:
/// a mode wider than the client's window crops the remote desktop
/// off-screen, while a narrower one leaves a harmless border.
const MODE_WIDTH_GRANULARITY: u16 = 8;

/// Floor so that aligning down, or a client dragging a window to nothing,
/// cannot ask X for a degenerate mode.
pub(super) const MIN_MODE_WIDTH: u16 = 320;

pub(super) const MIN_MODE_HEIGHT: u16 = 240;

/// A `DisplayMode` request awaiting the debounce deadline. Stores the size
/// **as the client asked for it**: `on_timeout` clamps, aligns and floors it
/// (see `clamp_and_align_mode`) when the deadline passes, so the controller's
/// `ceiling()` -- a synchronous round trip to the X server -- is queried once
/// per applied mode, not once per message of a resize drag.
pub(super) struct PendingDisplayMode {
    pub(super) width: u16,
    pub(super) height: u16,
    /// Microseconds since `IoBridge::epoch` (same clock as the classifier's
    /// `now_us`, i.e. `now_std().duration_since(self.epoch)`, the same
    /// epoch-relative clock the classifier's dwell timers use) at which this
    /// becomes due.
    pub(super) deadline_us: u64,
}

/// Clamp a requested mode to the controller's ceiling, then align the width
/// down to `MODE_WIDTH_GRANULARITY`, then apply the floors. Order matters:
/// aligning down AFTER clamping guarantees the result never exceeds the
/// ceiling even when the ceiling itself isn't a multiple of the granularity;
/// aligning first and clamping second would not have that guarantee. Height
/// is only clamped and floored -- CVT's granularity constraint is
/// horizontal-only.
pub(super) fn clamp_and_align_mode(
    requested_w: u16,
    requested_h: u16,
    ceiling: (u16, u16),
) -> (u16, u16) {
    // Whatever the controller reports, never a mode the tile grid cannot
    // address (254 tiles of 32 px per axis, the wire's one-byte coordinates).
    let grid = u16::try_from(crate::tile::MAX_SERVED_DIMENSION).unwrap_or(u16::MAX);
    let w = requested_w.min(ceiling.0).min(grid);
    let h = requested_h.min(ceiling.1).min(grid);
    let w = (w / MODE_WIDTH_GRANULARITY) * MODE_WIDTH_GRANULARITY;
    (w.max(MIN_MODE_WIDTH), h.max(MIN_MODE_HEIGHT))
}

impl HostIo {
    pub(crate) fn on_timeout(&mut self, now_us: u64) {
        let Some(pending) = self.pending_display_mode.as_ref() else {
            return;
        };
        // Diagnostic for the open display-mode defect: the e2e shows a pending mode
        // stored and never applied, with no log from either arm below. This
        // line distinguishes "deadline never reached" from "loop never woke"
        // -- run the server with
        // `RUST_LOG=ghostframe_lib::transport::io_bridge=trace` to see it.
        // Left in (at trace) rather than deleted because reproducing the
        // failure needs a container rebuild, which is expensive.
        tracing::trace!(
            target: LOG_TARGET,
            now_us,
            deadline_us = pending.deadline_us,
            due = now_us >= pending.deadline_us,
            has_controller = self.display_controller.is_some(),
            "m4b-diag: on_timeout saw a pending display mode"
        );
        if now_us < pending.deadline_us {
            return;
        }
        let PendingDisplayMode {
            width: requested_w,
            height: requested_h,
            ..
        } = self
            .pending_display_mode
            .take()
            .expect("checked Some above");
        if let Some(ctl) = self.display_controller.as_ref() {
            let (width, height) = clamp_and_align_mode(requested_w, requested_h, ctl.ceiling());
            match ctl.set_output(width, height, self.display_scale_milli) {
                Ok(()) => {
                    tracing::info!(
                        target: LOG_TARGET,
                        requested_w,
                        requested_h,
                        width,
                        height,
                        scale_milli = self.display_scale_milli,
                        "display mode applied"
                    );
                }
                Err(e) => {
                    tracing::warn!(target: LOG_TARGET, width, height, error = %e, "display mode apply failed");
                }
            }
        }
    }
}
