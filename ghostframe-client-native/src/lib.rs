// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native client library for `ghostframe-client-capi`.
//!
//! Owns the tsnet transport, a net, a decode and a render thread, and exposes
//! an idiomatic Rust [`Client`] API that `ghostframe-client-capi` wraps in
//! a C ABI.
//!
//! - [`bootstrap`]: fetches and pins the server's WebTransport cert hash
//!   over `/config.json`.
//! - [`event`]: an eventfd-backed queue the host adds to its own
//!   `poll`/`epoll` set to learn when the library has something to
//!   report.
//! - [`input`]: thin wrappers over `ghostframe_client_core::input` for
//!   encoding input events onto the wire.
//! - `net_thread` / `decode_thread` / `render_thread`: the three
//!   library threads, in pipeline order. See their module docs for why the
//!   split is deliberate, not incidental.

mod backlog;
pub mod bootstrap;
mod decode_thread;
pub mod event;
mod frame_clock;
pub mod input;
mod net_thread;
mod render_thread;
mod supervise;
mod wake;

use std::net::SocketAddr;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub use ghostframe_client_core::ClientDisplay;
use ghostframe_client_core::TileDelivery;
pub use ghostframe_client_core::echo::InputLatency;
pub use ghostframe_client_core::trace::TraceSample;
use ghostframe_client_core::trace::{ClientStages, FrameTraceMarks, TracePhase};
#[cfg(not(target_arch = "wasm32"))]
pub use ghostframe_client_core::trace::{
    ServerTraceEntry, ServerTraceEvent, ServerTraceRecord, TraceEventKind,
};
pub use ghostframe_client_gpu::coalesce::Rect;
pub use ghostframe_client_gpu::config::{DumpConfig, GpuOptions};
pub use ghostframe_client_gpu::ring::{PublishedFrame, SincePrevious};
use ghostframe_client_net::{ClientNet, ClientNetConfig};
use ghostframe_tsnet::{GhostbridgeConfig, GhostbridgeHandle};

pub use event::ClientEvent;
use event::EventQueue;
use net_thread::{NetCommand, NetThreadArgs};
use render_thread::{RenderMsg, RenderThreadArgs};
use supervise::{Role, SessionCtl, ThreadSet, spawn_supervised};

/// Errors surfaced by this crate's public API.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// A ghostbridge/tsnet FFI call failed (connect, dial, up, ...).
    #[error("tailnet: {0}")]
    Bridge(#[from] ghostframe_tsnet::GhostbridgeError),
    /// A local I/O failure: fd setup, read/write on the tsnet socketpair,
    /// eventfd/epoll/timerfd syscalls.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// The `/config.json` cert-hash bootstrap request failed or was
    /// malformed.
    #[error("bootstrap: {0}")]
    Bootstrap(String),
    /// The QUIC/WebTransport transport layer failed.
    #[error("transport: {0}")]
    Net(#[from] ghostframe_client_net::ClientNetError),
    /// GPU/renderer construction or operation failed.
    #[error("gpu: {0}")]
    Gpu(#[from] ghostframe_client_gpu::GpuError),
    /// Something about `connect`'s arguments or the client's current state
    /// makes connecting impossible (already connected, unresolvable host).
    #[error("connect: {0}")]
    Connect(String),
    /// [`Client::debug_map_frame`] failed: not connected, an unknown
    /// `buffer_id`, the render thread did not reply within its timeout, or
    /// the dmabuf mmap itself failed.
    #[error("debug_map_frame: {0}")]
    DebugMap(String),
    /// [`Client::cdf53_coverage`] failed: not connected, or the net thread
    /// did not reply within its timeout.
    #[error("cdf53_coverage: {0}")]
    Cdf53Coverage(String),
}

/// Most recent warnings/errors kept in the always-on native baseline ring.
pub const MAX_RECENT_DIAGNOSTIC_EVENTS: usize = 32;

/// Severity of a baseline diagnostics event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
}

impl DiagnosticSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
        }
    }
}

/// One bounded recent warning/error entry (text is scrubbed at export).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeDiagnosticEvent {
    pub severity: DiagnosticSeverity,
    pub message: String,
}

/// Allowlisted client core stats counters for the native snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NativeCoreStats {
    pub samples_accepted: u64,
    pub samples_rejected: u64,
}

/// Configuration for a [`Client`]. Mirrors `gf_client_config` in the C API.
pub struct Config {
    /// This client's own tsnet node name.
    pub hostname: String,
    pub authkey: String,
    pub state_dir: std::path::PathBuf,
    /// A *request*, not an assertion: whether the host wants H.264 decode
    /// if this machine can do it. [`Client::supports_h264`] is the answer,
    /// ANDing this with a VA-API probe run once in [`Client::new`].
    pub supports_h264: bool,
    /// The export ring's buffer count. `0` means "use the render thread's
    /// default" (currently 3) -- see `render_thread::DEFAULT_EXPORT_BUFFER_COUNT`.
    /// A nonzero value is passed straight to `Renderer::new`, which rejects
    /// `0` itself (`GpuError::NoExportBuffers`) since a ring with no
    /// buffers could never publish a frame.
    pub n_export_buffers: u32,
    /// DRM format modifiers the consumer prefers, in priority order. Empty
    /// means "linear only" (`DRM_FORMAT_MOD_LINEAR`). Passed straight to
    /// `ExportRing::new`.
    pub preferred_modifiers: Vec<u64>,
    /// Allocate export buffers in CPU-mappable memory so
    /// [`Client::debug_map_frame`] can read pixels back.
    ///
    /// **Leave this `false` in production.** A consumer imports the dmabuf
    /// into its own GPU and never touches it with the CPU, and demanding
    /// host visibility can pin every export to a small BAR aperture -- on
    /// the development hardware that is 256 MiB, against 7.75 GiB of
    /// CPU-invisible VRAM. It also risks tests and production landing in
    /// different memory types, which is how a bug becomes unreproducible.
    ///
    /// `debug_map_frame` returns an error when this is `false`.
    pub debug_map_frames: bool,
    /// What this client knows about its own display, probed by the
    /// embedder (the CLI's `display_probe` module) before `Client::new`.
    /// `None` if the embedder couldn't determine it, in which case no
    /// `DisplayInfo` is sent and the server falls back to whatever it did
    /// before display negotiation existed. Forwarded to
    /// `ClientNetConfig::display` at `connect`.
    pub display: Option<ClientDisplay>,
    /// The tailnet control server to join, e.g. a headscale. `None` means
    /// tsnet's default: the `TS_CONTROL_URL` environment variable as the
    /// process started with it (the Go runtime takes its own copy at load
    /// time, so a later `setenv` is not seen), else the public Tailscale
    /// control plane. This crate never reads the environment.
    pub control_url: Option<String>,
    /// The GPU diagnostic knobs: dumps, the CDF 5/3 decode path, upload slabs
    /// and the publish path. Parsed by the embedder (`GpuOptions::from_env` or
    /// by hand); `GpuOptions::default()` turns every one off.
    pub gpu: GpuOptions,
}

/// A published frame's exported dmabuf, mapped and copied out as plain
/// bytes. Test and diagnostic use only -- see [`Client::debug_map_frame`].
pub struct DebugFrameBytes {
    pub bytes: Vec<u8>,
    pub stride: u64,
    pub offset: u64,
    pub width: u32,
    pub height: u32,
}

/// Snapshot of the native client's diagnostics counters.
///
/// Only allowlisted counters and capabilities: no hostnames, user names,
/// paths, addresses, keysyms or coordinates.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeDiagnosticsSnapshot {
    /// Whether a session is currently up.
    pub connected: bool,
    /// Whether this client advertised H.264 in its HELLO.
    pub supports_h264: bool,
    /// The protocol wire epoch this build speaks.
    pub wire_epoch: u16,
    /// Frames published by the render thread, cumulative since start.
    pub frames_presented: u64,
    /// The newest echoed-input latency observed at a publish, if any.
    pub last_input_latency: Option<InputLatency>,
    /// Bounded trace samples captured while diagnostics tracing is enabled;
    /// empty when capture is off.
    pub trace_samples: Vec<TraceSample>,
    /// Bounded server trace entries received for this session while capture
    /// is enabled; empty when capture is off or the server sent none.
    pub server_trace_records: Vec<ServerTraceEntry>,
    /// Bounded always-on baseline of recent client warnings/errors (host
    /// visible events; text is redacted by the exporting tool).
    pub recent_errors: Vec<NativeDiagnosticEvent>,
    /// Core stats counters summary (accepted/rejected server stats frames).
    pub core_stats: NativeCoreStats,
}

