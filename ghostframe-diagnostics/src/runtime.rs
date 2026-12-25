// SPDX-License-Identifier: MIT OR Apache-2.0
//! Process-local diagnostics runtime gate.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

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

/// Opaque id for one timed collection lease. `instance` distinguishes one
/// diagnostics daemon process from a restarted successor listening on the same
/// control socket; `id` distinguishes concurrent collections within it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CollectionLease {
    pub instance: u64,
    pub id: u64,
}

#[derive(Debug, Default)]
struct Window {
    mode: Mode,
    window_start_ms: Option<u64>,
    window_end_ms: Option<u64>,
    generation: u64,
    /// Monotonic deadline used for expiry decisions. The Unix timestamps above
    /// are only for snapshots/manifests and never drive expiry.
    mono_deadline_ms: Option<u64>,
    /// The process owner explicitly enabled capture; collection leases ending
    /// must not stop it.
    manual: bool,
    /// Active timed collection leases. Each lease carries the daemon instance
    /// and a monotonic id, so neither an older generation's release nor a
    /// release replayed to a restarted daemon can decrement or end a newer
    /// capture window.
    collections: Vec<CollectionLease>,
    /// Monotonic per-instance allocator for collection lease ids; never reset
    /// on expiry.
    next_lease: u64,
}

#[derive(Clone)]
struct MonotonicClock(Arc<dyn Fn() -> u64 + Send + Sync>);

impl std::fmt::Debug for MonotonicClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MonotonicClock(..)")
    }
}

fn system_monotonic_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    Instant::now()
        .saturating_duration_since(start)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[derive(Debug)]
struct Inner {
    active: AtomicBool,
    state: Mutex<Window>,
    clock: MonotonicClock,
    /// Random per-runtime instance id included in collection leases so a
    /// restarted daemon cannot accept a release issued to its predecessor.
    instance: u64,
}

fn new_instance_id() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seed = *SEED.get_or_init(|| {
        use std::io::Read;
        let mut bytes = [0u8; 8];
        if std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut bytes))
            .is_ok()
        {
            let value = u64::from_le_bytes(bytes);
            if value != 0 {
                return value;
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        nanos ^ (u64::from(std::process::id()) << 32) ^ 0x9E37_79B9_7F4A_7C15
    });
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    seed.wrapping_add(sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15)) | 1
}

/// Shared process-local diagnostics gate.
///
/// The hot path reads only `active`; the mutex is taken only when the gate is
/// on (to check expiry) or when changing state.
#[derive(Clone, Debug)]
pub struct Diagnostics {
    inner: Arc<Inner>,
}

impl Default for Diagnostics {
    fn default() -> Self {
        Self::new(0)
    }
}

impl Diagnostics {
    /// Create a gate that starts in [`Mode::Off`]. `now_ms` is retained for
    /// call-site compatibility; expiry uses `Instant` internally.
    pub fn new(_now_ms: u64) -> Self {
        Self::with_monotonic_clock(system_monotonic_ms)
    }

