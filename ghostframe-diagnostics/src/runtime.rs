// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process-local diagnostics runtime gate.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Default capture window length in milliseconds.
pub const DEFAULT_CAPTURE_TTL_MS: u64 = 60_000;
/// Longest capture window a caller may request, in milliseconds.
pub const MAX_CAPTURE_TTL_MS: u64 = 600_000;

/// Whether detailed diagnostics capture is closed or active.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Off,
    Capture,
}

/// Public view of the runtime gate's current capture window.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CaptureStatus {
    pub mode: Mode,
    pub window_start_ms: Option<u64>,
    pub window_end_ms: Option<u64>,
    pub generation: u64,
}

#[derive(Debug, Default)]
struct Window {
    mode: Mode,
    window_start_ms: Option<u64>,
    window_end_ms: Option<u64>,
    generation: u64,
}

#[derive(Debug, Default)]
struct Inner {
    active: AtomicBool,
    state: Mutex<Window>,
}

/// Shared process-local diagnostics gate.
///
/// The hot path reads only `active`; the mutex is taken only when the gate is
/// on (to check expiry) or when changing state.
#[derive(Clone, Debug, Default)]
pub struct Diagnostics {
    inner: Arc<Inner>,
}

impl Diagnostics {
    /// Create a gate that starts in [`Mode::Off`]. `now_ms` is reserved for
    /// callers that share a monotonic clock across the process.
    pub fn new(_now_ms: u64) -> Self {
        Self::default()
    }

    /// Turn capture on, or extend the deadline if already capturing.
    ///
    /// `None` or `Some(0)` selects [`DEFAULT_CAPTURE_TTL_MS`]; the result is
    /// clamped to at most [`MAX_CAPTURE_TTL_MS`] (and at least 1 ms).
    pub fn enable(&self, now_ms: u64, ttl_ms: Option<u64>) -> CaptureStatus {
        let ttl = normalize_ttl(ttl_ms);
        let deadline = now_ms.saturating_add(ttl);
        let mut window = lock_window(&self.inner);
        let still_capturing =
            window.mode == Mode::Capture && window.window_end_ms.is_some_and(|end| now_ms < end);
        if !still_capturing && window.mode == Mode::Capture {
            expire_locked(&mut window, &self.inner.active);
        }
        if still_capturing {
            window.window_end_ms = Some(deadline);
        } else {
            window.mode = Mode::Capture;
            window.window_start_ms = Some(now_ms);
            window.window_end_ms = Some(deadline);
            window.generation = window.generation.wrapping_add(1);
            self.inner.active.store(true, Ordering::Release);
        }
        capture_status(&window)
    }

    /// Stop capture immediately and clear the window.
    pub fn disable(&self, _now_ms: u64) -> CaptureStatus {
        self.turn_off()
    }

    /// Stop capture immediately and clear the window (capture rings are
    /// cleared by the capture hook, not by this gate).
    pub fn clear(&self, _now_ms: u64) -> CaptureStatus {
        self.turn_off()
    }

    /// True while capture is on and the window has not expired.
    pub fn is_capturing(&self, now_ms: u64) -> bool {
        self.capturing_status(|| now_ms).is_some()
    }

    /// The current capture status if the gate is active and unexpired,
    /// reading the clock through `now_ms` only after the atomic fast-path
    /// says capture may be on. `None` is off/expired and never calls the
    /// clock closure, so a disabled hot path pays only the atomic load.
    pub fn capturing_status(&self, now_ms: impl FnOnce() -> u64) -> Option<CaptureStatus> {
        if !self.inner.active.load(Ordering::Acquire) {
            return None;
        }
        let now = now_ms();
        let mut window = lock_window(&self.inner);
        if window.mode != Mode::Capture {
            self.inner.active.store(false, Ordering::Release);
            return None;
        }
        if window.window_end_ms.is_some_and(|end| now < end) {
            return Some(capture_status(&window));
        }
        expire_locked(&mut window, &self.inner.active);
        None
    }

    /// Report the current status, expiring the window if its deadline passed.
    pub fn status(&self, now_ms: u64) -> CaptureStatus {
        let mut window = lock_window(&self.inner);
        if window.mode == Mode::Capture && window.window_end_ms.is_none_or(|end| now_ms >= end) {
            expire_locked(&mut window, &self.inner.active);
        } else if window.mode == Mode::Off {
            self.inner.active.store(false, Ordering::Release);
        }
        capture_status(&window)
    }

    /// Deadline of the current capture window, if capture is on.
    pub fn expiry_ms(&self) -> Option<u64> {
        if !self.inner.active.load(Ordering::Acquire) {
            return None;
        }
        let window = lock_window(&self.inner);
        if window.mode == Mode::Capture {
            window.window_end_ms
        } else {
            None
        }
    }

    fn turn_off(&self) -> CaptureStatus {
        let mut window = lock_window(&self.inner);
        window.mode = Mode::Off;
        window.window_start_ms = None;
        window.window_end_ms = None;
        window.generation = window.generation.wrapping_add(1);
        self.inner.active.store(false, Ordering::Release);
        capture_status(&window)
    }
}

fn lock_window(inner: &Inner) -> std::sync::MutexGuard<'_, Window> {
    inner.state.lock().unwrap_or_else(|e| e.into_inner())
}