/// Counters shared between [`Client`] and the render/net threads. Compact
/// atomics (frame count, revision) are touched on every publish; the mutex
/// guards only the latency/trace/error/core-stat state updated on events.
pub(crate) struct NativeDiagnosticsState {
    last_input_latency: Option<InputLatency>,
    trace_capture: bool,
    trace_samples: ghostframe_client_core::trace::TraceRing<TraceSample>,
    trace_marks: FrameTraceMarks,
    server_trace_records: Vec<ServerTraceEntry>,
    recent_errors: Vec<NativeDiagnosticEvent>,
    core_stats: NativeCoreStats,
    /// Bumped whenever rings must be cleared in the net thread's authoritative
    /// `ClientNet` copies as well (capture transition, reset or explicit clear).
    trace_epoch: u64,
    /// Bumped only when authoritative server trace records must be cleared
    /// (capture transition, reset or server-ring clear), so clearing client
    /// marks/samples does not discard the mirrored server ring.
    server_trace_epoch: u64,
}

impl Default for NativeDiagnosticsState {
    fn default() -> Self {
        Self {
            last_input_latency: None,
            trace_capture: false,
            trace_samples: ghostframe_client_core::trace::TraceRing::new(
                ghostframe_client_core::trace::TRACE_RING_CAPACITY,
            ),
            trace_marks: FrameTraceMarks::default(),
            server_trace_records: Vec::new(),
            recent_errors: Vec::new(),
            core_stats: NativeCoreStats::default(),
            trace_epoch: 0,
            server_trace_epoch: 0,
        }
    }
}

impl std::fmt::Debug for NativeDiagnosticsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeDiagnosticsState")
            .field("last_input_latency", &self.last_input_latency)
            .field("trace_capture", &self.trace_capture)
            .field("trace_samples", &self.trace_samples.len())
            .field("server_trace_records", &self.server_trace_records.len())
            .field("recent_errors", &self.recent_errors.len())
            .field("core_stats", &self.core_stats)
            .finish()
    }
}

impl NativeDiagnosticsState {
    /// Record one echoed latency on a successful publish. A frame without an
    /// echo leaves the last observed latency in place; a trace sample is
    /// recorded only while capture is enabled in the same capture window
    /// (`trace_epoch`) that applied the frame's content.
    pub(crate) fn record_latency(
        &mut self,
        latency: InputLatency,
        presented_at_us: u64,
        trace_epoch: Option<u64>,
    ) {
        self.last_input_latency = Some(latency);
        if self.trace_capture && trace_epoch == Some(self.trace_epoch) {
            let client = self.trace_marks.take_stages(latency.frame_seq);
            self.trace_samples
                .push(TraceSample::from_latency_with_client(
                    &latency,
                    presented_at_us,
                    client,
                ));
        }
    }

    fn push_event(&mut self, severity: DiagnosticSeverity, message: &str) {
        if self.recent_errors.len() >= MAX_RECENT_DIAGNOSTIC_EVENTS {
            self.recent_errors.remove(0);
        }
        self.recent_errors.push(NativeDiagnosticEvent {
            severity,
            message: message.to_string(),
        });
    }

    fn set_trace_capture(&mut self, on: bool) -> bool {
        if self.trace_capture == on {
            return false;
        }
        self.trace_capture = on;
        self.trace_samples.clear();
        self.trace_marks.clear();
        self.server_trace_records.clear();
        true
    }

    fn clear_trace_samples(&mut self) {
        self.trace_samples.clear();
        self.trace_marks.clear();
    }

    fn clear_server_trace_records(&mut self) {
        self.server_trace_records.clear();
    }

    fn reset_trace_rings(&mut self) {
        self.trace_samples.clear();
        self.trace_marks.clear();
        self.server_trace_records.clear();
    }

    fn bump_trace_epoch(&mut self, slot: &AtomicU64) {
        self.trace_epoch = self.trace_epoch.wrapping_add(1);
        slot.store(self.trace_epoch, AtomicOrdering::Release);
    }

    fn bump_server_trace_epoch(&mut self, slot: &AtomicU64) {
        self.server_trace_epoch = self.server_trace_epoch.wrapping_add(1);
        slot.store(self.server_trace_epoch, AtomicOrdering::Release);
    }
}

/// A cheap, cloneable handle to the client's live diagnostics counters and
/// trace ring, shared with the native control handler so it can toggle trace
/// capture without borrowing [`Client`] or reconnecting the session.
#[derive(Clone, Default)]
pub struct DiagnosticsHandle {
    state: Arc<Mutex<NativeDiagnosticsState>>,
    /// Mirrors `trace_capture` for the net thread's off-path atomic check.
    capture_flag: Arc<AtomicBool>,
    /// Mirrors `trace_epoch` for the net thread's ring-clear check without
    /// taking the state mutex while nothing changed.
    trace_epoch: Arc<AtomicU64>,
    /// Mirrors `server_trace_epoch` for the server-record mirror's clear check.
    server_trace_epoch: Arc<AtomicU64>,
    /// Frames published by the render thread; atomic so the render thread
    /// does not take the state mutex for a frame without an echoed input.
    frames_presented: Arc<AtomicU64>,
    /// Monotonic revision of everything in this handle, for cheap dirty
    /// checks before cloning a snapshot.
    revision: Arc<AtomicU64>,
}

impl std::fmt::Debug for DiagnosticsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticsHandle")
            .field(
                "state",
                &*self.state.lock().unwrap_or_else(|e| e.into_inner()),
            )
            .field("frames_presented", &self.frames_presented())
            .finish()
    }
}

impl DiagnosticsHandle {
    fn new() -> Self {
        Self::default()
    }

    pub(crate) fn state(&self) -> &Arc<Mutex<NativeDiagnosticsState>> {
        &self.state
    }

