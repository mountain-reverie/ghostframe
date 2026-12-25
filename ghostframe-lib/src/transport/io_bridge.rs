// SPDX-License-Identifier: AGPL-3.0-or-later
//! Tokio async event loop bridging ghostbridge and quinn-proto.
//!
//! `IoBridge` wraps a ghostbridge socketpair fd (as a tokio `UnixStream`) and
//! drives a `QuicServer` state machine:
//!
//! ```text
//! select!:
//!   - read_exact(header) from UnixStream → parse frame → endpoint.handle → drain
//!   - sleep_until(next_timeout)           → handle_timeout               → drain
//! drain:
//!   - while let Some(t) = poll_transmit { write_all(encode_frame(t)) }
//!   - poll_events → log
//! ```

use std::future::{Future, pending};
use std::io;
use std::net::SocketAddr;
use std::os::unix::io::FromRawFd;
use std::pin::Pin;

use bytes::BytesMut;
use quinn_proto::{ConnectionHandle, Event, StreamEvent};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream as TokioUnixStream;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time::{Instant as TokioInstant, sleep_until};

use rayon::prelude::*;
use smallvec::smallvec;

use crate::capture::gpu_pipeline::{GpuError, GpuFrameProcessor};
use crate::server::FrameSubmission;
use crate::tile::{DirtyTracker, TileGrid};
use crate::transport::ghostbridge::{
    GhostbridgeConfig, GhostbridgeHandle, MAX_FRAME_LEN, encode_frame, encode_frame_append,
    parse_frame_rest,
};
use crate::transport::peer_auth::{
    AccessPolicy, AllowReason, Decision, DenialLog, PeerGate, PeerLookup, Recheck,
    SessionRechecker, TsnetWhoIs, WhoIsError,
};
use crate::transport::protocol::{Codec, FrameRefInfo, MAX_TILE_PAYLOAD, fragment_frame_ref};
use crate::transport::quic::QuicServer;
use crate::transport::reliable_emitter::emission_queue::WireClass;
use crate::transport::webtransport::WebTransportServer;
use ghostframe_protocol::eviction::{EvictionReason, build_eviction_record};
use ghostframe_protocol::record::TileRecord;
use std::sync::Arc;

/// Tracing target the moved-out code keeps logging under: the child modules
/// would otherwise report `module_path!()` of the child.
const LOG_TARGET: &str = "ghostframe_lib::transport::io_bridge";

#[path = "io_bridge/error.rs"]
mod error;
pub use error::BridgeError;

#[path = "io_bridge/display_mode.rs"]
mod display_mode;
use display_mode::{DISPLAY_MODE_DEBOUNCE_US, HostIo, PendingDisplayMode};
#[cfg(test)]
use display_mode::{MIN_MODE_HEIGHT, MIN_MODE_WIDTH};

#[path = "io_bridge/inbound_diag.rs"]
mod inbound_diag;
#[path = "io_bridge/input_echo.rs"]
mod input_echo;
use inbound_diag::InboundDiag;
#[path = "io_bridge/session.rs"]
mod session;
use session::{Access, DEFAULT_SCALE_MILLI, Sessions};
#[cfg(test)]
use session::{
    CLOSE_CODE_EVICTED, CLOSE_CODE_NO_HELLO, CLOSE_CODE_SESSION_START_RATE_LIMITED,
    CLOSE_CODE_TAKEOVER_RATE_LIMITED, EVICT_CLOSE_GRACE, HELLO_DEADLINE, TAKEOVER_MIN_INTERVAL,
};

#[path = "io_bridge/bundle_tx.rs"]
mod bundle_tx;
use bundle_tx::Wire;
#[path = "io_bridge/stats_service.rs"]
mod stats_service;
use stats_service::{StatsService, Telemetry};

#[path = "io_bridge/trace_service.rs"]
mod trace_service;
use trace_service::TraceService;
pub(crate) use trace_service::TraceSnapshot;

#[path = "io_bridge/block_tx.rs"]
mod block_tx;
use block_tx::FecTx;

#[path = "io_bridge/ack_dispatch.rs"]
mod ack_dispatch;
#[cfg(test)]
pub(crate) mod test_ack;
#[cfg(test)]
pub(crate) mod test_input;

#[path = "io_bridge/bwe_glue.rs"]
mod bwe_glue;
use bwe_glue::LossPath;
pub(crate) use bwe_glue::TierLatencyStats;
#[cfg(test)]
use bwe_glue::select_live_rtt;
use bwe_glue::{
    ActiveProbe, BWE_SAMPLES_BUFFER_CAPACITY, BweSample, MAX_PENDING_LOSSES, PassTier,
    TRANSMISSION_LEDGER_CAPACITY, pass_tier,
};

#[path = "io_bridge/model_glue.rs"]
mod model_glue;

#[path = "io_bridge/pacing.rs"]
mod pacing;
use pacing::RateCtl;
pub(crate) use pacing::SCHEDULER_TICK_INTERVAL_US;

#[path = "io_bridge/emit.rs"]
mod emit;
use emit::TileTx;

#[path = "io_bridge/exit_repaint.rs"]
mod exit_repaint;
#[path = "io_bridge/h264_rate.rs"]
mod h264_rate;
#[path = "io_bridge/h264_refs.rs"]
mod h264_refs;
pub(crate) use h264_refs::RefsReport;
#[path = "io_bridge/h264_tx.rs"]
mod h264_tx;
#[path = "io_bridge/repair_status.rs"]
mod repair_status;
pub use h264_tx::H264Report;
use h264_tx::H264Tx;
pub use h264_tx::IdrCause;

#[path = "io_bridge/frame_backend.rs"]
mod frame_backend;
#[cfg(any(test, feature = "browserless-harness"))]
pub(crate) use frame_backend::H264Request;
#[cfg(any(test, feature = "browserless-harness"))]
pub use frame_backend::TileRequest;
pub use frame_backend::{
    AnalyseError, Analysed, Cdf53Encoded, Control, FrameBackend, OwnedPalRle, PixelSource,
    ScreenImage, TileOut, TileTimings,
};
pub(crate) use frame_backend::{Cdf53Tile, EscalationSlot, GpuBackend, H264Out, H264Reply};

#[path = "io_bridge/frame_worker.rs"]
mod frame_worker;
mod transport_probe;
#[cfg(any(test, feature = "browserless-harness"))]
pub use block_tx::block_k_bucket_range;
use frame_worker::{FinishAction, FramePipeline, FromWorker, ToWorker};
pub use transport_probe::{FecAdaptProbe, TransportProbe};

#[path = "io_bridge/frame.rs"]
mod frame;
#[cfg(test)]
use frame::InFlight;
use frame::{FramePath, Mode};
#[cfg(test)]
use frame::{
    PalRleTileWorkPrep, apply_gpu_metrics, clamp_gpu_tile_count, monotonic_now_ns,
    populate_gpu_metrics,
};

#[path = "io_bridge/harness.rs"]
mod harness;
#[path = "io_bridge/stat_lines.rs"]
mod stat_lines;
#[cfg(any(test, feature = "browserless-harness"))]
pub use harness::{InjectedFrame, InjectedH264};
use stat_lines::{
    BumpCountsLine, ColorHistogramLine, CumulativeEmitLine, DeliveryRateLine, FecAdaptLine,
    FecBlocksLine, FecInboundLine, H264FeedbackLine, H264RefsLine, H264StatsLine, LossPathLine,
};

#[path = "io_bridge/snapshot.rs"]
mod snapshot;
pub use snapshot::BridgeSnapshot;

#[cfg(any(test, feature = "browserless-harness"))]
#[path = "io_bridge/mem_stream.rs"]
mod mem_stream;
#[cfg(any(test, feature = "browserless-harness"))]
pub use mem_stream::{MemStream, mem_stream_pair};

/// What the bridge reads packets from and writes them to.
///
/// In a production build this *is* the ghostbridge `UnixStream`: the alias
/// adds no indirection. Under `cfg(test)` / `browserless-harness` it is an
/// enum that can also be an in-memory pipe, which is what lets the harness
/// step the loop without a kernel socket and a reactor between it and the
/// bridge (see `IoBridge::step_until_idle`).
#[cfg(not(any(test, feature = "browserless-harness")))]
type BridgeStream = TokioUnixStream;

#[cfg(any(test, feature = "browserless-harness"))]
enum BridgeStream {
    Unix(TokioUnixStream),
    Mem(MemStream),
}

/// The daemon's socket as the bridge's stream. A conversion with the harness
/// types in the build; the identity without them, where `.into()` would be a
/// useless conversion.
#[cfg(not(any(test, feature = "browserless-harness")))]
fn bridge_stream(stream: TokioUnixStream) -> BridgeStream {
    stream
}

#[cfg(any(test, feature = "browserless-harness"))]
fn bridge_stream(stream: TokioUnixStream) -> BridgeStream {
    stream.into()
}

#[cfg(test)]
impl BridgeStream {
    /// Readiness of the underlying socket, for the unit tests that wait on
    /// the bridge's socketpair. Only the socket variant has a reactor to wait
    /// on; the pipe is readable exactly when it holds bytes.
    async fn readable(&self) -> io::Result<()> {
        match self {
            Self::Unix(s) => s.readable().await,
            Self::Mem(_) => Ok(()),
        }
    }
}

#[cfg(any(test, feature = "browserless-harness"))]
impl From<TokioUnixStream> for BridgeStream {
    fn from(s: TokioUnixStream) -> Self {
        Self::Unix(s)
    }
}

#[cfg(any(test, feature = "browserless-harness"))]
impl tokio::io::AsyncRead for BridgeStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => tokio::io::AsyncRead::poll_read(Pin::new(s), cx, buf),
            Self::Mem(s) => tokio::io::AsyncRead::poll_read(Pin::new(s), cx, buf),
        }
    }
}

#[cfg(any(test, feature = "browserless-harness"))]
impl tokio::io::AsyncWrite for BridgeStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Unix(s) => tokio::io::AsyncWrite::poll_write(Pin::new(s), cx, buf),
            Self::Mem(s) => tokio::io::AsyncWrite::poll_write(Pin::new(s), cx, buf),
        }
    }
    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => tokio::io::AsyncWrite::poll_flush(Pin::new(s), cx),
            Self::Mem(s) => tokio::io::AsyncWrite::poll_flush(Pin::new(s), cx),
        }
    }
    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Unix(s) => tokio::io::AsyncWrite::poll_shutdown(Pin::new(s), cx),
            Self::Mem(s) => tokio::io::AsyncWrite::poll_shutdown(Pin::new(s), cx),
        }
    }
}

// ---------------------------------------------------------------------------
// Clock discipline
// ---------------------------------------------------------------------------
// This file has exactly two deliberate exceptions to "always call
// now_std()", each measuring something that must keep moving even while the
// browserless harness has tokio's clock paused. Everything else in the server
// loop goes through now_std():
//
//   1. The `process_frame` duration probe (`t0`/`dt_us`, ~line 1000 below) --
//      measures real CPU cost of encode work, not protocol/deadline time.
//   2. `monotonic_now_ns()` (below) -- reads `CLOCK_MONOTONIC` directly and
//      is paired *offline*, after the fact, with ghostframe-server's `capture_done_ns`
//      timestamp from a separate process. Neither process shares the other's
//      tokio runtime, so there is no virtual clock to route through here.
//
// Any new timing probe you add should be `now_std()` unless it is
// measuring real wall/CPU time for something outside tokio's control (in
// which case: name it here too, and gate the `.elapsed()` call behind
// `#[allow(clippy::disallowed_methods, reason = "...")]` with a
// site-specific justification -- see clippy.toml at the workspace root).
// ---------------------------------------------------------------------------

/// Current time as a `std::time::Instant`, sourced from tokio's clock.
///
/// Every deadline the bridge computes flows from here, so
/// `tokio::time::pause()` controls the whole server loop: the browserless
/// harness advances virtual time and a 60-second scene costs its event count,
/// not its duration. In production tokio's clock is the system clock, so this
/// is exactly `Instant::now()`.
///
/// **Never call `.elapsed()` or `Instant::now() - x` on a value from here**
/// — both read the wall clock and saturate to `0ns` against a virtual
/// instant. Compute durations with `now_std().duration_since(earlier)`
/// instead, where `earlier` also came from `now_std()`.
///
/// `pub(crate)`: the harness in `ghostframe-e2e` reaches it through
/// `harness_api::now_std`, which stamps its own timestamps on tokio's clock.
pub(crate) fn now_std() -> std::time::Instant {
    #[cfg(test)]
    NOW_STD_READ_COUNT.with(|count| count.set(count.get().saturating_add(1)));
    now_std_impl()
}