    /// Create a gate backed by an explicit monotonic millisecond clock.
    ///
    /// Production uses [`Diagnostics::new`]; deterministic tests use this to
    /// advance time without sleeping and to prove wall-clock changes do not
    /// move the expiry deadline.
    pub fn with_monotonic_clock(monotonic_ms: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            inner: Arc::new(Inner {
                active: AtomicBool::new(false),
                state: Mutex::new(Window::default()),
                clock: MonotonicClock(Arc::new(monotonic_ms)),
                instance: new_instance_id(),
            }),
        }
    }

    fn mono_now(&self) -> u64 {
        (self.inner.clock.0)()
    }

    /// This diagnostics runtime's random process-instance id. Collection
    /// leases and control replies carry it so a timed collector can tell a
    /// replacement daemon from the one it started.
    pub fn instance_id(&self) -> u64 {
        self.inner.instance
    }

    fn still_capturing_locked(window: &Window, mono_now: u64) -> bool {
        window.mode == Mode::Capture && window.mono_deadline_ms.is_some_and(|end| mono_now < end)
    }

    /// Turn manual capture on, or extend the deadline if already capturing.
    ///
    /// `None` or `Some(0)` selects [`DEFAULT_CAPTURE_TTL_MS`]; the result is
    /// clamped to at most [`MAX_CAPTURE_TTL_MS`] (and at least 1 ms).
    pub fn enable(&self, now_ms: u64, ttl_ms: Option<u64>) -> CaptureStatus {
        self.start_window(now_ms, ttl_ms, true)
    }

    /// Start or extend capture on behalf of a timed collection. Returns the
    /// resulting status and a unique lease identifier; the collection must
    /// later pass that identifier to [`Self::end_collection`]. Ending a lease
    /// only stops capture when it is the last collection and no manual capture
    /// remains. A collection never shortens an existing later deadline.
    pub fn begin_collection(
        &self,
        now_ms: u64,
        ttl_ms: Option<u64>,
    ) -> (CaptureStatus, CollectionLease) {
        let ttl = normalize_ttl(ttl_ms);
        let mono_now = self.mono_now();
        let deadline_mono = mono_now.saturating_add(ttl);
        let deadline_wall = now_ms.saturating_add(ttl);
        let mut window = lock_window(&self.inner);
        let still_capturing = Self::still_capturing_locked(&window, mono_now);
        if !still_capturing && window.mode == Mode::Capture {
            expire_locked(&mut window, &self.inner.active);
        }
        let id = if window.next_lease == 0 {
            1
        } else {
            window.next_lease
        };
        window.next_lease = id.wrapping_add(1);
        let lease = CollectionLease {
            instance: self.inner.instance,
            id,
        };
        if still_capturing {
            // Preserve a later deadline from an operator or concurrent
            // collection; keep wall and monotonic deadlines consistent.
            if deadline_mono > window.mono_deadline_ms.unwrap_or(0) {
                window.window_end_ms = Some(deadline_wall);
                window.mono_deadline_ms = Some(deadline_mono);
            }
            window.collections.push(lease);
        } else {
            window.mode = Mode::Capture;
            window.window_start_ms = Some(now_ms);
            window.window_end_ms = Some(deadline_wall);
            window.generation = window.generation.wrapping_add(1);
            window.mono_deadline_ms = Some(deadline_mono);
            window.manual = false;
            window.collections.clear();
            window.collections.push(lease);
            self.inner.active.store(true, Ordering::Release);
        }
        (capture_status(&window), lease)
    }

    fn start_window(&self, now_ms: u64, ttl_ms: Option<u64>, manual: bool) -> CaptureStatus {
        if !manual {
            return self.begin_collection(now_ms, ttl_ms).0;
        }
        let ttl = normalize_ttl(ttl_ms);
        let mono_now = self.mono_now();
        let deadline_mono = mono_now.saturating_add(ttl);
        let deadline_wall = now_ms.saturating_add(ttl);
        let mut window = lock_window(&self.inner);
        let still_capturing = Self::still_capturing_locked(&window, mono_now);
        if !still_capturing && window.mode == Mode::Capture {
            expire_locked(&mut window, &self.inner.active);
        }
        if still_capturing {
            window.window_end_ms = Some(deadline_wall);
            window.mono_deadline_ms = Some(deadline_mono);
            window.manual = true;
        } else {
            window.mode = Mode::Capture;
            window.window_start_ms = Some(now_ms);
            window.window_end_ms = Some(deadline_wall);
            window.generation = window.generation.wrapping_add(1);
            window.mono_deadline_ms = Some(deadline_mono);
            window.manual = true;
            window.collections.clear();
            self.inner.active.store(true, Ordering::Release);
        }
        capture_status(&window)
    }

    /// Release a timed collection lease. Stale, already-released or
    /// predecessor-daemon leases are ignored, so an older collection (or a
    /// cleanup replayed after daemon restart) can never decrement or end a
    /// newer capture generation. Capture stops only when the last current
    /// lease ends with no manual capture active.
    pub fn end_collection(&self, _now_ms: u64, lease: CollectionLease) -> CaptureStatus {
        if lease.instance != self.inner.instance {
            return self.status(_now_ms);
        }
        let mono_now = self.mono_now();
        let mut window = lock_window(&self.inner);
        if window.mode == Mode::Capture && !Self::still_capturing_locked(&window, mono_now) {
            expire_locked(&mut window, &self.inner.active);
        }
        if window.mode == Mode::Capture
            && let Some(index) = window.collections.iter().position(|id| *id == lease)
        {
            window.collections.swap_remove(index);
            if window.collections.is_empty() && !window.manual {
                turn_off_locked(&mut window, &self.inner.active);
            }
        }
        capture_status(&window)
    }

    /// Stop capture immediately and clear the window (manual authority).
    pub fn disable(&self, _now_ms: u64) -> CaptureStatus {
        self.turn_off()
    }

    /// Stop capture immediately and clear the window (manual authority).
    pub fn clear(&self, _now_ms: u64) -> CaptureStatus {
        self.turn_off()
    }

    /// True while capture is on and the monotonic window has not expired.
    pub fn is_capturing(&self) -> bool {
        self.capturing_status().is_some()
    }

    /// Cheap off-path hint: the gate's atomic active flag without a clock read
    /// or lock. May be stale (an expired window can read `true` until the next
    /// status check); use it only to skip optional diagnostics work.
    pub fn maybe_capturing(&self) -> bool {
        self.inner.active.load(Ordering::Acquire)
    }

    /// The current capture status if the gate is active and unexpired.
    ///
    /// The atomic fast path returns immediately when off, without reading the
    /// monotonic clock. `None` means off/expired.
    pub fn capturing_status(&self) -> Option<CaptureStatus> {
        if !self.inner.active.load(Ordering::Acquire) {
            return None;
        }
        let now = self.mono_now();
        let mut window = lock_window(&self.inner);
        if window.mode != Mode::Capture {
            self.inner.active.store(false, Ordering::Release);
            return None;
        }
        if Self::still_capturing_locked(&window, now) {
            return Some(capture_status(&window));
        }
        expire_locked(&mut window, &self.inner.active);
        None
    }

    /// Report the current status, expiring the window if its monotonic
    /// deadline passed.
    pub fn status(&self, _now_ms: u64) -> CaptureStatus {
        let mono_now = self.mono_now();
        let mut window = lock_window(&self.inner);
        if window.mode == Mode::Capture && !Self::still_capturing_locked(&window, mono_now) {
            expire_locked(&mut window, &self.inner.active);
        } else if window.mode == Mode::Off {
            self.inner.active.store(false, Ordering::Release);
        }
        capture_status(&window)
    }

    /// Wall-clock Unix deadline of the current capture window, if still
    /// unexpired. Diagnostics expiry uses the monotonic deadline internally.
    pub fn expiry_ms(&self) -> Option<u64> {
        self.capturing_status()
            .and_then(|status| status.window_end_ms)
    }

    fn turn_off(&self) -> CaptureStatus {
        let mut window = lock_window(&self.inner);
        turn_off_locked(&mut window, &self.inner.active);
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
        window.mono_deadline_ms = None;
        window.manual = false;
        window.collections.clear();
        window.generation = window.generation.wrapping_add(1);
    }
    active.store(false, Ordering::Release);
}