    pub(crate) fn capture_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.capture_flag)
    }

    pub(crate) fn trace_epoch(&self) -> u64 {
        self.trace_epoch.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn server_trace_epoch(&self) -> u64 {
        self.server_trace_epoch.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn trace_epoch_arc(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.trace_epoch)
    }

    pub(crate) fn server_trace_epoch_arc(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.server_trace_epoch)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(AtomicOrdering::Acquire)
    }

    pub(crate) fn bump_revision(&self) {
        self.revision.fetch_add(1, AtomicOrdering::Release);
    }

    pub(crate) fn frames_presented(&self) -> u64 {
        self.frames_presented.load(AtomicOrdering::Relaxed)
    }

    /// Record one published frame in the current capture window. Off the
    /// latency/capture path this is two atomics and no mutex. Called by the
    /// render thread for every publish.
    #[cfg(test)]
    pub(crate) fn record_publish(&self, frame: &PublishedFrame, presented_at_us: u64) {
        self.record_publish_in_epoch(frame, presented_at_us, Some(self.trace_epoch()));
    }

    /// Record one published frame, attributing its trace sample to the capture
    /// window `trace_epoch` that applied the frame's content.
    pub(crate) fn record_publish_in_epoch(
        &self,
        frame: &PublishedFrame,
        presented_at_us: u64,
        trace_epoch: Option<u64>,
    ) {
        self.frames_presented.fetch_add(1, AtomicOrdering::Relaxed);
        if let Some(latency) = frame.input_latency {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_latency(latency, presented_at_us, trace_epoch);
        }
        self.bump_revision();
    }

    /// Turn detailed trace sample capture on or off. Turning it either way
    /// clears the captured rings and bumps the epoch the net thread observes.
    /// Returns whether the flag changed. The state update and atomic mirror
    /// happen under the same state mutex so concurrent calls stay consistent.
    pub fn set_trace_capture(&self, on: bool) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let changed = state.set_trace_capture(on);
        if changed {
            state.bump_trace_epoch(&self.trace_epoch);
            state.bump_server_trace_epoch(&self.server_trace_epoch);
        }
        self.capture_flag.store(on, AtomicOrdering::Release);
        drop(state);
        if changed {
            self.bump_revision();
        }
        changed
    }

    /// Clear both live rings and bump the epoch without changing the capture
    /// flag (used when a new capture window starts after expiry).
    pub fn reset_trace_rings(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.reset_trace_rings();
        state.bump_trace_epoch(&self.trace_epoch);
        state.bump_server_trace_epoch(&self.server_trace_epoch);
        drop(state);
        self.bump_revision();
    }

    /// Drop captured trace samples and in-flight marks without changing the
    /// capture flag. The epoch bump makes the net thread clear the core's
    /// authoritative marks too, so a mirror cannot restore old marks.
    pub fn clear_trace_samples(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clear_trace_samples();
        state.bump_trace_epoch(&self.trace_epoch);
        drop(state);
        self.bump_revision();
    }

    /// Drop captured server trace records without changing the capture flag.
    /// The epoch bump makes the net thread clear its authoritative ring too,
    /// so a mirror cannot restore records from before the clear. The client
    /// capture epoch is untouched: server-only clears leave client marks and
    /// the render hook window alone.
    pub fn clear_server_trace_records(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.clear_server_trace_records();
        state.bump_server_trace_epoch(&self.server_trace_epoch);
        drop(state);
        self.bump_revision();
    }

    /// Append a host-visible error to the bounded baseline ring.
    pub fn note_error(&self, message: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_event(DiagnosticSeverity::Error, message);
        self.bump_revision();
    }

    /// Append a host-visible warning to the bounded baseline ring.
    pub fn note_warning(&self, message: &str) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_event(DiagnosticSeverity::Warning, message);
        self.bump_revision();
    }

    /// Update the core stats summary counters; returns whether they changed.
    pub(crate) fn set_core_stats(&self, accepted: u64, rejected: u64) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let next = NativeCoreStats {
            samples_accepted: accepted,
            samples_rejected: rejected,
        };
        if state.core_stats == next {
            return false;
        }
        state.core_stats = next;
        drop(state);
        self.bump_revision();
        true
    }

    /// Whether trace sample capture is currently on.
    pub fn is_trace_capturing(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trace_capture
    }

    /// Bounded trace samples captured so far, oldest first.
    pub fn trace_samples(&self) -> Vec<TraceSample> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trace_samples
            .as_slice()
            .to_vec()
    }

    /// Atomic fast-path check used by hot-path call sites before reading a
    /// clock or taking the diagnostics mutex.
    pub fn is_trace_capturing_fast(&self) -> bool {
        self.capture_flag.load(AtomicOrdering::Acquire)
    }

    /// Apply one client stage phase when capture is currently enabled.
    pub fn apply_trace_phase(&self, phase: TracePhase, at_us: u64) {
        if !self.capture_flag.load(AtomicOrdering::Acquire) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.trace_capture {
            state.trace_marks.apply_phase(phase, at_us);
        }
    }

    /// Apply one client stage phase only if capture is still on in the same
    /// capture window `expected_epoch`. The epoch check is under the state
    /// lock, so a hook from an old window cannot write marks after a clear or
    /// a capture toggle even if it runs before the render loop resyncs.
    pub fn apply_trace_phase_if_epoch(&self, phase: TracePhase, at_us: u64, expected_epoch: u64) {
        if !self.capture_flag.load(AtomicOrdering::Acquire)
            || self.trace_epoch.load(AtomicOrdering::Acquire) != expected_epoch
        {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.trace_capture && state.trace_epoch == expected_epoch {
            state.trace_marks.apply_phase(phase, at_us);
        }
    }

    /// Merge first-wins marks mirrored from the core while capture is enabled.
    pub fn merge_trace_marks(&self, marks: &FrameTraceMarks) {
        if !self.capture_flag.load(AtomicOrdering::Acquire) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.trace_capture {
            state.trace_marks.merge_from(marks);
        }
    }

    /// Drop in-flight client stage marks. Bumps the epoch so the net thread
    /// clears the core's authoritative marks and a mirror cannot restore them.
    pub fn clear_trace_marks(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.trace_marks.clear();
        state.bump_trace_epoch(&self.trace_epoch);
        drop(state);
        self.bump_revision();
    }

    /// Number of in-flight frame mark records (diagnostics/tests).
    pub fn trace_mark_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trace_marks
            .len()
    }

    /// Measured stages currently held for `frame_seq` (diagnostics/tests).
    pub fn trace_stages_for(&self, frame_seq: u32) -> ClientStages {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trace_marks
            .stages_for(frame_seq)
    }
}

/// Snapshot of the net thread's CDF 5/3 tile-coverage state. Test and
/// diagnostic use only -- see [`Client::cdf53_coverage`]. Not part of the C
/// ABI: `ghostframe-client-capi` does not (yet) expose this.
pub struct Cdf53Coverage {
    pub summary: ghostframe_client_core::cdf53_coverage::Cdf53CoverageSummary,
    /// The most-stalled incomplete tiles, capped at
    /// `CDF53_INCOMPLETE_TILES_LIMIT`. Each entry is
    /// `(tile_x, tile_y, received_mask, present_mask, sweep_attempts)`.
    pub incomplete: Vec<(u16, u16, u16, u16, u8)>,
}

/// Cap on how many incomplete tiles [`Client::cdf53_coverage`] returns, so a
/// fully stalled production-scale screen (2000+ tiles) can't turn one
/// diagnostic call into an unbounded reply.
const CDF53_INCOMPLETE_TILES_LIMIT: usize = 20;

/// How long [`Client::cdf53_coverage`] waits for the net thread to reply
/// before giving up. Mirrors [`DEBUG_MAP_FRAME_TIMEOUT`]'s reasoning: a
/// wedged net thread should fail loudly, not hang the caller.
const CDF53_COVERAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`Client::debug_map_frame`] waits for the render thread to
/// reply before giving up. A wedged render thread (GPU hang, deadlock)
/// should fail the caller with a clear message rather than hang forever.
const DEBUG_MAP_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// An embeddable ghostframe session: tailnet transport, QUIC/WebTransport,
/// GPU decode and export, driven by two background threads (see
/// `net_thread` and `render_thread`).
///
/// Nothing here opens a GPU device or a tailnet session until
/// [`Client::connect`] -- [`Client::new`] only allocates the eventfd-backed
/// [`EventQueue`], so constructing and dropping a `Client` is cheap and
/// side-effect-free even with no GPU or network available (an FFI
/// consumer's early-error path will do exactly this).
pub struct Client {
    config: Config,
    queue: Arc<EventQueue>,

    // `Some` only between a successful `connect` and `disconnect`/`Drop`.
    bridge: Option<Arc<GhostbridgeHandle>>,
    /// The three library threads of the session, supervised (see
    /// [`supervise`]): `None` when not connected.
    threads: Option<ThreadSet>,
    net_cmd_tx: Option<mpsc::Sender<NetCommand>>,
    render_tx: Option<backlog::CountedTx<RenderMsg>>,
    /// This session's shared state. Its wake fd wakes the net thread's
    /// `epoll_wait` for a queued `NetCommand`, a shutdown request or another
    /// thread's failure; an `Arc` because the threads and the render thread's
    /// H.264 result sink hold it too, and only a write -- never exclusive
    /// access -- is needed from this side.
    ctl: Option<Arc<SessionCtl>>,
    /// The render thread's latest published frame, if the host hasn't
    /// acquired it yet. A `Mutex` rather than a channel because
    /// `acquire_frame` only ever wants the *latest* frame, not a queue of
    /// every one the render thread produced -- a channel would need its
    /// own draining logic to get the same "just the newest" behaviour.
    published: Arc<Mutex<Option<PublishedFrame>>>,
    /// The capability actually advertised in HELLO: what the host asked for,
    /// AND what the machine can do. Computed once in `new`, because HELLO is
    /// built at connect and never revised.
    effective_h264: bool,
    /// The host's last reported presentation, kept across sessions so a
    /// render thread started by a later `connect` begins latched.
    presentation: Mutex<Option<frame_clock::Presentation>>,
    /// The instant this session's clock reads zero (`connect` resets it): the
    /// monotonic clock INPUT's `client_time_us` is stamped from, the same one
    /// the net thread runs the core on.
    session_base: Mutex<Instant>,
    /// Diagnostics counters shared with the render thread; see
    /// [`Client::diagnostics_snapshot`].
    diagnostics: DiagnosticsHandle,
    /// Last trace-capture state sent to the net thread's core.
    net_trace_capture: AtomicBool,
    /// Serializes the complete capture transition: diagnostics state update,
    /// `net_trace_capture`, and command enqueueing as one ordered operation.
    trace_transition: Mutex<()>,
}