// Test-only count of `now_std` reads on the current thread, so an off-path
// test can prove trace hooks add no clock read.
#[cfg(test)]
std::thread_local! {
    static NOW_STD_READ_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Test-only count of `now_std` reads on the current thread.
#[cfg(test)]
pub(crate) fn now_std_read_count() -> u64 {
    NOW_STD_READ_COUNT.with(std::cell::Cell::get)
}

fn now_std_impl() -> std::time::Instant {
    tokio::time::Instant::now().into_std()
}

/// Shortest gap between two IDRs requested by client reset requests.
const RESET_REQUEST_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
use crate::transport::log_limit::LOG_WARN_INTERVAL;

/// Scratch buffer size for quinn-proto's `endpoint.handle` / `conn.poll_transmit`.
/// Sized above a 1500-byte MTU with headroom for ECN/padding; quinn-proto may
/// write a full datagram into this buffer in a single call.
const QUIC_SCRATCH: usize = 2048;

/// Gather frames from `next` (which appends one framed packet to the batch and
/// returns `None` when there are no more) and write them to `w` in chunks of
/// at least `limit` bytes, plus a final partial chunk. The bytes written are
/// the frames concatenated in order. A write error drops the unwritten batch;
/// callers treat it as fatal for the bridge.
async fn write_batched<W, F>(w: &mut W, limit: usize, mut next: F) -> io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
    F: FnMut(&mut Vec<u8>) -> Option<()>,
{
    let mut batch: Vec<u8> = Vec::new();
    while next(&mut batch).is_some() {
        if batch.len() >= limit {
            w.write_all(&batch).await?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        w.write_all(&batch).await?;
    }
    Ok(())
}

/// `drain_outbound` flushes its gathered frames once they reach this size.
/// 32 KiB costs the same syscall time as 64 KiB on the `frame_io` bench
/// (2.4-2.6 ms per 4K frame of packets) and holds the first packet back half
/// as long; 16 KiB is ~25 % slower and 8 KiB ~75 % slower.
const OUTBOUND_BATCH_BYTES: usize = 32 * 1024;

// Period (in frames) between cumulative-emit log lines. 60 frames ≈ 2 s
// at the daemon's 30 fps capture rate, which is the same cadence as
// the client's periodic `stats:` log — so the two lines line up
// naturally for side-by-side delta inspection.
const CUMULATIVE_EMIT_LOG_INTERVAL_FRAMES: u32 = 60;

/// Inbound packets the event loop will take back to back before the frame
/// and injection arms get a turn regardless.
///
/// Inbound is polled ahead of frames (see the `select!` in `IoBridge::run`),
/// which is safe only if it cannot starve them in turn. A packet costs tens
/// of microseconds and a client's send rate is bounded by its own
/// acknowledgement traffic, so in practice this never binds; it is here so
/// that a peer sending as fast as it can gets a slow session, not a frozen
/// one.
const INBOUND_STREAK_LIMIT: u32 = 64;

// ---------------------------------------------------------------------------
// Bench telemetry: per-frame send-side stats
// ---------------------------------------------------------------------------

/// Per-codec send counters accumulated during a frame's tile dispatch.
/// Counts tiles (not fragments): a multi-fragment Cdf53 tile increments
/// `cdf53` by 1, regardless of the number of QUIC datagrams emitted.
#[derive(Default, Clone, Copy)]
struct CodecHistogram {
    solid: u16,
    palrle: u16,
    cdf53: u16,
    h264: u8,
}

/// Accumulator filled during `dispatch_dirty_tiles_via_scheduler` (and the
/// H264 branch of `process_frame_gpu`). Returned so callers can emit a single
/// `frame.last_send` event after the last datagram is handed to QUIC.
#[derive(Default)]
pub(crate) struct FrameSendStats {
    total_wire_bytes: u32,
    tile_count: u16,
    codec_histogram: CodecHistogram,
}

impl FrameSendStats {
    /// Fold the stats of a later admission pass for the same frame in.
    fn accumulate(&mut self, other: &FrameSendStats) {
        self.total_wire_bytes = self.total_wire_bytes.saturating_add(other.total_wire_bytes);
        self.tile_count = self.tile_count.saturating_add(other.tile_count);
        let (a, b) = (&mut self.codec_histogram, &other.codec_histogram);
        a.solid = a.solid.saturating_add(b.solid);
        a.palrle = a.palrle.saturating_add(b.palrle);
        a.cdf53 = a.cdf53.saturating_add(b.cdf53);
        a.h264 = a.h264.saturating_add(b.h264);
    }
}

// ---------------------------------------------------------------------------

/// Number of frames the server re-emits the frame-dimensions datagram after
/// any dimension change. At 5% packet loss, probability of all 10 being lost
/// is 0.05^10 ≈ 9.7e-14.
const FRAME_DIMENSIONS_RETRANSMITS: u8 = 10;

/// An arm of the `select!` in `IoBridge::run`. See `IoBridge::loop_arm_trace`.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopArm {
    Timeout,
    PeerLookup,
    Inbound,
    Frame,
    FrameResult,
    Injected,
    InjectedHeld,
}

/// What survives from one pass of the event loop to the next.
///
/// Lives on the bridge, not on `run()`'s stack, so a caller that drives the
/// loop one turn at a time (the browserless harness) and `run()` itself see
/// the same state.
struct LoopState {
    /// Scratch for the 8-byte frame header the inbound arm reads.
    header: [u8; 8],
    /// [BRIDGE-DIAG] per-select-arm counters so a periodic heartbeat shows
    /// whether the loop is alive and which arm dominates.
    diag_iters: u64,
    diag_timeout_arm: u64,
    diag_frame_arm: u64,
    diag_inbound_arm: u64,
    diag_last_heartbeat: std::time::Instant,
    /// Consecutive inbound packets taken without a frame arm running.
    inbound_streak: u32,
}

/// How a turn of the event loop ended.
enum TurnEnd {
    /// Turn again.
    Continue,
    /// The ghostbridge stream reached EOF: the loop is over.
    Eof,
}

pub struct IoBridge {
    /// Keep the ghostbridge handle alive so the socketpair fd stays open.
    /// `None` only in the test-only constructor, which builds directly from a
    /// `UnixStream::pair()` and has no tsnet node to own.
    _handle: Option<GhostbridgeHandle>,
    stream: BridgeStream,
    server: QuicServer,
    /// The local address of the UDP listener; passed as `local_ip` to
    /// quinn-proto.  The bridge binds a single port, so this is constant.
    local_addr: SocketAddr,
    /// Counters and rate limiters for what clients send that the bridge refuses (`inbound_diag.rs`).
    inbound_diag: InboundDiag,
    /// Inbound channel of captured frames to be fragmented and sent as datagrams.
    frame_rx: Option<mpsc::Receiver<FrameSubmission>>,
    /// One snapshot per turn (`snapshot.rs`). Read by the browserless harness
    /// and by `GhostframeServer::diagnostic_snapshot`; `send_replace` keeps
    /// the last value after the bridge is dropped.
    snapshot_tx: watch::Sender<BridgeSnapshot>,
    /// The trace ring snapshot, published only when the ring or capture
    /// generation changed.
    trace_snapshot_tx: watch::Sender<TraceSnapshot>,
    /// The trace service: ring, owner-gated subscriptions, drop counters.
    trace: TraceService,
    /// Harness-only knobs and logs (`harness.rs`); an empty struct in a daemon
    /// build.
    pub(crate) hooks: harness::HarnessHooks,
    /// State carried between turns of the event loop; see [`LoopState`].
    loop_state: LoopState,
    /// The frame-mode decision: the classifier, the last mode, the adaptation context and the suspension detector (`frame.rs`).
    mode: Mode,
    /// Reference instant (sourced from `now_std()`, so it tracks tokio's
    /// clock) that `decide_frame_mode_at`'s `now_us` is measured from. The
    /// classifier itself must stay clock-agnostic — it only ever sees a
    /// caller-supplied `now_us` — so this is where the bridge's own paused-
    /// clock discipline gets threaded through to the frame-mode hysteresis
    /// dwell timers (`enter_sustain_micros` / `exit_sustain_micros`).
    /// Stamped once at construction; never reset.
    epoch: std::time::Instant,
    /// The rate side: the bandwidth estimator and its samples, the probes, the admission bucket and the model controller glue (`pacing.rs`).
    rate: RateCtl,
    /// The tile codec path: the work scheduler, per-tile metrics, the palette table and fragment coverage (`emit.rs`).
    tile: TileTx,

    /// The send side of the rev 6 framing: the reliable emitter, the packer, the bundles parked for quinn and their bookkeeping (`bundle_tx.rs`).
    wire: Wire,
    /// The statistics service: the sessions subscribed to the stats stream and its counters (`stats_service.rs`).
    stats: StatsService,
    /// The frame in flight and the frame worker: sequence numbers, dirty tracking, the pipeline and its cushions (`frame.rs`).
    frame_path: FramePath,
    /// A failure `run` must stop on (the frame worker died).
    fatal: Option<BridgeError>,
    /// H.264 as a member of the transport: frame tracker, IDR hold and
    /// request policy, counters. See `h264_tx`.
    h264: H264Tx,
    /// FEC v2 on the send side: the mode in force, the block table, the adaptive controller, the repairs queued and their counters (`block_tx.rs`).
    fec: FecTx,
    /// Who is connected, and the session lifecycle bookkeeping (`session.rs`).
    sessions: Sessions,
    /// What the host provides: input injection, display control, the feedback sink (`display_mode.rs`).
    pub(crate) host: HostIo,
    /// What the bridge counts and measures: the transport probe, the instruments, the cumulative emission counters and the latency trackers (`stats_service.rs`).
    telemetry: Telemetry,
    /// The loss path: the transmission ledger, the departure mirror, the loss confirmer and what is parked until it rules (`bwe_glue.rs`).
    loss: LossPath,
    /// Diagnostic logging / one-shot dump toggles, parsed once at
    /// construction from the `LibConfig` the caller supplied. Ungated in
    /// every build — see `DiagnosticsConfig::from_lookup`'s doc comment for
    /// why these are live production toggles rather than test-only knobs.
    diagnostics_config: crate::config::DiagnosticsConfig,
    /// The process-local diagnostics runtime gate, attached by the
    /// executable (`LibConfig::diagnostics`). Off by default; the trace ring
    /// reads it on the echo path and each turn.
    diagnostics: Option<ghostframe_diagnostics::Diagnostics>,
    /// The access policy and the peer-lookup channel (`session.rs`).
    access: Access,
}

/// Upper bound on one identity lookup, including its wait for a blocking
/// thread. Ghostbridge bounds the LocalAPI call itself at 2 s; this catches
/// a lookup that never returns at all, so a held connection is always
/// resolved -- as a refusal -- rather than left waiting.
const PEER_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Per-cumulative-log bump counters. Reset on log emission.
#[derive(Default, Clone, Copy)]
struct BumpCountAccumulator {
    /// `bump_generation_collecting` in `dispatch_dirty_tiles_via_scheduler`
    /// (priority-queue path, Solid/PalRle/Raw — Cdf53 tiles are skipped
    /// before reaching this site).
    priority_path: u32,
    /// `bump_generation` in dirty-cdf53 encode step
    /// (`process_frame_gpu` line 2630). One per cdf53-classified dirty
    /// tile per frame.
    cdf53_dirty_path: u32,
    /// `bump_generation` in escalation encode step
    /// (`process_frame_gpu` line 2711). One per
    /// idle-escalation-promoted tile per frame.
    cdf53_escalation_path: u32,
}

/// Cumulative count of datagrams the server has handed to
/// `wt.send_datagram(...)`, keyed by source codec. Per-codec rather than
/// total so we can correlate with the per-codec client `rx` counters.
#[derive(Default, Clone, Copy)]
struct CumulativeEmitCounters {
    solid: u64,
    palrle: u64,
    cdf53: u64,
    h264: u64,
}

/// Unique-color histogram over dirty tiles for one frame, reset on every
/// log emission. Buckets mirror the classifier's decision boundaries:
/// 1 → Solid eligible, 2–16 → PalRle eligible, 17 → Cdf53 (overflow).
#[derive(Default, Clone, Copy)]
struct UniqueColorHistogram {
    bucket_1: u32,
    bucket_2_4: u32,
    bucket_5_16: u32,
    bucket_overflow: u32,
    bucket_unknown: u32,
}

/// Frame identity (`seq` / `max_frag`) captured from the
/// most recent `drain_scheduler_into_quinn` call, regardless of which
/// caller triggered it (per-frame dispatch, an admission pass, or
/// injected-scene drain). Never cleared: it always holds the last
/// valid identity, which is what an admission pass with no frame of its own
/// tags the work it pulls with.
///
/// BWE probe-window bookkeeping (see `open_probe_window_for_burst`)
/// reuses this: `drain_scheduler_into_quinn` writes the `seq` into every TILE
/// record, and the client keys tile assembly / NACKs off that value, so a
/// probe drain cannot invent a seq the client has never seen. See `IoBridge::last_drain_frame_context`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DrainFrameContext {
    seq: u32,
    max_frag: usize,
}

/// Per-frame inputs passed into `dispatch_dirty_tiles_via_scheduler`.
///
/// Borrows the BGRA pixel buffer and bundles the layout (`stride`) plus the
/// transport-level identity (`seq`) so callers don't have to
/// spread parallel arguments at every dispatch site.
pub(crate) struct TileDispatchFrame<'a> {
    pub pixels: &'a [u8],
    pub stride: u32,
    pub seq: u32,
    /// Traced frame whose encode-done mark waits for fallback CDF 5/3
    /// encoding inside dispatch; `None` for untraced/CPU paths.
    pub trace_encode_frame: Option<u32>,
}