fn turn_off_locked(window: &mut Window, active: &AtomicBool) {
    window.mode = Mode::Off;
    window.window_start_ms = None;
    window.window_end_ms = None;
    window.mono_deadline_ms = None;
    window.manual = false;
    window.collections.clear();
    window.generation = window.generation.wrapping_add(1);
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
    use std::sync::atomic::AtomicU64;

    fn test_diag() -> (Diagnostics, Arc<AtomicU64>) {
        let clock = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&clock);
        let diag = Diagnostics::with_monotonic_clock(move || tick.load(Ordering::Relaxed));
        (diag, clock)
    }

    #[test]
    fn new_is_off() {
        let (d, _clock) = test_diag();
        let s = d.status(0);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 0);
        assert!(!d.is_capturing());
        assert_eq!(d.expiry_ms(), None);
    }

    #[test]
    fn enable_sets_window_and_expires() {
        let (d, clock) = test_diag();
        clock.store(1_000, Ordering::Relaxed);
        let s = d.enable(1000, None);
        assert_eq!(s.mode, Mode::Capture);
        assert_eq!(s.window_start_ms, Some(1000));
        assert_eq!(s.window_end_ms, Some(61_000));
        assert_eq!(s.generation, 1);
        assert_eq!(d.expiry_ms(), Some(61_000));
        clock.store(60_999, Ordering::Relaxed);
        assert!(d.is_capturing());
        clock.store(61_000, Ordering::Relaxed);
        assert!(!d.is_capturing());
        assert_eq!(d.expiry_ms(), None);
        let s = d.status(61_000);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert!(s.generation > 1);
    }

    #[test]
    fn ttl_zero_means_default_and_values_clamp_to_max() {
        let (d, clock) = test_diag();
        let s = d.enable(100, Some(0));
        assert_eq!(s.window_end_ms, Some(100 + DEFAULT_CAPTURE_TTL_MS));
        d.disable(100);

        let s = d.enable(200, Some(u64::MAX));
        assert_eq!(s.window_end_ms, Some(200 + MAX_CAPTURE_TTL_MS));
        d.disable(200);

        let s = d.enable(300, Some(700_000));
        assert_eq!(s.window_end_ms, Some(300 + MAX_CAPTURE_TTL_MS));

        clock.store(0, Ordering::Relaxed);
        let s = d.enable(400, Some(1));
        assert_eq!(s.window_end_ms, Some(401));
        assert!(d.is_capturing());
        clock.store(1, Ordering::Relaxed);
        assert!(!d.is_capturing());
    }

    #[test]
    fn second_enable_extends_without_new_generation() {
        let (d, clock) = test_diag();
        let s1 = d.enable(1000, None);
        assert_eq!(s1.generation, 1);
        clock.store(5000, Ordering::Relaxed);
        let s2 = d.enable(5000, Some(5000));
        assert_eq!(s2.generation, s1.generation);
        assert_eq!(s2.mode, Mode::Capture);
        assert_eq!(s2.window_start_ms, Some(1000));
        assert_eq!(s2.window_end_ms, Some(10_000));
        clock.store(9_999, Ordering::Relaxed);
        assert!(d.is_capturing());
        clock.store(10_000, Ordering::Relaxed);
        assert!(!d.is_capturing());

        // After expiry, a new enable is off -> on and gets a new generation.
        let before = d.status(10_000).generation;
        clock.store(20_000, Ordering::Relaxed);
        let s3 = d.enable(20_000, None);
        assert_eq!(s3.mode, Mode::Capture);
        assert_eq!(s3.window_start_ms, Some(20_000));
        assert!(s3.generation > before);
    }

    #[test]
    fn disable_and_clear_turn_off_and_clear_window() {
        let (d, clock) = test_diag();
        d.enable(1000, None);
        clock.store(2000, Ordering::Relaxed);
        let s = d.disable(2000);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 2);
        assert!(!d.is_capturing());
        assert_eq!(d.expiry_ms(), None);

        clock.store(3000, Ordering::Relaxed);
        let s = d.enable(3000, Some(100));
        assert_eq!(s.generation, 3);
        assert_eq!(d.expiry_ms(), Some(3100));
        clock.store(3010, Ordering::Relaxed);
        let s = d.clear(3010);
        assert_eq!(s.mode, Mode::Off);
        assert_eq!(s.window_start_ms, None);
        assert_eq!(s.window_end_ms, None);
        assert_eq!(s.generation, 4);
        assert!(!d.is_capturing());
        assert_eq!(d.expiry_ms(), None);
    }

    #[test]
    fn status_after_expiry_reports_off() {
        let (d, clock) = test_diag();
        d.enable(1000, Some(100));
        clock.store(50, Ordering::Relaxed);
        assert!(d.is_capturing());
        clock.store(100, Ordering::Relaxed);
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
        let ticks = Arc::new(AtomicU64::new(0));
        let calls = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&ticks);
        let count = Arc::clone(&calls);
        let d = Diagnostics::with_monotonic_clock(move || {
            count.fetch_add(1, Ordering::Relaxed);
            tick.load(Ordering::Relaxed)
        });
        assert!(d.capturing_status().is_none());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "off path never reads the monotonic clock"
        );

        let s = d.enable(1_000, Some(100));
        assert_eq!(
            d.capturing_status().map(|s| s.generation),
            Some(s.generation)
        );
        assert!(calls.load(Ordering::Relaxed) > 0);
        let before_expire = calls.load(Ordering::Relaxed);
        ticks.store(100, Ordering::Relaxed);
        assert!(d.capturing_status().is_none());
        assert!(calls.load(Ordering::Relaxed) > before_expire);
        assert!(!d.is_capturing());
    }

    #[test]
    fn maybe_capturing_is_an_atomic_off_path_hint() {
        let ticks = Arc::new(AtomicU64::new(0));
        let calls = Arc::new(AtomicU64::new(0));
        let tick = Arc::clone(&ticks);
        let count = Arc::clone(&calls);
        let d = Diagnostics::with_monotonic_clock(move || {
            count.fetch_add(1, Ordering::Relaxed);
            tick.load(Ordering::Relaxed)
        });
        assert!(!d.maybe_capturing());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        d.enable(1_000, Some(100));
        // `enable` itself reads the clock for the deadline; the hint must not.
        calls.store(0, Ordering::Relaxed);
        assert!(d.maybe_capturing());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "hint never reads the clock"
        );
        d.disable(1_000);
        calls.store(0, Ordering::Relaxed);
        assert!(!d.maybe_capturing());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "hint never reads the clock, even when turning off"
        );
    }

    #[test]
    fn wall_clock_changes_do_not_extend_or_end_the_monotonic_ttl() {
        let (d, clock) = test_diag();
        let s = d.enable(1_000, Some(1_000));
        assert_eq!(s.window_end_ms, Some(2_000));
        clock.store(999, Ordering::Relaxed);
        // A huge wall-clock jump must not postpone the monotonic deadline.
        assert_eq!(d.status(u64::MAX / 2).mode, Mode::Capture);
        // A backwards wall-clock jump must not extend an expired window.
        clock.store(1_000, Ordering::Relaxed);
        assert_eq!(d.status(1).mode, Mode::Off);
    }

    #[test]
    fn collection_leases_preserve_manual_and_other_collections() {
        let (d, clock) = test_diag();
        let (a, lease_a) = d.begin_collection(1_000, Some(5_000));
        assert_eq!(a.mode, Mode::Capture);
        let (b, lease_b) = d.begin_collection(2_000, Some(5_000));
        assert_eq!(b.generation, a.generation, "extension keeps generation");
        assert_ne!(lease_a, lease_b);
        clock.store(3_000, Ordering::Relaxed);
        let after_a = d.end_collection(3_000, lease_a);
        assert_eq!(
            after_a.mode,
            Mode::Capture,
            "second collection is still active"
        );
        let after_b = d.end_collection(3_100, lease_b);
        assert_eq!(after_b.mode, Mode::Off);
        assert!(after_b.generation > after_a.generation);

        // A collection started while manual capture is active must leave the
        // manual window running after the collection ends.
        clock.store(4_000, Ordering::Relaxed);
        d.enable(4_000, Some(10_000));
        let (_, manual_lease) = d.begin_collection(4_100, Some(1_000));
        let after = d.end_collection(4_200, manual_lease);
        assert_eq!(after.mode, Mode::Capture);
        assert_eq!(after.window_start_ms, Some(4_000));
        d.disable(4_300);
        assert_eq!(d.status(4_300).mode, Mode::Off);

        // Explicit disable wins even if a collection later tries to end.
        let (_, disabled_lease) = d.begin_collection(5_000, Some(1_000));
        d.disable(5_100);
        assert_eq!(d.end_collection(5_200, disabled_lease).mode, Mode::Off);
    }

    #[test]
    fn stale_collection_lease_cannot_end_or_decrement_new_generation() {
        let (d, clock) = test_diag();
        let (old, old_lease) = d.begin_collection(1_000, Some(1_000));
        assert_eq!(old.mode, Mode::Capture);
        clock.store(1_000, Ordering::Relaxed);
        let (new, new_lease) = d.begin_collection(2_000, Some(5_000));
        assert!(new.generation > old.generation);
        assert_ne!(old_lease, new_lease);

        let after_old = d.end_collection(2_100, old_lease);
        assert_eq!(
            after_old.mode,
            Mode::Capture,
            "an earlier generation's release is rejected"
        );
        assert_eq!(after_old.generation, new.generation);
        let after_new = d.end_collection(2_200, new_lease);
        assert_eq!(after_new.mode, Mode::Off);

        // Repeating a released lease cannot affect a later same-generation
        // collection either.
        d.enable(3_000, Some(10_000));
        let (_, retained) = d.begin_collection(3_100, Some(5_000));
        d.end_collection(3_200, retained);
        let (_, next) = d.begin_collection(3_300, Some(5_000));
        assert_eq!(d.end_collection(3_400, retained).mode, Mode::Capture);
        assert_eq!(d.end_collection(3_500, next).mode, Mode::Capture);
        d.disable(3_600);
    }

    #[test]
    fn collection_lease_from_another_daemon_instance_is_rejected() {
        let (first, first_clock) = test_diag();
        let (successor, successor_clock) = test_diag();
        first_clock.store(1_000, Ordering::Relaxed);
        successor_clock.store(1_000, Ordering::Relaxed);
        let (_, predecessor_lease) = first.begin_collection(1_000, Some(5_000));
        let (running, successor_lease) = successor.begin_collection(1_000, Some(5_000));
        assert_eq!(running.mode, Mode::Capture);
        assert_ne!(predecessor_lease.instance, successor_lease.instance);

        // A cleanup that reconnects to the restarted daemon carries the old
        // instance and must leave the successor's window active.
        let after_stale = successor.end_collection(2_000, predecessor_lease);
        assert_eq!(after_stale.mode, Mode::Capture);
        let after_own = successor.end_collection(2_100, successor_lease);
        assert_eq!(after_own.mode, Mode::Off);
    }

    #[test]
    fn collection_start_never_shortens_an_existing_deadline() {
        let (d, clock) = test_diag();
        clock.store(1_000, Ordering::Relaxed);
        let manual = d.enable(1_000, Some(10_000));
        let (started, lease) = d.begin_collection(2_000, Some(1_000));
        assert_eq!(started.window_end_ms, manual.window_end_ms);
        assert_eq!(started.generation, manual.generation);
        assert_eq!(d.expiry_ms(), Some(11_000));
        assert!(clock_advance_is_capturing(&d, &clock, 10_999));
        // Release the shorter collection: the manual deadline still governs.
        assert_eq!(d.end_collection(3_000, lease).mode, Mode::Capture);
        clock.store(11_000, Ordering::Relaxed);
        assert_eq!(d.status(11_000).mode, Mode::Off);

        // Concurrent collections likewise keep the later wall deadline.
        clock.store(12_000, Ordering::Relaxed);
        let (long, long_lease) = d.begin_collection(12_000, Some(10_000));
        let (short, short_lease) = d.begin_collection(13_000, Some(2_000));
        assert_eq!(short.window_end_ms, long.window_end_ms);
        assert_eq!(short.window_end_ms, Some(22_000));
        clock.store(21_999, Ordering::Relaxed);
        assert!(d.is_capturing());
        assert_eq!(d.end_collection(22_000, long_lease).mode, Mode::Capture);
        assert_eq!(d.end_collection(22_100, short_lease).mode, Mode::Off);
    }

    fn clock_advance_is_capturing(d: &Diagnostics, clock: &AtomicU64, at: u64) -> bool {
        clock.store(at, Ordering::Relaxed);
        d.is_capturing()
    }
}