impl Client {
    /// Allocate the event queue. Opens no GPU device and no tailnet
    /// session -- see the struct doc.
    pub fn new(config: Config) -> Result<Self, ClientError> {
        let queue = Arc::new(EventQueue::new()?);
        // H.264 needs BOTH halves of the pipeline, and on the GLES/V4L2 port they
        // did not arrive together: the V4L2 decode backend landed first, so
        // `h264_decode_available()` can say yes on hardware whose GPU import is
        // still a stub. Advertising a codec this build can decode but not
        // display is a black window on first paint -- the precise failure the
        // capability probe exists to prevent -- so the import side gets a vote.
        //
        // The decode probe is checked second because it opens a device; there is
        // no reason to pay for it when the answer is already no.
        let effective_h264 =
            config.supports_h264 && ghostframe_client_gpu::NV12_IMPORT_IMPLEMENTED && {
                let probed = ghostframe_client_h264::h264_decode_available();
                if !probed {
                    tracing::info!(
                        "H.264 was requested but hardware decode is unavailable here; \
                         advertising tile codecs only"
                    );
                }
                probed
            };
        if config.supports_h264 && !ghostframe_client_gpu::NV12_IMPORT_IMPLEMENTED {
            tracing::info!(
                "H.264 was requested but this GPU backend cannot import a decoded \
                 NV12 dmabuf yet; advertising tile codecs only"
            );
        }
        if effective_h264 {
            tracing::info!(
                "advertising H.264: hardware decode probed available and this GPU backend \
                 can import a decoded NV12 dmabuf"
            );
        }
        Ok(Self {
            config,
            queue,
            bridge: None,
            threads: None,
            net_cmd_tx: None,
            render_tx: None,
            ctl: None,
            published: Arc::new(Mutex::new(None)),
            effective_h264,
            presentation: Mutex::new(None),
            session_base: Mutex::new(Instant::now()),
            diagnostics: DiagnosticsHandle::new(),
            net_trace_capture: AtomicBool::new(false),
            trace_transition: Mutex::new(()),
        })
    }

    /// Snapshot the native client's always-on diagnostics counters.
    ///
    /// Cheap and non-blocking: copies the counters shared with the render
    /// thread under one short mutex. Contains only allowlisted values.
    pub fn diagnostics_snapshot(&self) -> NativeDiagnosticsSnapshot {
        let state = self
            .diagnostics
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        NativeDiagnosticsSnapshot {
            connected: self.is_connected(),
            supports_h264: self.effective_h264,
            wire_epoch: ghostframe_protocol::WIRE_EPOCH,
            frames_presented: self.diagnostics.frames_presented(),
            last_input_latency: state.last_input_latency,
            trace_samples: state.trace_samples.as_slice().to_vec(),
            server_trace_records: state.server_trace_records.clone(),
            recent_errors: state.recent_errors.clone(),
            core_stats: state.core_stats,
        }
    }

    /// Cheap dirty marker for snapshot refreshes (incremented when any
    /// diagnostics counter, ring or event changes).
    pub fn diagnostics_revision(&self) -> u64 {
        self.diagnostics.revision()
    }

    /// Record a host-visible error in the native baseline ring.
    pub fn record_diagnostic_error(&self, message: &str) {
        self.diagnostics.note_error(message);
    }

    /// Record a host-visible warning in the native baseline ring.
    pub fn record_diagnostic_warning(&self, message: &str) {
        self.diagnostics.note_warning(message);
    }

    /// A handle to this client's live diagnostics state for the local control
    /// listener; toggling capture does not borrow the client or reconnect.
    pub fn diagnostics_handle(&self) -> DiagnosticsHandle {
        self.diagnostics.clone()
    }

    /// Enable or disable trace sample capture for this client. A connected
    /// session is also told to start/stop sending server trace records.
    pub fn set_trace_capture(&self, on: bool) {
        let _transition = self
            .trace_transition
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.diagnostics.set_trace_capture(on);
        let previous = self.net_trace_capture.swap(on, AtomicOrdering::AcqRel);
        if previous != on && self.net_cmd_tx.is_some() {
            self.send_net_command(NetCommand::SetTraceCapture { on });
        }
    }

    /// Drop captured trace samples without changing the capture flag.
    pub fn clear_trace_samples(&self) {
        self.diagnostics.clear_trace_samples();
    }

    /// Drop captured server trace records without changing the capture flag.
    /// The shared snapshot and the net thread's authoritative ring are both
    /// cleared in the same serialized transition.
    pub fn clear_server_trace_records(&self) {
        let _transition = self
            .trace_transition
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.diagnostics.clear_server_trace_records();
        if self.net_cmd_tx.is_some() {
            self.send_net_command(NetCommand::ClearServerTraceRecords);
        }
    }

    /// The H.264 capability this client actually advertises.
    ///
    /// `Config::supports_h264` is a *permission*, not an assertion: a host
    /// may ask for H.264 on a machine that cannot decode it, and gets a
    /// working session on the tile codecs rather than a failure.
    pub fn supports_h264(&self) -> bool {
        self.effective_h264
    }

    /// Bring the tailnet up, fetch and pin the server's cert hash, open the
    /// QUIC/WebTransport session, and start the net and render threads.
    ///
    /// `host` may be an IP literal or a MagicDNS name. Resolution happens
    /// inside ghostbridge (`dial_udp`/`dial_tcp` take a string), and the
    /// `SocketAddr` quinn-proto works with never has to be the real one:
    /// `dial_udp` returns a *dialed* socketpair, and ghostbridge's
    /// `dialedPacketConn::WriteTo` ignores the destination argument
    /// entirely (`ghostbridge/main.go`), writing to the connected peer. The
    /// address is therefore a label quinn uses to identify its single peer,
    /// not a destination.
    ///
    /// What DOES matter is that the label is used consistently: every
    /// inbound datagram must be attributed to the same address `connect`
    /// announced, or quinn sees packets arriving from an unexpected source
    /// and treats it as path migration. So the net thread deliberately
    /// ignores the address ghostbridge reports per frame and substitutes
    /// this one.
    ///
    /// `Config::n_export_buffers` and `Config::preferred_modifiers` are
    /// forwarded to the render thread, which passes them to
    /// `Renderer::new`/`ExportRing::new` at first-frame construction time
    /// (renderer construction is lazy -- see `render_thread::handle_core_event`).
    /// Use an existing tsnet node instead of creating one in `connect`.
    ///
    /// A host application that is already on the tailnet -- because it runs
    /// its own tsnet node, or because it embeds several ghostframe clients --
    /// should not be forced to stand up a second one. Call this before
    /// `connect` and the client dials through the node you supply; its
    /// lifetime is then yours, not ours.
    ///
    /// This is also what the e2e harness needs: it already owns a tsnet node
    /// for its forwarders, and running a second `tsnet.Server` in the same
    /// process was observed not to converge a working peer datapath even
    /// though both nodes logged in to the control plane successfully.
    pub fn attach_bridge(&mut self, bridge: Arc<GhostbridgeHandle>) {
        self.bridge = Some(bridge);
    }