/// Turn the GPU processor's init result into the production backend, or a
/// startup error. The server has no software tile path (the owner's decision:
/// a software path would be an explicit future project), so a host without a
/// usable Vulkan compute device cannot run it, and it says so here rather than
/// starting up and dropping every frame.
fn require_gpu_backend(
    init: Result<GpuFrameProcessor, GpuError>,
) -> Result<Box<dyn FrameBackend>, BridgeError> {
    match init {
        Ok(p) => Ok(Box::new(GpuBackend::new(p))),
        Err(e) => Err(BridgeError::NoGpu(e)),
    }
}

/// Selects how `dispatch_dirty_tiles_via_scheduler` picks a codec per tile.
pub(crate) enum SchedulerEmissionPolicy {
    /// Test scaffolding, absent from production builds: no classifier, so every
    /// dirty tile is sent as CDF 5/3 (the CPU transform stands in for the GPU
    /// one). There is no software path at runtime.
    #[cfg(test)]
    TestCdf53All,
    /// GPU path: per-tile `CodecState` drives codec choice. `Solid` →
    /// `encode_solid`, `PalRle` → its prepared payload, everything else →
    /// CDF 5/3.
    GpuClassifierDriven,
}

impl SchedulerEmissionPolicy {
    /// The test-only route, which bypasses budgeting and sends everything.
    /// `TestCdf53All` exists only under `cfg(test)`, so a daemon's one variant
    /// is `false`. Exhaustive on purpose: a new production variant must say
    /// what it is here instead of defaulting to the test route.
    fn is_test_route(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::TestCdf53All => true,
            Self::GpuClassifierDriven => false,
        }
    }
}

/// Validate a frame header and return how many bytes follow it.
///
/// Split out of `process_inbound` so the bounds can be tested directly:
/// driving them through `run()` cannot distinguish a rejected frame from an
/// accepted one, because either way the read that follows ends in
/// `UnexpectedEof` once the peer closes and the loop swallows it identically.
///
/// `total_len` counts the 8-byte header itself, so the remainder is
/// `total_len - 8`.
fn validate_frame_header(total_len: usize, payload_len: usize) -> io::Result<usize> {
    // Minimum valid frame: header (8) + payload + port (2) + NUL (1) = 11.
    if total_len < 8 + payload_len + 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too short",
        ));
    }

    // ...and an upper bound, because the check above only rejects frames that
    // are too *small*. Without it a corrupt `total_len` drives a ~4 GiB
    // allocation and then a `read_exact` for bytes that never arrive, wedging
    // the bridge task. See `MAX_FRAME_LEN`.
    if total_len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame total_len {total_len} exceeds MAX_FRAME_LEN {MAX_FRAME_LEN}"),
        ));
    }

    total_len
        .checked_sub(8)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame total_len underflow"))
}

/// The three constructor inputs that differ between the production and test
/// `IoBridge` literals. Deliberately has no `Default`: each caller spells all
/// three out. See [`IoBridge::base`].
struct BaseDiffs {
    handle: Option<GhostbridgeHandle>,
    local_addr: SocketAddr,
    frame_backend: Option<Box<dyn FrameBackend>>,
}

impl IoBridge {
    /// The one place every `IoBridge` field gets its initial value.
    ///
    /// Production (`new`) and the test/harness constructor
    /// (`new_with_lib_config_for_test`) build from one literal: two copies could
    /// silently differ, a field added to one being missing or different in the
    /// other. Exactly three values legitimately
    /// differ between them and they are passed in explicitly via
    /// [`BaseDiffs`]: the tsnet handle, the bound address, and the GPU frame
    /// processor. Everything else is identical by construction.
    fn base(
        stream: BridgeStream,
        mut server: QuicServer,
        lib_config: crate::config::LibConfig,
        diffs: BaseDiffs,
    ) -> Self {
        let settings = lib_config.transport.model;
        let (model, bwe) = Self::model_controller_parts(&mut server, settings);
        Self::base_with(stream, server, lib_config, diffs, model, bwe)
    }

    /// The model controller: quinn's window becomes `W(R_w)`,
    /// the estimator is fed no capacity hint, and
    /// admission paces to `R`. Installs the controller on `server`, which must
    /// not have a connection yet: a connection keeps the controller it was
    /// built with.
    fn model_controller_parts(
        server: &mut QuicServer,
        settings: crate::config::ModelSettings,
    ) -> (model_glue::ModelGlue, crate::transport::bwe::BweWrapper) {
        // The window opens at the start rate; the estimator moves it.
        let cell = crate::transport::model_controller::ModelCell::new(
            crate::transport::bwe::BweWrapper::INITIAL_BPS / 8,
            settings.gain,
        );
        server.use_model_controller(cell.clone());
        let bwe = crate::transport::bwe::BweWrapper::new(
            crate::transport::bwe::BweWrapper::INITIAL_BPS,
            now_std(),
        );
        (model_glue::ModelGlue::new(cell, settings), bwe)
    }

    /// Replace the model controller and its estimator with ones built from
    /// `settings`. Before the first connection only.
    #[cfg(any(test, feature = "browserless-harness"))]
    fn install_model_controller(&mut self, settings: crate::config::ModelSettings) {
        let (model, bwe) = Self::model_controller_parts(&mut self.server, settings);
        self.rate.model = model;
        self.rate.bwe = bwe;
    }

    fn base_with(
        stream: BridgeStream,
        server: QuicServer,
        lib_config: crate::config::LibConfig,
        diffs: BaseDiffs,
        model: model_glue::ModelGlue,
        bwe: crate::transport::bwe::BweWrapper,
    ) -> Self {
        let (peer_lookup_tx, peer_lookup_rx) = mpsc::unbounded_channel();
        let h264_fps = lib_config.transport.h264_fps();
        let (h264_backend, openh264_lib) = (
            lib_config.transport.h264_backend,
            lib_config
                .transport
                .openh264_lib
                .as_deref()
                .map(Arc::<std::path::Path>::from),
        );
        Self {
            _handle: diffs.handle,
            stream,
            server,
            local_addr: diffs.local_addr,
            inbound_diag: InboundDiag {
                decode_errors_out_of_grid: 0,
                decode_errors_received: 0,
                unknown_input_subkinds: 0,
                unknown_feedback_types: 0,
                feedback_stream_failed: 0,
                unknown_stream_kinds: 0,
                nack_entries_out_of_grid: 0,
                feedback_malformed: 0,
                decode_error_warned_at: None,
                input_subkind_warned_at: None,
                feedback_type_warned_at: None,
                ack_decode_warns: Default::default(),
                status_malformed_warns: Default::default(),
                no_decoder_warns: Default::default(),
                unknown_stream_kind_warns: Default::default(),
            },
            loop_state: LoopState {
                header: [0u8; 8],
                diag_iters: 0,
                diag_timeout_arm: 0,
                diag_frame_arm: 0,
                diag_inbound_arm: 0,
                diag_last_heartbeat: now_std(),
                inbound_streak: 0,
            },
            snapshot_tx: watch::channel(BridgeSnapshot::initial(now_std())).0,
            trace_snapshot_tx: watch::channel(TraceSnapshot::default()).0,
            trace: TraceService::new(),
            hooks: harness::HarnessHooks {
                inject_rx: Default::default(),
                held: Default::default(),
                #[cfg(any(test, feature = "test-loss-injection"))]
                loss: harness::LossHooks {
                    outbound_loss: lib_config.transport.outbound_loss,
                    inbound_loss: lib_config.transport.inbound_loss,
                    ack_blackout: None,
                    acks_blacked_out: 0,
                    frame_ack_loss: None,
                    frame_acks_dropped: 0,
                    ignore_tile_nacks: false,
                    outbound_bandwidth_cap: lib_config.transport.outbound_bandwidth_cap_bps.map(
                        |bps| crate::transport::bandwidth_cap::BandwidthCap::new(bps, now_std()),
                    ),
                    test_force_bytes_per_us: lib_config.transport.test_force_bytes_per_us,
                    oob_inject_at: lib_config.transport.oob_inject_at,
                    skip_palette_session_reset: lib_config.transport.skip_palette_session_reset,
                    drop_plan: None,
                },
                #[cfg(any(test, feature = "browserless-harness"))]
                inbound_read_log: None,
                #[cfg(any(test, feature = "browserless-harness"))]
                hold_log: None,
                #[cfg(any(test, feature = "browserless-harness"))]
                arm_picked: false,
                #[cfg(any(test, feature = "browserless-harness"))]
                inline_peer_lookups: false,
                #[cfg(test)]
                test: harness::TestHooks {
                    sent_log_for_test: Vec::new(),
                    sent_ids_for_test: Vec::new(),
                    forced_fifo_depth_for_test: None,
                    forced_datagram_limit_for_test: None,
                    forced_raw_datagram_size_for_test: None,
                    loop_arm_trace: Vec::new(),
                    stats_capture_for_test: None,
                    test_commit_dg_size: None,
                    sent_frames_for_test: Vec::new(),
                    sent_bundle_records_for_test: Vec::new(),
                    test_wire: None,
                },
            },
            frame_rx: None,
            mode: Mode {
                classifier: crate::tile::Classifier::new(lib_config.classifier),
                frame_mode: crate::tile::FrameMode::TileCodec,
                adaptation_context: crate::tile::classifier::AdaptationContext::default(),
                suspension: Default::default(),
                exit_repaint: exit_repaint::ExitRepaint::new(),
            },
            epoch: now_std(),
            rate: RateCtl {
                bwe_epoch: now_std(),
                tick_budget_floor_bytes: None,
                admission: crate::transport::admission::AdmissionBucket::new(),
                gate: None,
                admission_wake: None,
                model,
                last_admission_term: crate::transport::instruments::BudgetTerm::Floor,
                bwe_samples_buffer: Vec::with_capacity(BWE_SAMPLES_BUFFER_CAPACITY),
                bwe_samples_at_session_reset: 0,
                bwe,
                active_probe: None,
                probes_completed: 0,
                probes_abandoned: 0,
                bwe_log_last_at: None,
            },
            tile: TileTx {
                metrics_tracker: crate::tile::MetricsTracker::new(0, 0),
                scheduler: crate::transport::scheduler::Scheduler::new(0, 0),
                stuck_sweep_counter: 0,
                palette_table: crate::encoder::pal_rle::PaletteTable::new(),
                fragment_coverage: crate::transport::fragment_coverage::FragmentCoverageMap::new(
                    crate::transport::fragment_coverage::FRAGMENT_COVERAGE_CAPACITY,
                ),
                last_drain_frame_context: None,
            },
            wire: Wire {
                last_max_datagram_size: None,
                recent_bundles: Default::default(),
                packer: {
                    let mut p = crate::transport::fec_tx::packer::Packer::default();
                    p.set_blocks(None);
                    p
                },
                emitted_meta: HashMap::new(),
                pending_bundles: Default::default(),
                last_enqueued_was_short: false,
                datagram_send_errs: 0,
                last_refused_bundle: None,
                datagram_send_err_first_logged: false,
                reliable_emitter:
                    crate::transport::reliable_emitter::ReliableTileEmitter::with_config(
                        now_std(),
                        lib_config.transport.emitter,
                        &lib_config.diagnostics_config,
                    ),
            },
            stats: StatsService::new(),
            frame_path: FramePath {
                capture_started_us: 0,
                frame_seq: 0,
                dirty_tracker: DirtyTracker::new(0, 0),
                force_dirty_frames: 0,
                gpu_cushion_left: 0,
                repaint_mark_left: 0,
                frame_repaint: false,
                emitting_repaint: false,
                gpu_analyse_failures: 0,
                frames_refused_grid: 0,
                unchanged_ticks: 0,
                unchanged_ticks_refused: 0,
                unchanged_ticks_no_screen: 0,
                screen_kept: false,
                screen_held_frames: 0,
                screen_releases: 0,
                last_refused_grid: None,
                grid_refusal_warned_at: None,
                cdf53_escalation_candidates_this_frame: Vec::new(),
                cdf53_stranded_candidates_this_frame: Vec::new(),
                frame_pipeline: diffs.frame_backend.map(FramePipeline::new),
                in_flight: None,
                pending_controls: Vec::new(),
                precomputed_fallback: HashMap::new(),
                solid_colors: HashMap::new(),
                deferred_decode_errors: std::collections::BTreeSet::new(),
            },
            fatal: None,
            h264: H264Tx {
                fps: h264_fps,
                backend: h264_backend,
                openh264_lib,
                vaapi_device: lib_config.transport.vaapi_device.clone(),
                ..H264Tx::default()
            },
            fec: FecTx {
                fec_mode: crate::config::FecMode::Adaptive,
                fec_live: None,
                fec_in: Default::default(),
                block_table: crate::transport::fec_tx::block_table::BlockTable::new(now_std()),
                fec_adapt: Some(crate::transport::fec_tx::adapt::FecAdapt::new()),
                pending_repairs: Default::default(),
                block_tx: Default::default(),
                offered_wire_bytes: 0.0,
            },
            sessions: Sessions {
                wt_sessions: HashMap::new(),
                last_hello_from: None,
                close_deadlines: HashMap::new(),
                non_live_feedback_drops: 0,
                takeover_refusal_warns: Default::default(),
                client_warns: Default::default(),
                non_live_datagram_drops: 0,
                has_seen_prior_session: false,
                session_started_at: None,
                last_disconnect_at: None,
                last_takeover_at: None,
                #[cfg(any(test, feature = "test-loss-injection"))]
                session_starts: if lib_config.transport.session_start_bucket_empty {
                    session::StartBucket::empty()
                } else {
                    session::StartBucket::default()
                },
                #[cfg(not(any(test, feature = "test-loss-injection")))]
                session_starts: session::StartBucket::default(),
                session_start_refusals: 0,
                session_start_refusal_warned_at: None,
                client_caps: crate::transport::client_caps::ClientCapabilities::default(),
                session_epoch: 0,
                unroutable_inbound_datagrams: 0,
                last_emitted_dimensions: None,
                dimensions_retransmits_left: 0,
                connected_session_count: watch::Sender::new(0),
                was_idle: true,
                feedback_recv_bufs: HashMap::new(),
                status_streams: HashMap::new(),
            },
            host: HostIo {
                input_injector: None,
                held_input: crate::transport::input_inject::HeldInput::default(),
                input_echo: input_echo::InputEcho::default(),
                display_controller: None,
                feedback: None,
                display_scale_milli: DEFAULT_SCALE_MILLI,
                pending_display_mode: None,
            },
            telemetry: Telemetry {
                transport_probe: TransportProbe::default(),
                instr: Default::default(),
                cumulative_datagrams_emitted: CumulativeEmitCounters::default(),
                last_cumulative_emit_log_frame: 0,
                color_histogram_accumulator: UniqueColorHistogram::default(),
                bump_count_accumulator: BumpCountAccumulator::default(),
                bytes_emitted_critical: 0,
                bytes_emitted_refinement: 0,
                bytes_emitted_h264: 0,
                critical_latency_stats: TierLatencyStats::default(),
                refinement_latency_stats: TierLatencyStats::default(),
                queued_critical_latency_stats: TierLatencyStats::default(),
                queued_refinement_latency_stats: TierLatencyStats::default(),
                ack_latency_tracker: crate::transport::ack_latency::AckLatencyTracker::new(),
                bytes_emitted_snapshot: (0, 0, 0),
            },
            loss: LossPath {
                departures: Default::default(),
                departures_handle: None,
                black_holes_seen: 0,
                discarded_unstamped: Vec::new(),
                queue_loss: Default::default(),
                loss_confirm: Default::default(),
                pending_losses: Vec::new(),
                late_acked: std::collections::HashSet::new(),
                pending_losses_retracted: 0,
                transmission_ledger:
                    crate::transport::transmission_ledger::TransmissionLedger::with_rto_probe(
                        TRANSMISSION_LEDGER_CAPACITY,
                        lib_config.diagnostics_config.rto_probe,
                    ),
                delivery_sampler: crate::transport::delivery_sampler::DeliverySampler::new(
                    now_std(),
                ),
                loss_window: crate::transport::loss_window::LossWindow::new(),
            },
            diagnostics_config: lib_config.diagnostics_config,
            diagnostics: lib_config.diagnostics,
            access: Access {
                rechecker: SessionRechecker::new(lib_config.access.recheck_interval),
                peer_lookup_tx,
                peer_lookup_rx,
                peer_access: None,
                origin_policy: Arc::new(Default::default()),
                owner_admitted: HashMap::new(),
            },
        }
    }