fn normalize_ttl(ttl_ms: Option<u64>) -> u64 {
    match ttl_ms.unwrap_or(DEFAULT_CAPTURE_TTL_MS) {
        0 => DEFAULT_CAPTURE_TTL_MS,
        ttl => ttl.clamp(1, MAX_CAPTURE_TTL_MS),
    }
}

fn expire_locked(window: &mut Window, active: &AtomicBool) {
    if window.mode != Mode::Off {
        window.mode = Mode::Off;
        window.window_start_ms = None;
        window.window_end_ms = None;
        window.generation = window.generation.wrapping_add(1);
    }
    active.store(false, Ordering::Release);
}

fn capture_status(window: &Window) -> CaptureStatus {
    CaptureStatus {
        mode: window.mode,
        window_start_ms: window.window_start_ms,
        window_end_ms: window.window_end_ms,
        generation: window.generation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_is_off() {
        let d = Diagnostics::new(0);
        let s = d.status(0);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 0);
        assert!(!d.is_capturing(0));
        assert_eq!(d.expiry_ms(), None);
    }

    #[test]
    fn enable_sets_window_and_expires() {
        let d = Diagnostics::new(0);
        let s = d.enable(1000, None);
        assert_eq!(s.mode, Mode::Capture);
        assert_eq!(s.window_start_ms, Some(1000));
        assert_eq!(s.window_end_ms, Some(61_000));
        assert_eq!(s.generation, 1);
        assert_eq!(d.expiry_ms(), Some(61_000));
        assert!(d.is_capturing(1000));
        assert!(d.is_capturing(60_999));
        assert!(!d.is_capturing(61_000));
        assert_eq!(d.expiry_ms(), None);
        let s = d.status(61_000);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert!(s.generation > 1);
    }

    #[test]
    fn ttl_zero_means_default_and_values_clamp_to_max() {
        let d = Diagnostics::new(0);
        let s = d.enable(100, Some(0));
        assert_eq!(s.window_end_ms, Some(100 + DEFAULT_CAPTURE_TTL_MS));
        d.disable(100);

        let s = d.enable(200, Some(u64::MAX));
        assert_eq!(s.window_end_ms, Some(200 + MAX_CAPTURE_TTL_MS));
        d.disable(200);

        let s = d.enable(300, Some(700_000));
        assert_eq!(s.window_end_ms, Some(300 + MAX_CAPTURE_TTL_MS));

        let s = d.enable(400, Some(1));
        assert_eq!(s.window_end_ms, Some(401));
        assert!(d.is_capturing(400));
        assert!(!d.is_capturing(401));
    }

    #[test]
    fn second_enable_extends_without_new_generation() {
        let d = Diagnostics::new(0);
        let s1 = d.enable(1000, None);
        assert_eq!(s1.generation, 1);
        let s2 = d.enable(5000, Some(5000));
        assert_eq!(s2.generation, s1.generation);
        assert_eq!(s2.mode, Mode::Capture);
        assert_eq!(s2.window_start_ms, Some(1000));
        assert_eq!(s2.window_end_ms, Some(10_000));
        assert!(d.is_capturing(9_999));
        assert!(!d.is_capturing(10_000));

        // After expiry, a new enable is off -> on and gets a new generation.
        let before = d.status(10_000).generation;
        let s3 = d.enable(20_000, None);
        assert_eq!(s3.mode, Mode::Capture);
        assert_eq!(s3.window_start_ms, Some(20_000));
        assert!(s3.generation > before);
    }

    #[test]
    fn disable_and_clear_turn_off_and_clear_window() {
        let d = Diagnostics::new(0);
        d.enable(1000, None);
        let s = d.disable(2000);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 2);
        assert!(!d.is_capturing(2000));
        assert_eq!(d.expiry_ms(), None);

        let s = d.enable(3000, Some(100));
        assert_eq!(s.generation, 3);
        assert_eq!(d.expiry_ms(), Some(3100));
        let s = d.clear(3010);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 4);
        assert!(!d.is_capturing(3010));
        assert_eq!(d.expiry_ms(), None);
    }

    #[test]
    fn status_after_expiry_reports_off() {
        let d = Diagnostics::new(0);
        d.enable(1000, Some(100));
        assert!(d.is_capturing(1050));
        let s = d.status(1100);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(d.expiry_ms(), None);
    }

    #[test]
    fn default_matches_new_off() {
        let d = Diagnostics::default();
        assert_eq!(d.status(0), d.status(123_456));
        assert_eq!(d.status(0).mode, Mode::Off);
    }

    #[test]
    fn capturing_status_reads_the_clock_only_when_active() {
        let d = Diagnostics::new(0);
        let calls = std::cell::Cell::new(0);
        let off = d.capturing_status(|| {
            calls.set(calls.get() + 1);
            1_000
        });
        assert!(off.is_none());
        assert_eq!(calls.get(), 0, "off path never calls the clock closure");

        let s = d.enable(1_000, Some(100));
        let active = d.capturing_status(|| {
            calls.set(calls.get() + 1);
            1_050
        });
        assert_eq!(active.map(|s| s.generation), Some(s.generation));
        assert_eq!(calls.get(), 1);
        let expired = d.capturing_status(|| {
            calls.set(calls.get() + 1);
            1_100
        });
        assert!(expired.is_none());
        assert_eq!(calls.get(), 2);
        assert!(!d.is_capturing(1_100));
    }
}