    pub fn connect(&mut self, host: &str, port: u16) -> Result<(), ClientError> {
        if self.threads.is_some() {
            return Err(ClientError::Connect("already connected".into()));
        }
        // Every session starts with empty trace rings, even if an earlier
        // connect failed before a session was recorded.
        self.diagnostics.reset_trace_rings();

        // The peer label quinn-proto will use. If `host` is an IP literal we
        // keep it so logs and packet captures read naturally; otherwise we
        // use a stable RFC 5737 TEST-NET-1 documentation address, which can
        // never collide with a real route. Either way ghostbridge ignores it
        // on send and the net thread pins it on receive.
        let remote: SocketAddr = format!("{host}:{port}")
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([192, 0, 2, 1], port)));

        let bridge = match self.bridge.clone() {
            // Supplied by the embedder via `attach_bridge`; already up.
            Some(existing) => existing,
            None => {
                // Empty tells ghostbridge to leave `ControlURL` unset, which
                // tsnet resolves itself (`TS_CONTROL_URL`, else the default).
                let control_url = self.config.control_url.clone().unwrap_or_default();
                let b = Arc::new(GhostbridgeHandle::connect(&GhostbridgeConfig {
                    hostname: self.config.hostname.clone(),
                    authkey: self.config.authkey.clone(),
                    state_dir: self.config.state_dir.to_string_lossy().into_owned(),
                    control_url,
                    quiet: false,
                    non_interactive: false,
                    redact_auth_urls: false,
                })?);
                b.up()?;
                b
            }
        };

        // Current first, then the successor cert: a fetch just before a
        // rotation must still connect.
        let (cert_hash, cert_hashes) =
            bootstrap::split_pins(bootstrap::fetch_cert_hashes(&bridge, host)?)
                .ok_or_else(|| ClientError::Bootstrap("config.json carries no cert hash".into()))?;

        let udp_fd = bridge.dial_udp(&format!("{host}:{port}"))?.into_raw_fd();
        // SAFETY: `into_raw_fd` just handed us sole ownership of a freshly
        // returned, open fd.
        let udp_fd = unsafe { OwnedFd::from_raw_fd(udp_fd) };

        // GPU device construction happens on the RENDER thread (see
        // `render_thread::run`), because a GL context is current per-thread
        // and the GLES backend asserts on it. It used to happen here, and on
        // that backend the result was a thread panic at the first export --
        // i.e. a black window.
        //
        // The original reason for doing it here still holds, though: a
        // failure (no adapter, no dmabuf export) must surface from `connect`
        // itself rather than as an asynchronous event the caller may not be
        // listening for yet. So the render thread sends the construction
        // result back over `gpu_ready` and this function blocks on it below,
        // which preserves that behaviour exactly.
        let (gpu_ready_tx, gpu_ready_rx) = mpsc::channel();

        let base = Instant::now();
        *self
            .session_base
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = base;
        let net_config = ClientNetConfig {
            server_name: host.to_string(),
            server_cert_sha256: cert_hash,
            supports_h264: self.effective_h264,
            display: self.config.display,
        };
        let mut client_net =
            payload_delivery(ClientNet::new(net_config, 0)?.with_extra_cert_pins(cert_hashes));
        client_net.connect(remote, 0)?;
        client_net.set_trace_epoch_sources(
            self.diagnostics.trace_epoch_arc(),
            self.diagnostics.server_trace_epoch_arc(),
        );

        // One per `connect`: the session's shared state, wake fd included.
        let ctl =
            SessionCtl::new_with_diagnostics(Arc::clone(&self.queue), self.diagnostics.clone())?;

        let (net_cmd_tx, net_cmd_rx) = mpsc::channel();
        let (render_tx, render_rx) = backlog::counted::<RenderMsg>();

        let render_queue = Arc::clone(&self.queue);
        let published = Arc::clone(&self.published);
        let export_buffers = self.config.n_export_buffers;
        let preferred_modifiers = self.config.preferred_modifiers.clone();
        let host_visible = self.config.debug_map_frames;
        // Sessions begin in H.264 mode (`io_bridge.rs`'s classifier default),
        // so a client that advertised (and has hardware for) H.264 will
        // almost always use it -- opening the decoder here, eagerly, moves
        // `H264Decoder::new()`'s ~12.7 ms device-open cost off the first
        // H.264 frame. `effective_h264` is already the AND of the host's
        // request and the local VA-API probe (see its own doc), so a client
        // that never advertised the capability never pays this at all.
        let open_h264_eagerly = self.effective_h264;
        let gpu = self.config.gpu.clone();
        let presentation = *self.presentation.lock().unwrap_or_else(|e| e.into_inner());
        // The render thread reports what the decoder did with each H.264
        // access unit through the same command channel + wake eventfd the
        // input path uses.
        let result_sink: render_thread::ResultSink = {
            let tx = net_cmd_tx.clone();
            let ctl = Arc::clone(&ctl);
            Box::new(move |frame_seq, outcome| {
                if tx
                    .send(NetCommand::H264Result { frame_seq, outcome })
                    .is_ok()
                {
                    ctl.wake().signal();
                }
            })
        };

        // From here on a failed `connect` must stop what it started: the
        // render thread holds a `Sender` into its own channel, so it would
        // otherwise block in `recv` forever, holding the GPU device. The set
        // stops and joins its threads when dropped.
        let mut threads = ThreadSet::new(Arc::clone(&ctl));

        let render_self_tx = render_tx.clone();
        let render_diagnostics = self.diagnostics.clone();
        let render_handle = spawn_supervised(Role::Render, Arc::clone(&ctl), move || {
            render_thread::run(RenderThreadArgs {
                ready: gpu_ready_tx,
                rx: render_rx,
                queue: render_queue,
                published,
                diagnostics: render_diagnostics,
                export_buffers,
                host_visible,
                preferred_modifiers,
                open_h264_eagerly,
                result_sink,
                self_tx: render_self_tx,
                frame_interval: frame_clock::DEFAULT_FRAME_INTERVAL,
                presentation,
                clock_base: base,
                gpu,
            })
        })
        .map_err(ClientError::Io)?;
        threads.add(Role::Render, render_handle);
        let stop_render_tx = render_tx.clone();
        threads.on_stop(Role::Render, move || {
            let _ = stop_render_tx.send(RenderMsg::Shutdown);
        });

        // Block until the render thread has a GPU context, so `connect`
        // still fails synchronously on an unusable adapter. A closed channel
        // means the thread died before reporting, which is a bug in it rather
        // than a GPU problem -- say so instead of reporting a GPU error.
        let render_thread::GpuReady {
            slots: slot_allocator,
            cdf53_on_gpu,
        } = match gpu_ready_rx.recv() {
            Ok(Ok(ready)) => ready,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                // The thread is on its way out (the reply channel closes as
                // it unwinds); once joined, its supervisor has recorded why.
                threads.join_role(Role::Render);
                let why = ctl.recorded_failure().unwrap_or_else(|| {
                    "render thread exited before reporting GPU readiness".into()
                });
                return Err(ClientError::Io(std::io::Error::other(why)));
            }
        };

        let (decode_tx, decode_rx) = backlog::counted::<ghostframe_client_core::Event>();
        let decode_render_tx = render_tx.clone();
        let decode_diagnostics = self.diagnostics.clone();
        let decode_handle = spawn_supervised(Role::Decode, Arc::clone(&ctl), move || {
            decode_thread::run(
                decode_rx,
                decode_render_tx,
                slot_allocator,
                cdf53_on_gpu,
                decode_diagnostics,
                base,
            )
        })
        .map_err(ClientError::Io)?;
        threads.add(Role::Decode, decode_handle);

        let net_ctl = Arc::clone(&ctl);
        let net_diagnostics = self.diagnostics.clone();
        let net_handle = spawn_supervised(Role::Net, Arc::clone(&ctl), move || {
            net_thread::run(NetThreadArgs {
                client_net,
                udp_fd,
                ctl: net_ctl,
                cmd_rx: net_cmd_rx,
                decode_tx,
                base,
                peer_addr: remote,
                diagnostics: net_diagnostics,
            })
        })
        .map_err(ClientError::Io)?;
        threads.add(Role::Net, net_handle);
        let (stop_net_tx, stop_ctl) = (net_cmd_tx.clone(), Arc::clone(&ctl));
        threads.on_stop(Role::Net, move || {
            let _ = stop_net_tx.send(NetCommand::Shutdown);
            stop_ctl.wake().signal();
        });

        self.bridge = Some(bridge);
        self.threads = Some(threads);
        self.net_cmd_tx = Some(net_cmd_tx);
        self.render_tx = Some(render_tx);
        self.ctl = Some(Arc::clone(&ctl));
        // Last: a thread that failed while this ran is reported now, and not
        // at all when `connect` returned an error above.
        ctl.go_live();

        Ok(())
    }

    /// Tear the session down: stop the threads, close the tsnet session.
    /// Idempotent -- calling it (or dropping the `Client`) when not
    /// connected is a no-op.
    pub fn disconnect(&mut self) -> Result<(), ClientError> {
        self.shutdown_threads();
        self.bridge = None; // GhostbridgeHandle::drop runs gbridge_close
        Ok(())
    }

    fn shutdown_threads(&mut self) {
        // Drop this side's senders; the threads' stop messages come from the
        // set, which also quiets the supervisor before sending any.
        self.net_cmd_tx = None;
        self.render_tx = None;
        let had_session = if let Some(mut threads) = self.threads.take() {
            threads.shutdown();
            true
        } else {
            false
        };
        self.ctl = None;
        // The render thread is joined, so nothing can republish: whatever is
        // still in the slot names a buffer whose dmabuf fd was closed when
        // the renderer dropped. Handing it out would give the host a dead (or
        // already reused) fd number.
        self.published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if had_session {
            // The threads that could still write trace state are joined; drop
            // the finished session's rings so a later session (or snapshot)
            // never mixes them with the next one.
            self.diagnostics.reset_trace_rings();
        }
    }

    /// The eventfd to add to the host's own `poll`/`epoll` set.
    pub fn event_fd(&self) -> RawFd {
        self.queue.as_raw_fd()
    }

    /// The event queue, shared so an embedder can drain it without taking
    /// any lock of its own. Fixed for the `Client`'s life.
    pub fn event_queue(&self) -> Arc<EventQueue> {
        Arc::clone(&self.queue)
    }

    /// Whether a session is up, i.e. whether `push_*` and
    /// `request_display_mode` will queue anything. Advisory: the state can
    /// change right after the call.
    pub fn is_connected(&self) -> bool {
        self.net_cmd_tx.is_some()
    }

    /// Pop the oldest queued event, if any. Never blocks.
    pub fn next_event(&self) -> Option<ClientEvent> {
        self.queue.pop()
    }

    /// The most recently published frame, if the render thread has
    /// produced one since the last call. Never blocks.
    pub fn acquire_frame(&self) -> Option<PublishedFrame> {
        self.published
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Report that a frame reached the screen at `presented_ns`, a
    /// `CLOCK_MONOTONIC` time in nanoseconds, on an output that refreshes every
    /// `refresh_ns` nanoseconds: what Wayland's `wp_presentation_feedback`
    /// `presented` event carries (on a compositor whose `clock_id` is
    /// `CLOCK_MONOTONIC`), or a compositor's own vblank time.
    ///
    /// From the first report on, the library flushes and publishes once per
    /// refresh, half a refresh before each predicted presentation, instead of
    /// on the first event after a quiet spell; everything that arrived by then
    /// is in that frame (see the `frame_clock` module). Reporting every
    /// presented frame keeps the prediction exact; one report is enough to
    /// start, and a quiet host that stops reporting keeps the phase.
    ///
    /// Returns `false`, and changes nothing, for a refresh outside 2 to 200 ms
    /// (`0` is the protocol's "unknown") or a time more than a second ahead
    /// of the clock. Never blocks; callable before `connect`.
    pub fn presentation_feedback(&self, presented_ns: u64, refresh_ns: u32) -> bool {
        let Some(p) = monotonic_now().and_then(|(now_ns, now)| {
            frame_clock::Presentation::from_monotonic(presented_ns, refresh_ns, now_ns, now)
        }) else {
            return false;
        };
        *self.presentation.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
        if let Some(tx) = &self.render_tx {
            let _ = tx.send(RenderMsg::Presentation(p));
        }
        true
    }

    /// Ask for the whole frame to be published again, e.g. after the window
    /// lost its contents. Always queued; the render thread ignores it until the
    /// first frame exists.
    pub fn request_redraw(&self) {
        if let Some(tx) = &self.render_tx {
            let _ = tx.send(RenderMsg::Redraw);
        }
    }

    /// Return a previously acquired frame's buffer to the render thread's
    /// export ring so it can be reused.
    ///
    /// A frame still sitting unacquired in the `published` slot is withdrawn
    /// first: releasing its buffer while the slot could still hand out its
    /// fd would reopen the use-after-close this ring exists to prevent.
    pub fn release_frame(&self, frame_id: u32) {
        {
            let mut slot = self.published.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|pf| pf.frame_id == frame_id) {
                slot.take();
            }
        }
        if let Some(tx) = &self.render_tx {
            let _ = tx.send(RenderMsg::Release(frame_id));
        }
    }

    /// Map a published frame's dmabuf and copy its bytes out, together with
    /// the plane stride and offset needed to index them.
    ///
    /// Test and diagnostic use only. Round-trips a request to the render
    /// thread, which owns the `Renderer`; `ExportedImage::map_read` is a CPU
    /// mmap with explicit DMA_BUF_IOCTL_SYNC rather than a second Vulkan
    /// import, because cross-device PRIME import returns stale bytes on this
    /// hardware and previously read as a decode bug.
    pub fn debug_map_frame(&self, frame: &PublishedFrame) -> Result<DebugFrameBytes, ClientError> {
        // Fail with the reason rather than with a bare mmap EPERM from deep
        // inside the render thread. Without host-visible export memory the
        // buffer simply cannot be mapped, and that errno points nowhere
        // near the missing config flag.
        if !self.config.debug_map_frames {
            return Err(ClientError::DebugMap(
                "Config::debug_map_frames is false, so export buffers were allocated in \
                 device-local memory the CPU cannot map; set it to true for diagnostics"
                    .into(),
            ));
        }
        let tx = self
            .render_tx
            .as_ref()
            .ok_or_else(|| ClientError::DebugMap("not connected".into()))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(RenderMsg::DebugMapFrame(frame.buffer_id, reply_tx))
            .map_err(|_| ClientError::DebugMap("render thread is not running".into()))?;
        reply_rx
            .recv_timeout(DEBUG_MAP_FRAME_TIMEOUT)
            .map_err(|_| {
                ClientError::DebugMap(format!(
                    "render thread did not reply within {DEBUG_MAP_FRAME_TIMEOUT:?} \
                     (wedged render thread?)"
                ))
            })?
            .map_err(ClientError::DebugMap)
    }

    /// Snapshot the net thread's CDF 5/3 tile-coverage state.
    ///
    /// Diagnostic API only -- not part of the C ABI. `ClientCore` (and the
    /// `ClientNet` that owns it) lives entirely on the net thread, so this
    /// round-trips a request through the same wake-eventfd + channel pair
    /// `push_*` uses to send input, with an `mpsc::Sender` reply mirroring
    /// [`Client::debug_map_frame`]'s round-trip to the render thread. A
    /// bounded timeout means a wedged net thread fails loudly rather than
    /// hanging the caller.
    pub fn cdf53_coverage(&self) -> Result<Cdf53Coverage, ClientError> {
        let tx = self
            .net_cmd_tx
            .as_ref()
            .ok_or_else(|| ClientError::Cdf53Coverage("not connected".into()))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(NetCommand::Cdf53Coverage(reply_tx))
            .map_err(|_| ClientError::Cdf53Coverage("net thread is not running".into()))?;
        self.wake_net_thread();
        reply_rx.recv_timeout(CDF53_COVERAGE_TIMEOUT).map_err(|_| {
            ClientError::Cdf53Coverage(format!(
                "net thread did not reply within {CDF53_COVERAGE_TIMEOUT:?} (wedged net thread?)"
            ))
        })
    }

    /// Wake the net thread's `epoll_wait`, if a session is up.
    fn wake_net_thread(&self) {
        if let Some(ctl) = &self.ctl {
            ctl.wake().signal();
        }
    }

    /// Send one `NetCommand` to the net thread and wake its `epoll_wait`,
    /// so a queued command is never left waiting for the next unrelated
    /// wakeup (the UDP fd or the timerfd) to notice it.
    ///
    /// Returns `false` when the command was not queued (not connected, or
    /// the net thread has gone).
    fn send_net_command(&self, cmd: NetCommand) -> bool {
        let Some(tx) = &self.net_cmd_tx else {
            tracing::warn!("push_*/request_display_mode called before connect(); dropping");
            return false;
        };
        if tx.send(cmd).is_err() {
            return false;
        }
        self.wake_net_thread();
        true
    }

    fn send_input(&self, bytes: Vec<u8>) {
        self.send_net_command(NetCommand::SendInput(bytes));
    }

    /// Ask the server to switch to `width`x`height`.
    ///
    /// Deliberately un-debounced on this side: the server already debounces
    /// (250 ms) display-mode requests, and debouncing again here would only
    /// make the effective delay the sum of both. Call this on every resize
    /// event and let the server collapse them.
    ///
    /// All of `request_display_mode` and `push_*` take `&self`: they only touch an `mpsc::Sender`
    /// and an eventfd write, both safe from any thread. The lifecycle calls
    /// (`connect`, `disconnect`, `attach_bridge`) stay `&mut self`; a
    /// concurrent embedder (the C shim) serialises them behind a lock.
    pub fn request_display_mode(&self, width: u16, height: u16) {
        self.send_net_command(NetCommand::RequestDisplayMode { width, height });
    }

    /// The session clock's reading now, in microseconds truncated to the `u32`
    /// an INPUT message carries (`client_time_us`).
    fn input_time_us(&self) -> u32 {
        let base = *self
            .session_base
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ghostframe_client_core::input::client_time_us_from(
            Instant::now().saturating_duration_since(base).as_micros() as u64,
        )
    }

    pub fn push_key(&self, keysym: u32, down: bool) {
        self.send_input(input::encode_key(keysym, down, self.input_time_us()))
    }

    pub fn push_pointer_motion(&self, x: i16, y: i16) {
        self.send_input(input::encode_motion(x, y, self.input_time_us()))
    }

    pub fn push_pointer_button(&self, x: i16, y: i16, button: u8, down: bool) {
        self.send_input(input::encode_button(
            x,
            y,
            button,
            down,
            self.input_time_us(),
        ))
    }

    pub fn push_wheel(&self, dx: i16, dy: i16) {
        self.send_input(input::encode_wheel(dx, dy, self.input_time_us()));
    }
}