    /// Create a new `IoBridge` by connecting to ghostbridge and opening a UDP
    /// listener on `listen_addr` (e.g. `":443"`).
    ///
    /// `lib_config` supplies every `GHOSTFRAME_*`-derived setting the bridge
    /// needs (transport fault-injection/pacing/FEC knobs, diagnostics
    /// toggles); the caller is expected to build it once via
    /// `crate::config::LibConfig::from_env()` at the executable boundary.
    /// Taken by value (not `&LibConfig`) because `TransportConfig` carries
    /// `LossInjector`s that must never be cloned — see `TransportConfig`'s
    /// doc comment.
    pub async fn new(
        ghostbridge_config: &GhostbridgeConfig,
        listen_addr: &str,
        lib_config: crate::config::LibConfig,
    ) -> Result<Self, BridgeError> {
        // First, before the tailnet join: a host with no usable GPU must not
        // register a node, log "ready", and then exit.
        let frame_backend = Some(require_gpu_backend(GpuFrameProcessor::with_cdf53_rle(
            crate::capture::gpu_pipeline::MAX_FRAME_TILES,
            lib_config.transport.cdf53_rle,
        ))?);
        tracing::info!("GPU frame processor initialized (Vulkan compute)");
        let handle = GhostbridgeHandle::connect(ghostbridge_config)?;
        handle.up()?;
        let ips = handle.get_ips()?;
        tracing::info!(?ips, "ghostbridge node joined tailnet");

        // Who may connect. Fail closed: a node that cannot say who owns it
        // refuses to start rather than guessing.
        let self_identity = handle.self_identity().map_err(BridgeError::Identity)?;
        let policy = Arc::new(AccessPolicy::new(&self_identity, &lib_config.access));
        policy.log_startup(&self_identity, &lib_config.access);
        let denials = Arc::new(DenialLog::new());

        // tsnet.ListenPacket rejects a bare ":port" address with "address
        // must be a valid IP". Bind instead to our first IPv4 tailnet IP on
        // the caller-supplied port.
        let port = parse_listen_port(listen_addr)?;
        let bind_ip = ips
            .iter()
            .find(|ip| ip.is_ipv4())
            .or_else(|| ips.first())
            .copied()
            .ok_or(BridgeError::NoTailnetIp)?;
        let bind = format!("{bind_ip}:{port}");
        tracing::info!(%bind, "binding UDP listener on tailnet IP");

        let udp = handle.listen_udp(&bind)?;
        let raw_fd = udp.into_raw_fd();

        // Wrap the non-blocking ghostbridge fd as a tokio UnixStream.
        // SAFETY: `raw_fd` comes from `UdpPacketConn::into_raw_fd`, which
        // consumed the wrapper's own `UnixStream` without closing it: the fd is
        // open, it is a socketpair end of exactly this type, and nothing else
        // owns or closes it, so `std_stream` becomes its only owner.
        let std_stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(raw_fd) };
        std_stream.set_nonblocking(true)?;
        let stream = TokioUnixStream::from_std(std_stream)?;

        let mut server = QuicServer::new()?;
        server.set_peer_gate(PeerGate::new(
            policy.clone(),
            Arc::new(TsnetWhoIs(handle.whois_client())),
            denials.clone(),
        ));
        tracing::info!(cert_sha256 = %server.cert_info().sha256_hex, "QUIC server ready");

        // local_addr is the tailnet-rooted socket we bound; quinn-proto uses
        // its IP as the `local_ip` hint for inbound packets.
        let local_addr = SocketAddr::new(bind_ip, port);

        // Warm rayon's global thread pool so the first PalRLE-heavy frame
        // doesn't pay thread-spin-up latency on the hot path.
        IntoParallelIterator::into_par_iter(0..1u32).for_each(|_| {});

        let (origins, rejected) = crate::transport::origin::OriginPolicy::new(
            &self_identity.node_name,
            &lib_config.access.web_origins,
        );
        if !rejected.is_empty() {
            tracing::warn!(
                ?rejected,
                "GHOSTFRAME_WEB_ORIGINS: ignoring malformed entries"
            );
        }
        tracing::info!(
            allowed = ?origins.describe(),
            "WebTransport CONNECT admits these browser origins (and none-sending native clients)"
        );
        let mut bridge = Self::base(
            bridge_stream(stream),
            server,
            lib_config,
            BaseDiffs {
                handle: Some(handle),
                local_addr,
                frame_backend,
            },
        );
        bridge.access.peer_access = Some((policy, denials));