// The C shim shares a `Client` between threads behind an `RwLock`, which
// requires both. Fails to compile if a future field makes `Client` !Send or
// !Sync, instead of the shim quietly becoming unsound.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
};

impl Drop for Client {
    fn drop(&mut self) {
        // A `Client` dropped while its threads are still running would
        // leave them holding a `queue`/`published` Arc past the point any
        // consumer can observe -- harmless by itself, but the net thread
        // would keep driving a session nobody can interact with, and an
        // FFI consumer expects `gf_client_destroy` to actually stop
        // things. Always tear down cleanly, connected or not (this is a
        // no-op when there are no threads).
        self.shutdown_threads();
    }
}

/// Payload: the net thread stops at validated payloads and the decode thread
/// turns them into pixels -- see `decode_thread`. CDF 5/3 passes also stay
/// RLE-coded until there (it expands them in both decode modes), so this
/// thread only validates them and keeps one exact-size copy of the streams
/// per pass instead of expanding into planes.
fn payload_delivery(net: ClientNet) -> ClientNet {
    net.with_tile_delivery(TileDelivery::Payload)
        .with_cdf53_wire(true)
}

/// `CLOCK_MONOTONIC` in nanoseconds, read next to `Instant::now()` (the same
/// clock on Linux), for converting a host's timestamps.
fn monotonic_now() -> Option<(u64, Instant)> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let now = Instant::now();
    if rc != 0 {
        return None;
    }
    let secs = u64::try_from(ts.tv_sec).ok()?;
    let nanos = u64::try_from(ts.tv_nsec).ok()?;
    Some((secs.checked_mul(1_000_000_000)?.checked_add(nanos)?, now))
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    use ghostframe_client_net::ClientNetConfig;

    fn net() -> ClientNet {
        ClientNet::new(
            ClientNetConfig {
                server_name: "test".into(),
                server_cert_sha256: [0; 32],
                supports_h264: false,
                display: None,
            },
            0,
        )
        .expect("client net")
    }

    /// The native client's net thread must hand up validated, still-coded
    /// CDF 5/3 passes; losing the flag shows only as slower gf-net otherwise.
    #[test]
    fn the_native_client_delivers_cdf53_passes_as_wire() {
        assert!(!net().delivers_cdf53_wire(), "off unless asked for");
        assert!(payload_delivery(net()).delivers_cdf53_wire());
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;
    use ghostframe_client_core::trace::{TraceCodec, TraceDecoder};

    fn published_frame_with(latency: Option<InputLatency>) -> PublishedFrame {
        PublishedFrame {
            frame_id: 1,
            buffer_id: 0,
            damage: vec![],
            since_previous: None,
            width: 8,
            height: 8,
            modifier: 0,
            drm_format: 0,
            fd: -1,
            planes: vec![],
            input_latency: latency,
        }
    }

    #[test]
    fn handle_marks_only_when_capturing_and_clears_on_disable() {
        let handle = DiagnosticsHandle::default();
        let mut ready = FrameTraceMarks::default();
        ready.note_ready(7, 50, TraceCodec::Tile);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        handle.merge_trace_marks(&ready);
        assert_eq!(handle.trace_mark_count(), 0, "off path ignores marks");
        assert!(!handle.is_trace_capturing_fast());

        handle.set_trace_capture(true);
        assert!(handle.is_trace_capturing_fast());
        handle.merge_trace_marks(&ready);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        handle.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 7,
                decoder: TraceDecoder::CpuTile,
            },
            150,
        );
        assert_eq!(handle.trace_stages_for(7).decode_us, Some(50));
        handle.set_trace_capture(false);
        assert_eq!(handle.trace_mark_count(), 0);
    }

    #[test]
    fn publish_sample_takes_measured_client_stages_when_capturing() {
        let handle = DiagnosticsHandle::default();
        handle.set_trace_capture(true);
        let mut ready = FrameTraceMarks::default();
        ready.note_datagram(9, 400, TraceCodec::H264);
        ready.note_ready(9, 500, TraceCodec::H264);
        handle.merge_trace_marks(&ready);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 9,
                decoder: TraceDecoder::WebCodecs,
            },
            600,
        );
        handle.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 9,
                decoder: TraceDecoder::WebCodecs,
            },
            700,
        );
        let latency = InputLatency {
            total_us: 1_000,
            server_us: 300,
            echo_source: 1,
            frame_seq: 9,
            input_echo: 100,
            stages: [100, 200],
        };
        handle.record_publish(&published_frame_with(Some(latency)), 1_100);
        let samples = handle.trace_samples();
        assert_eq!(samples[0].client.receive_us, Some(100));
        assert_eq!(samples[0].client.decode_queue_us, Some(100));
        assert_eq!(samples[0].client.decode_us, Some(100));
    }

    fn config(supports_h264: bool) -> Config {
        Config {
            hostname: "diag-test".into(),
            authkey: String::new(),
            state_dir: std::env::temp_dir().join("ghostframe-native-diag-test"),
            supports_h264,
            n_export_buffers: 3,
            preferred_modifiers: vec![],
            debug_map_frames: false,
            display: None,
            control_url: None,
            gpu: GpuOptions::default(),
        }
    }

    /// A fresh, disconnected client reports its capability, wire epoch and
    /// zero counters without opening a session or reading pixels.
    #[test]
    fn fresh_client_diagnostics_snapshot_is_disconnected_and_zero() {
        let client = Client::new(config(false)).expect("create client");
        let snapshot = client.diagnostics_snapshot();
        assert!(!snapshot.connected);
        assert!(!snapshot.supports_h264);
        assert_eq!(snapshot.supports_h264, client.supports_h264());
        assert_eq!(snapshot.wire_epoch, ghostframe_protocol::WIRE_EPOCH);
        assert_eq!(snapshot.frames_presented, 0);
        assert_eq!(snapshot.last_input_latency, None);
        assert!(snapshot.trace_samples.is_empty());
        assert!(snapshot.server_trace_records.is_empty());
        assert_eq!(
            snapshot,
            NativeDiagnosticsSnapshot {
                connected: false,
                supports_h264: false,
                wire_epoch: ghostframe_protocol::WIRE_EPOCH,
                frames_presented: 0,
                last_input_latency: None,
                trace_samples: Vec::new(),
                server_trace_records: Vec::new(),
                recent_errors: Vec::new(),
                core_stats: NativeCoreStats::default(),
            }
        );
        assert_eq!(
            NativeDiagnosticsSnapshot::default(),
            NativeDiagnosticsSnapshot {
                connected: false,
                supports_h264: false,
                wire_epoch: 0,
                frames_presented: 0,
                last_input_latency: None,
                trace_samples: Vec::new(),
                server_trace_records: Vec::new(),
                recent_errors: Vec::new(),
                core_stats: NativeCoreStats::default(),
            }
        );
    }

    #[test]
    fn diagnostics_handle_toggles_trace_capture_and_clears() {
        let client = Client::new(config(false)).expect("create client");
        let handle = client.diagnostics_handle();
        assert!(!handle.is_trace_capturing());
        assert!(handle.set_trace_capture(true));
        assert_eq!(
            handle.capture_flag().load(AtomicOrdering::Acquire),
            handle.is_trace_capturing()
        );
        assert!(
            !handle.set_trace_capture(true),
            "unchanged toggle reports false"
        );
        assert!(handle.is_trace_capturing());
        assert!(handle.trace_samples().is_empty());
        handle.clear_trace_samples();
        let epoch = handle.trace_epoch();
        let server_epoch = handle.server_trace_epoch();
        handle.clear_server_trace_records();
        assert_eq!(handle.trace_epoch(), epoch);
        assert!(handle.server_trace_epoch() != server_epoch);
        assert!(
            handle.is_trace_capturing(),
            "clearing server records preserves capture"
        );
        assert!(handle.set_trace_capture(false));
        assert!(!handle.is_trace_capturing());
        assert_eq!(
            handle.capture_flag().load(AtomicOrdering::Acquire),
            handle.is_trace_capturing()
        );
    }

    #[test]
    fn clearing_server_trace_records_leaves_client_trace_epoch_and_marks_alone() {
        let handle = DiagnosticsHandle::default();
        handle.set_trace_capture(true);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 5,
                decoder: TraceDecoder::CpuTile,
            },
            100,
        );
        handle.apply_trace_phase(
            TracePhase::DecodeEnd {
                frame_seq: 5,
                decoder: TraceDecoder::CpuTile,
            },
            180,
        );
        let trace_epoch = handle.trace_epoch();
        let server_epoch = handle.server_trace_epoch();
        handle.clear_server_trace_records();
        assert_eq!(
            handle.trace_epoch(),
            trace_epoch,
            "clearing server records must not reset the client trace window"
        );
        assert_ne!(handle.server_trace_epoch(), server_epoch);
        assert!(
            handle.is_trace_capturing(),
            "server clear preserves capture"
        );
        assert_eq!(
            handle.trace_stages_for(5).decode_us,
            Some(80),
            "client stage marks survive a server-only clear"
        );
    }

    #[test]
    fn clearing_trace_samples_or_marks_is_durable_while_other_rings_survive() {
        let handle = DiagnosticsHandle::default();
        handle.set_trace_capture(true);
        let latency = InputLatency {
            total_us: 1_000,
            server_us: 300,
            echo_source: 1,
            frame_seq: 7,
            input_echo: 100,
            stages: [100, 200],
        };
        handle.record_publish(&published_frame_with(Some(latency)), 1_100);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 8,
                decoder: TraceDecoder::CpuTile,
            },
            1_200,
        );
        handle
            .state()
            .lock()
            .unwrap()
            .server_trace_records
            .push(ServerTraceEntry {
                record: ServerTraceRecord {
                    frame_seq: 7,
                    ..Default::default()
                },
                events: Vec::new(),
            });

        let epoch = handle.trace_epoch();
        let revision = handle.revision();
        handle.clear_trace_samples();
        assert!(handle.trace_samples().is_empty(), "samples cleared");
        assert_eq!(handle.trace_mark_count(), 0, "marks cleared with samples");
        assert!(handle.is_trace_capturing(), "capture preserved");
        assert_ne!(handle.trace_epoch(), epoch, "clear advances the epoch");
        assert!(handle.revision() > revision, "clear dirties the snapshot");
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records.len(),
            1,
            "clearing samples leaves server records alone"
        );

        handle.set_trace_capture(true);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 9,
                decoder: TraceDecoder::CpuTile,
            },
            1_300,
        );
        let epoch = handle.trace_epoch();
        let revision = handle.revision();
        handle.clear_trace_marks();
        assert_eq!(handle.trace_mark_count(), 0, "marks cleared");
        assert!(handle.is_trace_capturing(), "capture preserved");
        assert_ne!(handle.trace_epoch(), epoch, "clear marks advances epoch");
        assert!(handle.revision() > revision, "clear marks dirties snapshot");
        assert_eq!(
            handle.state().lock().unwrap().server_trace_records.len(),
            1,
            "clearing marks leaves server records alone"
        );
    }

    #[test]
    fn session_teardown_forgets_all_trace_rings_and_keeps_capture() {
        let mut client = Client::new(config(false)).expect("create client");
        client.set_trace_capture(true);
        let handle = client.diagnostics_handle();
        let latency = InputLatency {
            total_us: 1_000,
            server_us: 300,
            echo_source: 1,
            frame_seq: 7,
            input_echo: 100,
            stages: [100, 200],
        };
        handle.record_publish(&published_frame_with(Some(latency)), 1_100);
        handle.apply_trace_phase(
            TracePhase::DecodeStart {
                frame_seq: 8,
                decoder: TraceDecoder::CpuTile,
            },
            1_200,
        );
        handle
            .state()
            .lock()
            .unwrap()
            .server_trace_records
            .push(ServerTraceEntry {
                record: ServerTraceRecord {
                    frame_seq: 7,
                    ..Default::default()
                },
                events: Vec::new(),
            });
        assert_eq!(handle.trace_samples().len(), 1);
        assert_eq!(handle.trace_mark_count(), 1);
        assert_eq!(handle.state().lock().unwrap().server_trace_records.len(), 1);
        let epoch = handle.trace_epoch();
        let revision = handle.revision();
        let ctl = SessionCtl::new_with_diagnostics(Arc::clone(&client.queue), handle.clone())
            .expect("session ctl");
        client.threads = Some(ThreadSet::new(ctl));

        client.shutdown_threads();

        assert!(handle.is_trace_capturing(), "teardown preserves capture");
        assert!(
            handle.trace_samples().is_empty(),
            "old session samples are gone"
        );
        assert_eq!(handle.trace_mark_count(), 0, "old session marks are gone");
        assert!(
            handle
                .state()
                .lock()
                .unwrap()
                .server_trace_records
                .is_empty(),
            "old session server trace records are gone"
        );
        assert_ne!(handle.trace_epoch(), epoch, "teardown advances the epoch");
        assert!(handle.revision() > revision);
    }

    #[test]
    fn concurrent_trace_capture_calls_keep_state_and_atomic_in_sync() {
        let handle = Arc::new(DiagnosticsHandle::default());
        let threads: Vec<_> = (0..4)
            .map(|worker| {
                let handle = Arc::clone(&handle);
                std::thread::spawn(move || {
                    for i in 0..500 {
                        handle.set_trace_capture((i + worker) % 2 == 0);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(
            handle.is_trace_capturing(),
            handle.capture_flag().load(AtomicOrdering::Acquire)
        );
    }

    #[test]
    fn server_trace_records_flow_into_snapshot_and_clear_off() {
        let client = Client::new(config(false)).expect("create client");
        let record = ServerTraceRecord {
            frame_seq: 17,
            input_echo: 900,
            echo_source: 1,
            capture_us: 12,
            stages: [30, 40],
            ..Default::default()
        };
        let entry = ServerTraceEntry {
            record,
            events: vec![ServerTraceEvent {
                kind: TraceEventKind::Loss,
                offset_us: 55,
                bundle_seq: Some(3),
                reason: Some(1),
                ..Default::default()
            }],
        };
        client.set_trace_capture(true);
        client
            .diagnostics
            .state
            .lock()
            .unwrap()
            .server_trace_records
            .push(entry.clone());
        assert_eq!(
            client.diagnostics_snapshot().server_trace_records,
            vec![entry.clone()]
        );
        client.clear_server_trace_records();
        assert!(
            client
                .diagnostics_snapshot()
                .server_trace_records
                .is_empty()
        );
        client
            .diagnostics
            .state
            .lock()
            .unwrap()
            .server_trace_records
            .push(entry);
        client.set_trace_capture(false);
        assert!(
            client
                .diagnostics_snapshot()
                .server_trace_records
                .is_empty(),
            "disabling capture clears server trace records too"
        );
    }
    #[test]
    fn recent_errors_and_core_stats_are_bounded_and_visible() {
        let client = Client::new(config(false)).expect("create client");
        let handle = client.diagnostics_handle();
        let start = client.diagnostics_revision();
        assert!(client.diagnostics_snapshot().recent_errors.is_empty());
        assert_eq!(
            client.diagnostics_snapshot().core_stats,
            NativeCoreStats::default()
        );
        for i in 0..(MAX_RECENT_DIAGNOSTIC_EVENTS + 3) {
            client.record_diagnostic_warning(&format!("warning {i}"));
        }
        client.record_diagnostic_error("renderer flush failed: test");
        let snap = client.diagnostics_snapshot();
        assert_eq!(snap.recent_errors.len(), MAX_RECENT_DIAGNOSTIC_EVENTS);
        assert_eq!(snap.recent_errors[0].message, "warning 4");
        assert_eq!(
            snap.recent_errors.last().unwrap().severity,
            DiagnosticSeverity::Error
        );
        assert_eq!(
            snap.recent_errors.last().unwrap().message,
            "renderer flush failed: test"
        );
        assert_ne!(client.diagnostics_revision(), start);
        let before_toggle = client.diagnostics_revision();
        assert!(!handle.set_trace_capture(false), "off is already the state");
        assert_eq!(
            client.diagnostics_revision(),
            before_toggle,
            "a no-op capture toggle must not dirty the snapshot"
        );
        client.set_trace_capture(false);
        assert_eq!(
            client.diagnostics_revision(),
            before_toggle,
            "Client::set_trace_capture(false) off is a no-op"
        );
        assert!(handle.set_core_stats(9, 3));
        assert!(
            !handle.set_core_stats(9, 3),
            "unchanged core stats are a no-op"
        );
        let snap = client.diagnostics_snapshot();
        assert_eq!(
            snap.core_stats,
            NativeCoreStats {
                samples_accepted: 9,
                samples_rejected: 3,
            }
        );
        // Baseline ring survives capture off/disable (always-on context).
        client.set_trace_capture(false);
        assert_eq!(
            client.diagnostics_snapshot().recent_errors.len(),
            MAX_RECENT_DIAGNOSTIC_EVENTS
        );
    }
}