        bridge.access.origin_policy = Arc::new(origins);
        Ok(bridge)
    }

    /// Create a new `IoBridge` wired to an inbound frame channel.
    ///
    /// Equivalent to [`Self::new`] but attaches `frame_rx` so that captured frames
    /// are fragmented and sent as WebTransport datagrams to all connected peers.
    pub async fn new_with_frames(
        ghostbridge_config: &GhostbridgeConfig,
        listen_addr: &str,
        frame_rx: mpsc::Receiver<FrameSubmission>,
        lib_config: crate::config::LibConfig,
    ) -> Result<Self, BridgeError> {
        let mut bridge = Self::new(ghostbridge_config, listen_addr, lib_config).await?;
        bridge.frame_rx = Some(frame_rx);
        Ok(bridge)
    }

    /// Return the SHA-256 hex fingerprint of the server's self-signed cert.
    pub fn cert_hash_sha256(&self) -> &str {
        &self.server.cert_info().sha256_hex
    }

    /// The live certificate rotation state, for publishing the hash list.
    pub fn cert_schedule(&self) -> Arc<crate::transport::quic::CertSchedule> {
        self.server.cert_info().schedule.clone()
    }

    /// Hand out a receiver on the connected-session counter so the capture
    /// loop (running on a different task) can skip the GetImage/DRM scrape when
    /// no consumer is attached, and park until one attaches. Updated by
    /// `compute_max_datagram_size` and the run loop. See the struct field doc
    /// for why this is a channel and not an atomic.
    pub fn connected_session_count_handle(&self) -> watch::Receiver<usize> {
        self.sessions.connected_session_count.subscribe()
    }

    /// Borrow the GhostbridgeHandle for callers that need to issue out-of-band
    /// FFI calls (e.g., starting the embedded web server on tsnet :80 + :443
    /// after the QUIC cert hash is known). Returns `None` when the IoBridge
    /// was constructed via the test-only path that has no real ghostbridge
    /// connection.
    pub fn ghostbridge(&self) -> Option<&GhostbridgeHandle> {
        self._handle.as_ref()
    }

    /// The access policy and denial log the QUIC listener enforces, for the
    /// web server to enforce too. `None` on the test-only constructors,
    /// which have no web server.
    pub fn peer_access(&self) -> Option<(Arc<AccessPolicy>, Arc<DenialLog>)> {
        self.access.peer_access.clone()
    }

    /// Start a background lookup for every peer the QUIC gate is holding a
    /// connection for. Each result comes back on `peer_lookup_rx`.
    fn spawn_peer_lookups(&mut self) {
        for (ip, stamp, source) in self.server.take_peer_lookups() {
            let tx = self.access.peer_lookup_tx.clone();
            // A stepped bridge cannot wait on a spawned task and a blocking
            // thread: when the answer lands would depend on the OS scheduler.
            // The test sources answer from memory, so ask in place; the
            // answer still comes back through the same channel and arm.
            #[cfg(any(test, feature = "browserless-harness"))]
            if self.hooks.inline_peer_lookups {
                let _ = tx.send((ip, stamp, source.lookup(ip)));
                continue;
            }
            tokio::spawn(async move {
                let lookup = tokio::time::timeout(
                    PEER_LOOKUP_TIMEOUT,
                    tokio::task::spawn_blocking(move || source.lookup(ip)),
                )
                .await;
                let lookup = match lookup {
                    Ok(Ok(found)) => found,
                    Ok(Err(_join)) => Err(WhoIsError::Failed("lookup task failed".into())),
                    Err(_elapsed) => Err(WhoIsError::Failed("lookup timed out".into())),
                };
                // The receiver lives as long as the bridge; if the bridge is
                // gone there is nobody left to admit.
                let _ = tx.send((ip, stamp, lookup));
            });
        }
    }

    /// Apply a finished lookup: admit or refuse the connections held for
    /// `ip`, and send whatever that produced.
    async fn apply_peer_lookup(
        &mut self,
        ip: std::net::IpAddr,
        stamp: u64,
        lookup: PeerLookup,
    ) -> io::Result<()> {
        let now = now_std();
        // A lookup that began before the latest re-check of this address may
        // hold a pre-revocation answer. The re-check queued a fresh lookup,
        // which resolves anything held; this one is dropped unseen.
        if self.server.peer_gate().is_stale(ip, stamp) {
            return Ok(());
        }
        // The same pure rule `resolve_peer` is about to apply (and cache),
        // read once more for the sessions already connected from `ip`: the
        // answer to a re-check arrives here, as does any new connection's.
        let decision = self.server.peer_gate().policy().decide(&lookup);
        // Keep the per-connection owner admission aligned with this decision
        // for every connection already admitted at `ip`; a listed user stays
        // connected but loses diagnostics/trace access, and a denial revokes.
        let owner = matches!(decision, Decision::Allow(AllowReason::Owner));
        let handles: Vec<ConnectionHandle> = self
            .server
            .connections
            .iter()
            .filter(|(_, c)| c.remote_address().ip() == ip)
            .map(|(h, _)| *h)
            .collect();
        for handle in handles {
            self.set_owner_admitted(handle, owner);
        }
        for (dst, bytes) in self.server.resolve_peer(ip, &lookup, now) {
            self.stream.write_all(&encode_frame(&bytes, &dst)).await?;
        }
        for handle in self.access.rechecker.apply(ip, &decision, now) {
            self.revoke_session(handle, now);
        }
        Ok(())
    }

    /// Maximum bytes for the WebTransport VarInt session-ID prefix.
    /// A quarter-stream-id up to 63 encodes in 1 byte; we budget 2 for safety.
    const WT_VARINT_OVERHEAD: usize = 2;

    /// Parse a concatenated feedback-stream byte buffer (the stream-kind byte
    /// already consumed by the WebTransport layer), dispatching by
    /// message-type byte. See [`CLIENT_STREAM_TYPES`]:
    /// - `0x01` HELLO, `0x02` DECODE_ERROR, `0x03` INPUT, `0x04` DISPLAY_INFO,
    ///   `0x05` DISPLAY_MODE, `0x06` RESET_REQUEST, `0x07` STATS_SUBSCRIBE,
    ///   `0x08` TRACE_SUBSCRIBE.
    ///
    /// Every message is `[type][len u16 LE][body]`. An unknown type, an INPUT
    /// with an unknown sub-kind and a body that does not decode are skipped by
    /// `len` and counted; only a `len` over the cap fails the stream, and the
    /// rest of its bytes are dropped.
    ///
    /// [`CLIENT_STREAM_TYPES`]: ghostframe_protocol::feedback_stream::CLIENT_STREAM_TYPES
    #[cfg(test)]
    pub(crate) fn dispatch_feedback_bytes(&mut self, from: ConnectionHandle, data: &[u8]) {
        self.dispatch_feedback_stream_bytes(from, None, data);
    }

    /// Dispatch bytes from one known feedback stream. The reader is keyed by
    /// connection and stream so a retired stream's partial prefix can never
    /// be completed by, or corrupt, a replacement stream's messages. `None`
    /// is the stream-less test seam above.
    pub(crate) fn dispatch_feedback_stream_bytes(
        &mut self,
        from: ConnectionHandle,
        stream: Option<quinn_proto::StreamId>,
        data: &[u8],
    ) {
        use crate::transport::client_caps::HELLO_MSG_TYPE;
        use crate::transport::input_inject::apply_input;
        use ghostframe_protocol::feedback_stream::{FeedbackMsg, Next, STATS_SUBSCRIBE_MSG_TYPE};

        // Append the new chunk to this stream's reader. QUIC stream reads can
        // split a single client-side write across multiple deliveries, so the
        // reader keeps any leftover tail from the previous call.
        let key = (from, stream);
        let mut reader = self
            .sessions
            .feedback_recv_bufs
            .remove(&key)
            .unwrap_or_default();
        reader.push(data);

        while let Some(msg_type) = reader.peek_type() {
            // Authorisation, re-evaluated per message: HELLO is the only
            // message a connection may send before it is the live session,
            // and a HELLO earlier in this same buffer can make it live for
            // what follows. Nothing else executes for a non-live sender.
            if msg_type != HELLO_MSG_TYPE && !self.is_live(from) {
                self.sessions.non_live_feedback_drops =
                    self.sessions.non_live_feedback_drops.saturating_add(1);
                if self.sessions.non_live_feedback_drops == 1
                    || self.sessions.non_live_feedback_drops.is_multiple_of(64)
                {
                    tracing::warn!(
                        ?from,
                        msg_type,
                        total = self.sessions.non_live_feedback_drops,
                        "feedback-stream bytes from a session that has not sent HELLO; \
                         discarded (rate-limited)"
                    );
                }
                reader.discard();
                break;
            }
            match reader.next() {
                Next::NeedMore => break,
                Next::Failed(e) => {
                    self.inbound_diag.feedback_stream_failed =
                        self.inbound_diag.feedback_stream_failed.saturating_add(1);
                    let total = self.inbound_diag.feedback_stream_failed;
                    if Self::warn_due(total, &mut self.inbound_diag.feedback_type_warned_at) {
                        tracing::warn!(
                            error = %e,
                            total,
                            "feedback-stream framing violation; dropping the rest of the stream"
                        );
                    }
                    break;
                }
                Next::Msg(FeedbackMsg::UnknownInputSubKind(sub_kind)) => {
                    self.note_unknown_input_subkind(sub_kind);
                }
                Next::Msg(FeedbackMsg::Unknown(unknown)) => {
                    self.inbound_diag.unknown_feedback_types =
                        self.inbound_diag.unknown_feedback_types.saturating_add(1);
                    let total = self.inbound_diag.unknown_feedback_types;
                    if Self::warn_due(total, &mut self.inbound_diag.feedback_type_warned_at) {
                        tracing::warn!(
                            msg_type = unknown,
                            total,
                            "unknown feedback-stream message type; skipped by its length"
                        );
                    } else {
                        tracing::debug!(
                            msg_type = unknown,
                            total,
                            "unknown feedback-stream message type; skipped by its length"
                        );
                    }
                }
                Next::Msg(FeedbackMsg::Malformed(ty)) => {
                    // A known type whose body did not decode. The message is
                    // skipped by `len` and the next one still parses.
                    self.inbound_diag.feedback_malformed =
                        self.inbound_diag.feedback_malformed.saturating_add(1);
                    if ty == STATS_SUBSCRIBE_MSG_TYPE {
                        self.stats.note_malformed_stats_subscribe(from);
                    } else {
                        tracing::debug!(msg_type = ty, "malformed feedback-stream body; skipped");
                    }
                }
                Next::Msg(FeedbackMsg::Hello(msg)) => self.apply_hello(from, msg),
                Next::Msg(FeedbackMsg::DecodeError(msg)) => self.handle_decode_error(msg),
                Next::Msg(FeedbackMsg::ResetRequest(msg)) => {
                    self.handle_reset_request(msg, now_std());
                }
                Next::Msg(FeedbackMsg::DisplayInfo(msg)) => {
                    // `mm_width`/`mm_height` are advisory-only: logging them here is the ONLY thing
                    // permitted to read them -- no decision below this
                    // line may branch on them. `scale_milli` is the
                    // authoritative DPI signal and is the only field
                    // carried into `display_scale_milli`.
                    tracing::debug!(
                        max_width = msg.max_width,
                        max_height = msg.max_height,
                        scale_milli = msg.scale_milli,
                        mm_width = msg.mm_width,
                        mm_height = msg.mm_height,
                        "display info"
                    );
                    self.host.display_scale_milli = msg.scale_milli;
                }
                Next::Msg(FeedbackMsg::DisplayMode(msg)) => {
                    // Store the request as the client sent it; the clamp
                    // against the controller's ceiling happens once, when
                    // the debounce fires (`on_timeout`). `ceiling()` is a
                    // synchronous X round trip, and a resize drag sends a
                    // message per pixel row. A controller-less bridge (X
                    // backend not wired in yet) has no ceiling
                    // to clamp against, so the request is dropped rather
                    // than guessed at.
                    if self.host.display_controller.is_some() {
                        let now_us = now_std().duration_since(self.epoch).as_micros() as u64;
                        tracing::debug!(
                            requested_w = msg.width,
                            requested_h = msg.height,
                            "display mode requested; debounced"
                        );
                        self.host.pending_display_mode = Some(PendingDisplayMode {
                            width: msg.width,
                            height: msg.height,
                            deadline_us: now_us + DISPLAY_MODE_DEBOUNCE_US,
                        });
                    }
                }
                Next::Msg(FeedbackMsg::StatsSubscribe(msg)) => {
                    self.apply_stats_subscribe(from, stream, msg.on);
                }
                Next::Msg(FeedbackMsg::TraceSubscribe(msg)) => {
                    self.apply_trace_subscribe(from, stream, msg.on);
                }
                Next::Msg(FeedbackMsg::Input(msg)) => {
                    let injected = self.host.input_injector.is_some();
                    // Input handling cost is collected only while diagnostics
                    // capture is active (`Lap::new(false)` is a no-op with no
                    // clock read); the trace gate is the atomic hint.
                    let trace_input = self.trace_active_fast();
                    let mut input_lap = frame::Lap::new(trace_input);
                    // `trace`, not `debug`: `?msg` carries the key codes, and at
                    // the default `ghostframe=debug` filter a debug line would
                    // write every keystroke into the journal. The input e2e
                    // reads this line from a trace-level container log.
                    tracing::trace!(?msg, injected, "input event dispatched");
                    if let Some(injector) = self.host.input_injector.as_ref() {
                        apply_input(injector.as_ref(), &msg.event, msg.client_time_us);
                        self.host.held_input.note(&msg.event);
                        let injected_us = crate::narrow::us(now_std().duration_since(self.epoch));
                        self.host
                            .input_echo
                            .set_embedder_names(injector.names_inputs());
                        let input_us =
                            trace_input.then(|| u32::try_from(input_lap.lap()).unwrap_or(u32::MAX));
                        self.host
                            .input_echo
                            .on_injected(msg.client_time_us, injected_us, input_us);
                    }
                }
            }
        }

        // Retain any unconsumed tail for next call (partial-message case). A
        // failed reader is kept too: it reads nothing more, so a later push
        // cannot restart a parse in the middle of a message.
        if reader.pending_len() > 0 || reader.is_failed() {
            self.sessions.feedback_recv_bufs.insert(key, reader);
        }
    }

    /// Fire any due timers driven by `now_us` (microseconds since
    /// `IoBridge::epoch` -- the same clock `dispatch_feedback_bytes` stamps
    /// `PendingDisplayMode::deadline_us` from, i.e. the same
    /// `now_std().duration_since(self.epoch)`
    /// pattern, so callers never need a second clock to drive this).
    ///
    /// Currently the only timer is the `DisplayMode` debounce: once
    /// `now_us` reaches the stored deadline, applies the pending mode via
    /// `display_controller.set_output` and clears it, so a resize drag's
    /// continuous stream of requests collapses into the one size the user
    /// actually settled on.
    /// When the event loop must next wake: the earlier of QUIC's own
    /// deadline and any pending `DisplayMode` debounce.
    ///
    /// **The display half is load-bearing, not belt-and-braces.** The loop
    /// must not wait on `server.next_timeout()` alone: that is `None` when
    /// no connection has a deadline pending. On a static desktop that is the
    /// normal state: no damage means no captured frames, an idle client
    /// sends nothing, and the loop blocks. A `DisplayMode` stored just
    /// before that happens would sit with its 250 ms deadline unexamined for
    /// as long as the session stayed quiet.
    ///
    /// The failure this guards against is the server logging
    /// "display mode requested; debounced", then going completely silent for
    /// the rest of a test while the resize never arrives. Every
    /// unit test passed throughout, because they call `on_timeout` directly
    /// and so never exercise the wakeup.
    fn next_wake_deadline(&mut self) -> Option<std::time::Instant> {
        let quic = self.server.next_timeout();
        let display = self
            .host
            .pending_display_mode
            .as_ref()
            .map(|p| self.epoch + std::time::Duration::from_micros(p.deadline_us));
        let close = self.sessions.close_deadlines.values().map(|d| d.at).min();
        let recheck = self.access.rechecker.next_due();
        let admission = self.rate.admission_wake;
        // The probe timeout is a real deadline: with a static screen after a
        // lost final pass there is no frame and no heartbeat to run it, and the
        // loop would sleep through it.
        let pto = self.wire.reliable_emitter.pto_deadline();
        // And for the time rule of loss detection: a hole with too few
        // departures behind it for the packet rule is declared when it is 9/8
        // of a round trip old, not at the probe timeout.
        let loss_time = self.loss.transmission_ledger.next_loss_time(
            crate::transport::loss_path::time_threshold(&self.wire.reliable_emitter.rtt),
        );
        // And for a pass a verdict declined to resend, which has its own
        // backed-off deadline.
        let deferred = self.wire.reliable_emitter.next_deferred_due();
        let stats = self.stats.stats_next_due();
        // The T close of the open FEC block (none with FEC off).
        let block_t = self.block_t_deadline();
        // And for a block's `T_lr` repair, deadline release and alarms.
        let block_release = self.fec.block_release_deadline();
        [
            quic,
            display,
            close,
            recheck,
            admission,
            pto,
            loss_time,
            deferred,
            stats,
            block_t,
            block_release,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// React to a client-reported decode error. Most error codes are
    /// log-only; code 3 (ERR_THIN_UNCACHED_PALETTE) triggers
    /// `force_rebundle` so the next emission for that palette includes
    /// the palette block again. Code 5 (ERR_INDEX_OOB) does the same and also
    /// re-encodes the tile at once ([`Self::reencode_tile_fresh`]): the
    /// client's prevalidation drops a PalRle tile whose index is at or past
    /// its palette's count, which a correct server reaches when the client's
    /// palette shadow is stale (a bundled payload ACKed but never applied, a
    /// late thin tile after its slot was reused). The tile keeps its old
    /// pixels until it is sent again. The re-encode does not check that the
    /// tile is still a PalRle tile here: a rebundle for a tile whose state
    /// moved on is a no-op, but a dropped tile is not repaired by a later
    /// emission the client may also have refused, and the repaint is one
    /// baseline invalidation however many errors arrive in a frame.
    pub(crate) fn handle_decode_error(
        &mut self,
        msg: crate::transport::decode_error::DecodeErrorMsg,
    ) {
        use crate::transport::decode_error::DecodeErrorCode;

        // The bench and the e2e harness count this line (`decode_error_count`),
        // so every error logs it with this exact message: at warn on the
        // first and every 64th, at debug otherwise. They run at debug and
        // still see all of them; a stock deploy (`ghostframe=info`) gets 1
        // line in 64 from a client that floods.
        self.inbound_diag.decode_errors_received =
            self.inbound_diag.decode_errors_received.saturating_add(1);
        let total = self.inbound_diag.decode_errors_received;
        if Self::warn_due(total, &mut self.inbound_diag.decode_error_warned_at) {
            tracing::warn!(
                target: "ghostframe::bench",
                codec = msg.codec,
                tile_x = msg.tile_x,
                tile_y = msg.tile_y,
                error_code = msg.error_code,
                total,
                "client decode error"
            );
        } else {
            tracing::debug!(
                target: "ghostframe::bench",
                codec = msg.codec,
                tile_x = msg.tile_x,
                tile_y = msg.tile_y,
                error_code = msg.error_code,
                total,
                "client decode error"
            );
        }

        // The tile is a wire-supplied `u16` pair, not a grid coordinate. Check
        // it against the grid before anything indexes with it or defers it,
        // for every error code, so the count means one thing. The grid is
        // empty until the first analysed frame sizes it, so an early error
        // is dropped too. Clamping instead would act on a tile the client
        // did not name.
        let (cols, rows) = (
            self.tile.metrics_tracker.cols(),
            self.tile.metrics_tracker.rows(),
        );
        // The server's tile paths index with `u8`; a coordinate that does not
        // fit one is out of any grid it sizes.
        let (Ok(tile_x), Ok(tile_y)) = (u8::try_from(msg.tile_x), u8::try_from(msg.tile_y)) else {
            self.note_decode_error_out_of_grid(msg.tile_x, msg.tile_y);
            return;
        };
        if u32::from(tile_x) >= cols || u32::from(tile_y) >= rows {
            self.note_decode_error_out_of_grid(msg.tile_x, msg.tile_y);
            return;
        }

        let code = msg.code();
        if code == Some(DecodeErrorCode::IndexOob) {
            // The client dropped the tile, so it must be sent again. Nothing
            // here reads the tile's codec state, so it does not wait for a
            // commit: waiting would cancel the passes the commit has just
            // admitted for the tile, and the cancel is what keeps a stale
            // pass from being retransmitted after the fresh one.
            self.reencode_tile_fresh(tile_x, tile_y);
        }
        if code == Some(DecodeErrorCode::ThinUncachedPalette)
            || code == Some(DecodeErrorCode::IndexOob)
        {
            // While the frame carrying this tile is being finished its codec
            // state is tentative (the real palette id is assigned at commit),
            // so wait for the commit to rebundle.
            if self.tile_is_in_flight(tile_x, tile_y) {
                self.frame_path
                    .deferred_decode_errors
                    .insert((tile_x, tile_y));
                return;
            }
            self.recover_from_decode_error(tile_x, tile_y);
        }
    }

    /// Whether the `total`-th occurrence of a client-triggered line is warned
    /// about: the first, every 64th, and (so that sporadic ones on a daemon
    /// that has run for days stay visible) any that comes 10 s or more after
    /// the last warn. A flood is still about one warn in 64.
    fn warn_due(total: u64, warned_at: &mut Option<std::time::Instant>) -> bool {
        crate::transport::log_limit::warn_due(total, warned_at)
    }

    /// Count an INPUT message with a sub-kind this build does not know. Warn
    /// when `warn_due`, debug otherwise: a client sends these at wire speed.
    fn note_unknown_input_subkind(&mut self, sub_kind: u8) {
        self.inbound_diag.unknown_input_subkinds =
            self.inbound_diag.unknown_input_subkinds.saturating_add(1);
        let total = self.inbound_diag.unknown_input_subkinds;
        if Self::warn_due(total, &mut self.inbound_diag.input_subkind_warned_at) {
            tracing::warn!(
                sub_kind,
                total,
                "unknown INPUT sub-kind; skipped by its length"
            );
        } else {
            tracing::debug!(
                sub_kind,
                total,
                "unknown INPUT sub-kind; skipped by its length"
            );
        }
    }

    /// Count a client decode error for a tile outside the metrics grid. Debug
    /// log on the first and every 64th, like the other client-driven drops.
    fn note_decode_error_out_of_grid(&mut self, tile_x: u16, tile_y: u16) {
        self.inbound_diag.decode_errors_out_of_grid = self
            .inbound_diag
            .decode_errors_out_of_grid
            .saturating_add(1);
        if self.inbound_diag.decode_errors_out_of_grid == 1
            || self
                .inbound_diag
                .decode_errors_out_of_grid
                .is_multiple_of(64)
        {
            tracing::debug!(
                tile_x,
                tile_y,
                cols = self.tile.metrics_tracker.cols(),
                rows = self.tile.metrics_tracker.rows(),
                total = self.inbound_diag.decode_errors_out_of_grid,
                "client decode error names a tile outside the grid; dropped"
            );
        }
    }

    /// Handle a client reset request (feedback stream 0x09).
    ///
    /// On an acked-reference session every reason but `NoDecoder` starts a new
    /// plan epoch, which begins with an IDR, at most one per
    /// [`RESET_REQUEST_MIN_INTERVAL`]. Requests inside the window are dropped,
    /// not queued: the IDR already on its way answers them.
    pub(crate) fn handle_reset_request(
        &mut self,
        msg: ghostframe_protocol::feedback_stream::ResetRequest,
        now: std::time::Instant,
    ) {
        use ghostframe_protocol::feedback_stream::ResetReason;

        self.h264.reset_requests_received = self.h264.reset_requests_received.saturating_add(1);
        // No decoder: an IDR cannot help. H.264 is unavailable for the rest of
        // the session (the classifier falls back to the tile codec), whatever
        // the policy.
        if msg.reason == ResetReason::NoDecoder {
            crate::transport::log_limit::warn_limited!(
                self.inbound_diag.no_decoder_warns,
                frame_seq = msg.frame_seq,
                "client has no H.264 decoder; H.264 is off for this session"
            );
            self.mark_h264_unavailable();
            return;
        }
        // An acked-reference session serves the other reasons: each is a new
        // plan epoch, which begins with an IDR. The same rate limit applies.
        if self.h264_refs_live() {
            let limited = self
                .h264
                .last_reset_request_idr_at
                .is_some_and(|t| now.saturating_duration_since(t) < RESET_REQUEST_MIN_INTERVAL);
            if limited {
                self.h264.reset_requests_rate_limited =
                    self.h264.reset_requests_rate_limited.saturating_add(1);
                return;
            }
            self.h264.last_reset_request_idr_at = Some(now);
            self.h264.reset_requests_honoured = self.h264.reset_requests_honoured.saturating_add(1);
            self.note_h264_reset_honoured(now);
            tracing::info!(
                frame_seq = msg.frame_seq,
                reason = ?msg.reason,
                "client reset request; starting a new H.264 plan epoch (IDR)"
            );
            self.h264_refs_client_reset(msg.reason);
            return;
        }
        // Nothing to restart: there is no acked-reference session to give a
        // new plan epoch (a client without the v2 feedback is not served
        // H.264 at all).
        tracing::debug!(
            reason = ?msg.reason,
            frame_seq = msg.frame_seq,
            "reset request with no acked-reference session; ignored"
        );
    }

    /// Recover which palette_id was last emitted for the tile by consulting
    /// `metrics_tracker.codec_state`, and rebundle it.
    ///
    /// `handle_decode_error` has checked the tile against the grid. A deferred
    /// one is replayed when its frame ends, before another frame can resize
    /// the grid, so the check here cannot fail in production; it keeps the
    /// replay total if that ever changes. It is not counted: the client named
    /// a tile that was in the grid when it sent the error.
    fn recover_from_decode_error(&mut self, tile_x: u8, tile_y: u8) {
        use crate::tile::CodecState;
        let Some(m) = self
            .tile
            .metrics_tracker
            .try_get(u32::from(tile_x), u32::from(tile_y))
        else {
            return;
        };
        if let CodecState::PalRle { palette_id } = m.codec_state {
            self.tile.palette_table.force_rebundle(palette_id);
            tracing::info!(
                palette_id,
                "force_rebundle: next emission for palette will include bundled palette block"
            );
        }
    }

    /// Run the event loop until the ghostbridge fd is closed (EOF).
    ///
    /// Nothing but `turn` in a loop: production and the
    /// browserless harness, which calls `turn` itself once per step of
    /// virtual time, run the same body.
    pub async fn run(&mut self) -> Result<(), BridgeError> {
        let result = self.run_turns().await;
        // The loop is over, however it ended: no session-end hook will run
        // again, so release what the live session still holds down.
        self.release_held_input();
        result
    }

    async fn run_turns(&mut self) -> Result<(), BridgeError> {
        loop {
            if let TurnEnd::Eof = self.turn().await? {
                return Ok(());
            }
        }
    }

    /// Record that the turn's `select!` has picked an arm and the handler is
    /// running. Nothing in production.
    #[inline(always)]
    fn mark_arm_picked(&mut self) {
        #[cfg(any(test, feature = "browserless-harness"))]
        {
            self.hooks.arm_picked = true;
        }
    }

    /// One pass of the event loop: wait for the first of the sources below,
    /// handle it, then do the per-turn housekeeping.
    async fn turn(&mut self) -> Result<TurnEnd, BridgeError> {
        {
            #[cfg(any(test, feature = "browserless-harness"))]
            {
                self.hooks.arm_picked = false;
            }
            // Build a timer future that fires at the earliest QUIC timeout, or
            // a never-completing future if there are no active connections.
            let sleep_fut: Pin<Box<dyn Future<Output = ()> + Send>> =
                match self.next_wake_deadline() {
                    Some(deadline) => Box::pin(sleep_until(TokioInstant::from_std(deadline))),
                    None => Box::pin(pending::<()>()),
                };

            // After `INBOUND_STREAK_LIMIT` packets in a row the inbound arm
            // sits one round out, so a frame that has been waiting is taken.
            let frames_turn = self.loop_state.inbound_streak >= INBOUND_STREAK_LIMIT;

            tokio::select! {
                biased;

                // 1. Earliest QUIC timeout fired.
                _ = sleep_fut => {
                    self.loop_state.diag_timeout_arm += 1;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::Timeout);
                    let reaped = self.server.handle_timeout(now_std());
                    self.check_black_hole();
                    for handle in reaped {
                        self.on_connection_gone(handle, "reaped after drain");
                    }
                }

                // 1b. A peer identity lookup finished: admit or refuse the
                // connections held for it. Rare (once per new peer per
                // cache TTL) and cheap, so it is not part of the
                // inbound/frame fairness below.
                looked_up = self.access.peer_lookup_rx.recv() => {
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::PeerLookup);
                    if let Some((ip, stamp, lookup)) = looked_up {
                        self.apply_peer_lookup(ip, stamp, lookup).await?;
                    }
                }

                // 2. Inbound framed UDP packet from ghostbridge.
                //
                // Ahead of the frame arm, and it has to be. This `select!`
                // is biased, so whichever of the two is listed first wins
                // whenever both are ready -- and a frame is *always* ready
                // once processing one takes longer than the capture
                // interval. Listing frames first starves the loop. Measured on a
                // 1920x1080 screen re-encoding every tile each frame (550 ms
                // of work against a 200 ms capture interval): over 18 s the
                // loop took 34 frames and 8 inbound packets, the server read
                // no acknowledgement of any kind, quinn fell back to PTO
                // probes on an exponential timer, and about 35 packets
                // reached the client in half a minute. The session was up,
                // the capture was running, and nothing was being delivered.
                //
                // Reading the network is cheap and is what lets everything
                // already sent make progress; encoding another frame is
                // expensive and, with the network unread, produces work that
                // cannot leave. So the cheap thing that unblocks goes first.
                read_res = self.stream.read_exact(&mut self.loop_state.header), if !frames_turn => {
                    self.loop_state.diag_inbound_arm += 1;
                    self.loop_state.inbound_streak += 1;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::Inbound);
                    match read_res {
                        Ok(_) => {
                            let header = self.loop_state.header;
                            #[cfg(any(test, feature = "browserless-harness"))]
                            if let Some(log) = self.hooks.inbound_read_log.as_ref() {
                                log.lock()
                                    .expect("inbound_read_log mutex poisoned")
                                    .push(now_std());
                            }
                            if let Err(e) = self.process_inbound(&header).await {
                                tracing::warn!("inbound frame error: {e}");
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                            tracing::info!("ghostbridge fd closed — shutting down");
                            return Ok(TurnEnd::Eof);
                        }
                        Err(e) => return Err(e.into()),
                    }
                }

                // 3a. The frame worker finished a step of the frame in flight.
                // Ahead of the frame arm so the frame is committed before a
                // new one is taken (the frame arm is off while one is in
                // flight, so they never compete; the order is for the reader).
                result = async {
                    match (self.frame_path.frame_pipeline.as_mut(), self.frame_path.in_flight.is_some()) {
                        (Some(p), true) => p.rx.recv().await,
                        _ => pending().await,
                    }
                } => {
                    self.loop_state.inbound_streak = 0;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::FrameResult);
                    match result {
                        Some(msg) => self.on_frame_worker_message(msg),
                        None => {
                            let why = self
                                .frame_path.frame_pipeline
                                .as_ref()
                                .and_then(|p| p.failure())
                                .unwrap_or_else(|| "no panic recorded".into());
                            self.fatal = Some(BridgeError::FrameWorker(format!(
                                "the frame worker stopped: {why}"
                            )));
                        }
                    }
                }

                // 3. Frame submission from capture thread. Off while a frame
                // is in flight: capture backs up behind its bounded channel
                // exactly as it did when `process_frame` blocked the loop.
                frame = async {
                    match self.frame_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => pending().await,
                    }
                }, if self.frame_path.in_flight.is_none() => {
                    self.loop_state.diag_frame_arm += 1;
                    self.loop_state.inbound_streak = 0;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::Frame);
                    if let Some(frame) = frame {
                        self.process_frame(frame);
                    } else {
                        tracing::warn!("frame_rx closed; capture upstream dropped");
                    }
                }

                // 3b. Pre-encoded tile work injected by the browserless
                // harness, in place of capture + classification. In a daemon
                // build the receive is a future that never completes and the
                // handler has nothing to take (`harness.rs`): the branch needs
                // no `cfg`, and no injection type exists in the binary.
                //
                // A frame with a `cost` stands for a real frame's GPU and
                // encode work, which no longer runs on this loop: it is held
                // for the cost (3c) while the loop keeps serving the network.
                // One held at a time, so frames still apply in order.
                injected = harness::recv_injected(&mut self.hooks.inject_rx), if harness::injection_free(&self.hooks.held) => {
                    self.loop_state.inbound_streak = 0;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::Injected);
                    self.on_injected(injected);
                }

                // 3c. An injected frame's hold is over.
                _ = harness::held_deadline(&self.hooks.held) => {
                    self.loop_state.inbound_streak = 0;
                    self.mark_arm_picked();
                    #[cfg(test)]
                    self.hooks.test.loop_arm_trace.push(LoopArm::InjectedHeld);
                    self.on_held_over();
                }

                // 4. It was the frame arms' turn and neither had anything.
                // Always ready, and last, so it fires only then: without it
                // a round with inbound switched off and no frame pending
                // would wait on a frame that may not be coming.
                _ = std::future::ready(()), if frames_turn => {
                    self.mark_arm_picked();
                    self.loop_state.inbound_streak = 0;
                }
            }

            if let Some(e) = self.fatal.take() {
                return Err(e);
            }
            self.post_turn().await?;

            // [BRIDGE-DIAG] heartbeat every 2s of virtual time (tokio's
            // clock, which is the wall clock in production but follows
            // `tokio::time::pause()` under the browserless harness) so we
            // can tell from the log whether the loop is making progress
            // when the emit pipeline goes silent. Comparing via
            // `now_std().duration_since(..)` rather than `.elapsed()`
            // matters here: `Instant::elapsed()` always reads the real
            // wall clock internally, so under a paused runtime it would
            // never see the stamp catch up and this heartbeat would go
            // silent forever.
            self.loop_state.diag_iters += 1;
            if now_std().duration_since(self.loop_state.diag_last_heartbeat)
                >= std::time::Duration::from_secs(2)
            {
                tracing::trace!(
                    target: "ghostframe::io_bridge::diag",
                    iters = self.loop_state.diag_iters,
                    timeout = self.loop_state.diag_timeout_arm,
                    frame = self.loop_state.diag_frame_arm,
                    inbound = self.loop_state.diag_inbound_arm,
                    "[BRIDGE-HB] select-arm counts (since start)"
                );
                self.loop_state.diag_last_heartbeat = now_std();
            }
        }
        Ok(TurnEnd::Continue)
    }

    /// Housekeeping run once per `run` loop turn, after the `select!`.
    async fn post_turn(&mut self) -> io::Result<()> {
        // Arm/enforce close deadlines first, so a CONNECTION_CLOSE queued
        // here leaves in the drain_outbound just below.
        self.sweep_rechecks(now_std());
        // Lookups a re-check queued run on worker threads, like a new
        // connection's; started here because no inbound packet triggers them.
        self.spawn_peer_lookups();
        self.sweep_close_deadlines(now_std());

        // Always drain after either branch.
        //
        // Ordering is critical: drain_app_events may write new stream
        // data (e.g. HTTP/3 SETTINGS on Connected, or a 200 response
        // on CONNECT), so we must call drain_outbound *again* after
        // drain_app_events to flush any newly-queued transmits.
        // Without this second flush, the data sits in quinn-proto's
        // send buffer until the next loop iteration — which may never
        // come if the peer is waiting for that data (deadlock).
        self.drain_outbound().await?;
        self.server.drain_endpoint_events();
        self.drain_app_events();
        self.server.drain_endpoint_events();
        // The stats subscribe just dispatched (and the 1 Hz sample) leave in
        // the drain below, in this turn.
        self.service_stats(now_std());
        self.drain_outbound().await?;
        // Verdicts and the probe come before the admission pump below, not
        // after it: what they queue (a retransmission) is handed to quinn by
        // that pump, in this turn, rather than waiting for an unrelated wake.
        // Everything the emitter put on the wire becomes an outstanding
        // record first. `wire_seq` is allocated inside the emitter, so this
        // is the only place that knows which value each datagram carried.
        let ledger_now = now_std();
        self.record_emitted_transmissions(ledger_now);
        self.expire_transmissions(ledger_now);
        self.poll_pto(ledger_now);
        self.service_blocks(ledger_now);
        // quinn has just emptied what it could of its FIFO; feed it again
        // (and drain again) while the bucket and the gate allow, so it is not
        // left idle until the next turn.
        self.refill_after_drain().await?;

        // Sample QUIC path stats once per tick so the classifier's
        // bandwidth estimate stays current. No-op when no connections.
        self.sample_all_path_stats();

        // Open/close the probe cluster window. See
        // `poll_probe_window`'s doc comment for why this runs
        // unconditionally rather than only alongside the BWE drain
        // below.
        // Note for whoever reworks the turn clock: this and the `on_timeout`
        // read below each call `now_std()` themselves rather than sharing the
        // turn's one `now`, so within a turn they can disagree by the
        // microseconds between the reads. Harmless today; not a bug.
        self.poll_probe_window(now_std());

        // Fire the DisplayMode debounce timer, if one is pending.
        // Same epoch-relative clock the classifier's dwell timers use
        // (`self.epoch`; see `dispatch_feedback_bytes`'s DisplayMode
        // arm) -- not a second timing mechanism. Cheap no-op when
        // nothing is pending.
        let display_now_us = now_std().duration_since(self.epoch).as_micros() as u64;
        self.host.on_timeout(display_now_us);

        // Drain accumulated BWE samples (populated by the ACK-receive
        // path) into the estimator. Cheap on empty.
        self.retract_late_acked_losses();
        self.expire_unconfirmed_losses();
        // Reported only alongside an acknowledgement: goog_cc unwraps the
        // max receive time over a report's received packets, so a
        // loss-only report panics inside the library. A congested link can
        // spend whole ticks with nothing acknowledged, so they accumulate
        // here rather than being dropped.
        //
        // Bounded: if acknowledgements never resume the session is dead
        // and the backlog is worthless. Oldest go first — a stale loss
        // describes a send time the estimator has long since moved past.
        let overflow = self
            .loss
            .pending_losses
            .len()
            .saturating_sub(MAX_PENDING_LOSSES);
        if overflow > 0 {
            self.loss.pending_losses.drain(..overflow);
            self.telemetry.instr.losses_overflowed += overflow as u64;
        }
        if !self.rate.bwe_samples_buffer.is_empty() {
            use crate::transport::bwe::AckArrival;
            let mut records: Vec<AckArrival> =
                Vec::with_capacity(self.rate.bwe_samples_buffer.len());
            // Accumulate per-tier ACK round-trip latency
            // while draining, instead of discarding `tier` and
            // `received_at` in a bare `.map()`. Both `received_at` and
            // `server_emit_us` are on the *server's* monotonic clock
            // (`self.rate.bwe_epoch`), so this is an emit-to-ACK-receipt
            // round trip, not a one-way delay — deliberately: pacing
            // reduces queueing delay for critical passes, and
            // this round trip is what surfaces that. Do NOT substitute
            // `client_arrival_us` here — it's on the client's clock
            // with an unknown epoch, which is exactly what
            // `implausible_rtt_samples` exists to detect.
            for s in self.rate.bwe_samples_buffer.drain(..) {
                let elapsed_since_epoch_us = s
                    .received_at
                    .saturating_duration_since(self.rate.bwe_epoch)
                    .as_micros() as u64;
                // `server_emit_us` is `ReliableTileEmitter::emit_us64`: the
                // emitter's clock at full width. The datagram header carries
                // only its low 32 bits, which wrap every 2^32 us = 71.6
                // minutes, while `elapsed_since_epoch_us` is measured from
                // `bwe_epoch`. A daemon up 81 minutes once reported
                // The wrapped u32 would report a latency of billions of
                // microseconds after the first wrap, and goog_cc's send times
                // would be corrupted the same way.
                //
                // The two epochs differ by a few microseconds (`bwe_epoch`
                // is taken first), so the difference is still taken in
                // wrapping u32, which is exact for a delta of milliseconds.
                let ack_latency_us =
                    (elapsed_since_epoch_us as u32).wrapping_sub(s.server_emit_us as u32) as u64;
                match s.tier {
                    PassTier::Critical => {
                        self.telemetry.critical_latency_stats.record(ack_latency_us)
                    }
                    PassTier::Refinement => self
                        .telemetry
                        .refinement_latency_stats
                        .record(ack_latency_us),
                }
                // Observability only: the rolling p95 decides nothing.
                // Enqueue -> ACK includes the host's
                // own queue and censors exactly its slowest samples.
                self.telemetry.ack_latency_tracker.record(ack_latency_us);
                // The retransmission deadline's sample: ACK receipt minus the
                // transmission's departure from quinn's FIFO (RFC 9002 §5).
                // `depart_us` is `server_emit_us` when the transmission was
                // never stamped (an ACK that beat the poll), which only makes
                // the sample larger. Wrapping u32 as above: exact for a delta
                // of milliseconds.
                let rtt_us =
                    (elapsed_since_epoch_us as u32).wrapping_sub(s.depart_us as u32) as u64;
                self.wire
                    .reliable_emitter
                    .rtt
                    .on_sample(std::time::Duration::from_micros(rtt_us));
                records.push(s.ack_arrival());
            }
            // quinn already measures path RTT for the scheduler; reuse it
            // as the reference for the estimator's plausibility check.
            if let Some(rtt) = self.live_path_rtt() {
                self.rate.bwe.note_path_rtt(rtt);
            }
            // Real in-flight bytes rather than a hardcoded zero, so
            // goog_cc's congestion-window pushback has something to act
            // on. Read before `update` so it reflects the state the
            // feedback describes.
            let in_flight = self.wire.reliable_emitter.bytes_in_flight();
            let mut reported = std::mem::take(&mut self.loss.pending_losses);
            let before = reported.len();
            for l in reported.iter().filter(|l| l.in_probe_burst) {
                if let Some(b) = l.burst {
                    use crate::transport::transmission_ledger::BurstKind;
                    let k = match b.kind {
                        BurstKind::Tile => 0,
                        BurstKind::H264 => 1,
                        BurstKind::Pad => 2,
                    };
                    self.telemetry.instr.losses_probe_burst_by[k][usize::from(!b.in_window)] += 1;
                }
            }
            reported.retain(|l| !l.in_probe_burst);
            self.telemetry.instr.losses_probe_burst += (before - reported.len()) as u64;
            self.telemetry.instr.losses_flushed += reported.len() as u64;
            for l in &reported {
                self.telemetry.instr.flushed.insert(l.wire_seq);
            }
            let losses: Vec<(u32, u64, usize)> = reported
                .into_iter()
                .map(|l| (l.wire_seq, l.emit_us, l.wire_bytes))
                .collect();
            self.rate
                .bwe
                .update(&records, &losses, now_std(), in_flight);
            self.rate.model_after_feedback();
        }

        // Every iteration, not only when `bwe_samples_buffer` had something
        // to drain: see `snapshot.rs`.
        self.publish_snapshot();
        Ok(())
    }

    /// Parse one inbound frame and feed it to quinn-proto.
    async fn process_inbound(&mut self, header: &[u8; 8]) -> io::Result<()> {
        let total_len = u32::from_be_bytes(header[0..4].try_into().unwrap()) as usize;
        let payload_len = u32::from_be_bytes(header[4..8].try_into().unwrap()) as usize;

        let rest_len = validate_frame_header(total_len, payload_len)?;
        let mut rest = vec![0u8; rest_len];
        self.stream.read_exact(&mut rest).await?;

        let packet = parse_frame_rest(&rest, payload_len)?;

        let mut buf: Vec<u8> = Vec::with_capacity(QUIC_SCRATCH);
        let data = BytesMut::from(packet.payload.as_slice());

        tracing::trace!(remote = %packet.addr, payload_len, "processing inbound datagram");
        let immediate = self.server.handle_datagram(
            now_std(),
            packet.addr,
            Some(self.local_addr.ip()),
            None, // ECN not available from ghostbridge framing
            data,
            &mut buf,
        );
        // quinn's black-hole detector can have fired inside that call; see
        // `check_black_hole`.
        self.check_black_hole();
        if let Some(transmit) = immediate {
            // Immediate response (retry / version negotiation).
            let payload = &buf[..transmit.size];
            let frame = encode_frame(payload, &transmit.destination);
            self.stream.write_all(&frame).await?;
        }
        self.spawn_peer_lookups();

        Ok(())
    }

    /// Write all pending outbound QUIC transmits back to ghostbridge.
    ///
    /// Frames are gathered into one buffer and written in chunks of up to
    /// `OUTBOUND_BATCH_BYTES`, not one `write` syscall per packet: a full-screen
    /// frame is thousands of packets. The bytes on the socket are the same, in
    /// the same order.
    async fn drain_outbound(&mut self) -> io::Result<()> {
        let now = now_std();
        let mut buf: Vec<u8> = Vec::with_capacity(QUIC_SCRATCH);
        let server = &mut self.server;
        let ecn = &mut self.telemetry.instr.ecn;
        let written = write_batched(&mut self.stream, OUTBOUND_BATCH_BYTES, |batch| {
            buf.clear();
            let transmit = server.poll_transmit(now, 1, &mut buf)?;
            let payload = &buf[..transmit.size];
            tracing::trace!(size = transmit.size, dst = %transmit.destination, "outbound transmit");
            ecn.note(transmit.ecn.is_some());
            encode_frame_append(batch, payload, &transmit.destination);
            Some(())
        })
        .await;
        // The datagrams quinn wrote into packets above left its FIFO at `now`,
        // the instant given to `poll_transmit`. This stamps the ledger and starts
        // the retransmission timers.
        self.poll_departures(now);
        written
    }

    /// Drain all pending application-level QUIC events and drive the
    /// WebTransport handshake state machine.
    ///
    /// Events are polled and processed one at a time rather than collected
    /// up-front because processing an `Opened` event calls `accept()` +
    /// `read()`, which may cause quinn-proto to generate new `Readable`
    /// events that would be missed if we had already finished polling.
    fn drain_app_events(&mut self) {
        loop {
            let Some((handle, event)) = self.server.poll_events() else {
                break;
            };
            tracing::trace!(?handle, ?event, "app event");

            match event {
                Event::Connected => self.on_connection_established(handle),

                Event::Stream(StreamEvent::Opened { dir }) => {
                    // Accept all newly-opened peer streams for this direction.
                    if let (Some(wt), Some(conn)) = (
                        self.sessions.wt_sessions.get_mut(&handle),
                        self.server.connections.get_mut(&handle),
                    ) {
                        wt.on_stream_opened(conn, dir);
                    }
                }

                Event::Stream(StreamEvent::Readable { id }) => {
                    if let (Some(wt), Some(conn)) = (
                        self.sessions.wt_sessions.get_mut(&handle),
                        self.server.connections.get_mut(&handle),
                    ) {
                        wt.on_stream_readable(conn, id);
                    }
                }

                Event::DatagramReceived => {
                    // First pass: drain all available datagrams from the
                    // session. Dispatch is a second pass because
                    // dispatch_inbound_datagram takes `&mut self`, which the
                    // wt+conn borrows here forbid.
                    let mut to_dispatch: Vec<Vec<u8>> = Vec::new();
                    if let Some(wt) = self.sessions.wt_sessions.get_mut(&handle)
                        && let Some(conn) = self.server.connections.get_mut(&handle)
                    {
                        while let Some(payload) = wt.recv_datagram(conn) {
                            to_dispatch.push(payload);
                        }
                    }
                    for dg in to_dispatch {
                        self.dispatch_inbound_datagram(handle, &dg);
                    }
                }

                Event::ConnectionLost { reason } => {
                    self.on_connection_gone(handle, &reason.to_string());
                }

                Event::HandshakeDataReady => {
                    // First moment TLS hands us the client's ClientHello data —
                    // critical diagnostic for "browser fails to connect" reports:
                    // SNI tells us what hostname the browser thinks it's talking
                    // to (must match a cert SAN, even with serverCertificateHashes
                    // pinning), and ALPN confirms h3 negotiation.
                    if let Some(conn) = self.server.connections.get(&handle)
                        && let Some(hd) = conn.crypto_session().handshake_data()
                        && let Ok(hd) = hd.downcast::<quinn_proto::crypto::rustls::HandshakeData>()
                    {
                        let sni = hd.server_name.as_deref().unwrap_or("(none)");
                        let alpn = hd
                            .protocol
                            .as_deref()
                            .map(|p| String::from_utf8_lossy(p).into_owned())
                            .unwrap_or_else(|| "(none)".into());
                        tracing::info!(
                            ?handle,
                            sni,
                            alpn,
                            "TLS handshake data: client SNI and ALPN"
                        );
                    }
                }

                // `Event::DatagramsUnblocked` is deliberately not handled. It
                // is quinn's answer to a `Blocked` send, and nothing here is
                // refused any more: admission feeds the FIFO only to
                // `D_target`, far below its capacity, and tops it up after
                // every drain (`refill_after_drain`), so there is no
                // pull-on-unblock left to do. The stream events not handled
                // above need no action either.
                Event::Stream(_) | Event::DatagramsUnblocked => {}
            }
        }

        // Process any feedback data received on non-session bidi streams.
        // `iter_mut`, not `values_mut`: the handle identifies which client
        // sent each buffer, which eviction (and any future per-client state)
        // needs. Collecting first avoids holding a borrow of `wt_sessions`
        // across the `dispatch_feedback_bytes` calls, which take `&mut self`.
        //
        // Known race, not fixed here: this collects every session's
        // feedback into one batch before any of it is dispatched. If an
        // incumbent's re-HELLO and a genuinely new client's first HELLO
        // both land in the same batch, `wt_sessions` is a `HashMap`, so
        // which one is ordered last -- and therefore which `apply_hello`
        // runs second and evicts the other -- is a coin flip per pass; the
        // rare part is the simultaneous re-HELLO itself, not the ordering.
        // Not a wedge either way: both parties receive an eviction notice
        // (best-effort; see `evict_session`), so both disconnect knowing
        // why and either can reconnect. Narrow and self-recovering enough
        // that restructuring the batch isn't warranted; noted so a future
        // "sessions keep vanishing under load" report has a lead.
        self.dispatch_drained_feedback();

        // Bootstrap-deadlock guard: refresh the connected-session count so a
        // freshly established WT session unblocks ghostframe-server's capture gate
        // BEFORE any frame submission (without this, the gate would stay at
        // 0 until a frame triggered `compute_max_datagram_size`, which can't
        // happen because the gate suppresses frames).
        self.refresh_connected_session_count();
    }
}

/// Parse the port from a `":<port>"` or `"<host>:<port>"` listen address.
fn parse_listen_port(listen_addr: &str) -> Result<u16, BridgeError> {
    listen_addr
        .rsplit(':')
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| BridgeError::ListenAddr(listen_addr.to_owned()))
}

#[cfg(test)]
#[path = "io_bridge/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "io_bridge/dmabuf_release_tests.rs"]
mod dmabuf_release_tests;

#[cfg(test)]
#[path = "io_bridge/tile_coord_tests.rs"]
mod tile_coord_tests;
#[cfg(test)]
#[path = "io_bridge/unchanged_oracle_tests.rs"]
mod unchanged_oracle_tests;

#[cfg(test)]
#[path = "io_bridge/decode_error_tests.rs"]
mod decode_error_tests;

#[cfg(test)]
#[path = "io_bridge/feedback_codec_tests.rs"]
mod feedback_codec_tests;

#[cfg(test)]
#[path = "io_bridge/config_threading_tests.rs"]
mod config_threading_tests;
#[cfg(test)]
#[path = "io_bridge/vaapi_device_tests.rs"]
mod vaapi_device_tests;

#[cfg(test)]
#[path = "io_bridge/bridge_clock_tests.rs"]
mod bridge_clock_tests;
#[cfg(test)]
#[path = "io_bridge/bridge_error_tests.rs"]
mod bridge_error_tests;
#[cfg(test)]
#[path = "io_bridge/close_capsule_tests.rs"]
mod close_capsule_tests;
#[cfg(test)]
#[path = "io_bridge/coverage_pin_tests.rs"]
mod coverage_pin_tests;
#[cfg(test)]
#[path = "io_bridge/display_ceiling_tests.rs"]
mod display_ceiling_tests;
#[cfg(test)]
#[path = "io_bridge/emit_log_golden_tests.rs"]
mod emit_log_golden_tests;
#[cfg(test)]
#[path = "io_bridge/frame_outputs_tests.rs"]
mod frame_outputs_tests;

#[cfg(test)]
#[path = "io_bridge/cdf53_tile_path_report.rs"]
mod cdf53_tile_path_report;
#[cfg(test)]
#[path = "io_bridge/gpu_error_tests.rs"]
mod gpu_error_tests;
#[cfg(test)]
#[path = "io_bridge/held_input_tests.rs"]
mod held_input_tests;
#[cfg(test)]
#[path = "io_bridge/log_rate_tests.rs"]
mod log_rate_tests;
#[cfg(test)]
#[path = "io_bridge/log_rate_wire_tests.rs"]
mod log_rate_wire_tests;
#[cfg(test)]
#[path = "io_bridge/repair_status_tests.rs"]
mod repair_status_tests;
#[cfg(test)]
#[path = "io_bridge/seq_wrap_tests.rs"]
mod seq_wrap_tests;
#[cfg(test)]
#[path = "io_bridge/session_start_tests.rs"]
mod session_start_tests;

#[cfg(test)]
#[path = "io_bridge/block_h264_tests.rs"]
mod block_h264_tests;
#[cfg(test)]
#[path = "io_bridge/block_tx_tests.rs"]
mod block_tx_tests;
#[cfg(test)]
#[path = "io_bridge/bundle_tx_tests.rs"]
mod bundle_tx_tests;
#[cfg(test)]
#[path = "io_bridge/ping_removal_tests.rs"]
mod ping_removal_tests;
#[cfg(test)]
#[path = "io_bridge/unfragmentable_tests.rs"]
mod unfragmentable_tests;

#[cfg(test)]
mod write_batched_tests {
    use super::*;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// Records every `write` call it receives.
    #[derive(Default)]
    struct Recorder {
        writes: Vec<Vec<u8>>,
    }
    impl tokio::io::AsyncWrite for Recorder {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// 100 distinct frames of 1200 B behind a 1000-byte limit: every frame
    /// exactly once and in order, chunks at least the limit except the last,
    /// and far fewer writes than frames.
    #[tokio::test]
    async fn frames_arrive_once_in_order_in_few_writes() {
        let addr: SocketAddr = "100.64.0.7:41641".parse().unwrap();
        let mut want = Vec::new();
        let mut i = 0u8;
        let mut rec = Recorder::default();
        write_batched(&mut rec, 10_000, |batch| {
            if i == 100 {
                return None;
            }
            let before = batch.len();
            encode_frame_append(batch, &[i; 1200], &addr);
            want.extend_from_slice(&batch[before..]);
            i += 1;
            Some(())
        })
        .await
        .unwrap();
        let got: Vec<u8> = rec.writes.concat();
        assert_eq!(got, want, "duplicated, dropped or reordered frames");
        let (last, full) = rec.writes.split_last().unwrap();
        assert!(full.iter().all(|w| w.len() >= 10_000));
        assert!(!last.is_empty());
        assert!(rec.writes.len() < 20, "{} writes", rec.writes.len());
    }

    #[tokio::test]
    async fn nothing_to_send_writes_nothing() {
        let mut rec = Recorder::default();
        write_batched(&mut rec, 10, |_| None).await.unwrap();
        assert!(rec.writes.is_empty());
    }
}

#[cfg(test)]
#[path = "io_bridge/cdf53_fallback_tests.rs"]
mod cdf53_fallback_tests;

#[cfg(test)]
#[path = "io_bridge/solid_color_tests.rs"]
mod solid_color_tests;
