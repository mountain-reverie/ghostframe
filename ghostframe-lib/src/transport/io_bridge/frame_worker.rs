// SPDX-License-Identifier: AGPL-3.0-or-later
//! The thread that runs a [`FrameBackend`]. A frame's GPU fence wait, H.264
//! encode and CDF 5/3 pass encoding run off the transport event loop.
//!
//! # Shape
//!
//! One dedicated OS thread owns the backend (and so the Vulkan processor and
//! the hardware encoder) for its whole life. The loop talks to it through two
//! channels and has at most one frame in flight:
//!
//! ```text
//! loop                         worker thread
//! Analyse{frame,..}      -->   backend.analyse            (GPU submit + fence)
//!                        <--   Analysed | AnalyseFailed
//! (classify, decide)
//! Finish{H264|Tile|Discard} --> backend.finish_*          (encode / readback)
//!                        <--   H264Planned | TileDone | Discarded
//! (commit, dispatch)
//! ```
//!
//! The worker keeps the frame between the two calls (readback and the NV12
//! encode need it) and hands its pixels back with `TileDone` when the tile
//! path reads from them. Controls (`invalidate_baseline`, `request_keyframe`)
//! ride along with the next message and are applied, in order, before it runs.
//!
//! A backend may keep an image of the frame past its finish, for the tiles an
//! unchanged tick can be asked to encode from the screen. The tile states
//! that decide whether one can are the loop's, so the worker says what it
//! holds with each `Analysed` and the loop sends `ReleaseScreen` when it has
//! committed a frame and no tile can need the image before the next one.
//!
//! A dedicated thread, not `spawn_blocking`: the Vulkan queue, command buffer
//! and fence and the VA-API context each have exactly one user, there is no
//! take-and-put-back window for the processor, and a fence wait stuck at
//! `u64::MAX` cannot hang the runtime's shutdown.
//!
//! # Hardware exclusion
//!
//! One bridge cannot use its encoder concurrently with itself. Two bridges in
//! one process (an embedder that replaces its server while the old worker is
//! mid-encode) could, and concurrent users of the VA-API encoder fault the
//! GPU on the host this runs on, so every call into a backend holds
//! [`FRAME_HW_LOCK`], which is process-wide. Uncontended with one bridge.
//!
//! # Failure
//!
//! A panic in the worker is fatal. The thread ends, the result channel
//! closes, and the loop's result arm returns an error from `IoBridge::run`,
//! the same blast radius as a panic on the loop itself.
//! There is no silent fallback to the CPU path: it would hide a broken
//! backend behind degraded output.
//!
//! # Shutdown
//!
//! Dropping the [`FramePipeline`] closes the request channel; the worker
//! finishes the call it is in, drops the backend on its own thread (the Vulkan
//! device wait and the encoder free happen there) and signals. The drop waits
//! for that signal for at most [`SHUTDOWN_JOIN`], then gives up and leaves the
//! thread, so a hung fence cannot hang process exit.
//!
//! Unless the worker holds a dma-buf whose producer wants it back
//! ([`DmabufFrame::on_release`](crate::server::DmabufFrame::on_release)): the
//! drop then waits, without a bound, until every such release has run. The
//! producer is promised its buffers back by the time the server is gone
//! (`gf_server_destroy` of the C API), and a release that ran later would
//! reach into an embedder that has torn its side down. A GPU or encoder call
//! that never returns therefore hangs that drop.

use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::frame_backend::{
    AnalyseError, Analysed, Cdf53Encoded, Control, EscalationSlot, FrameBackend, H264Reply,
    H264Request, PixelSource, TileOut, TileRequest,
};
use crate::frame_pool::FrameBuf;
use crate::server::FrameSubmission;

/// Serialises every backend call in the process. See the module docs.
static FRAME_HW_LOCK: Mutex<()> = Mutex::new(());

/// How long the loop waits for a CDF 5/3 encode before failing the batch.
const ENCODE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long dropping a [`FramePipeline`] waits for the worker to finish.
pub(super) const SHUTDOWN_JOIN: Duration = Duration::from_millis(1500);

/// What the loop wants done after it has classified a frame.
pub(super) enum FinishAction {
    /// An H.264 frame: the backend executes the `RefManager`'s plan.
    H264Planned(Box<H264Request>),
    Tile {
        cols: u32,
        rows: u32,
        slots: Vec<EscalationSlot>,
        fallback: Vec<(u32, u32)>,
    },
    Discard,
}

pub(super) enum ToWorker {
    Analyse {
        seq: u32,
        frame: FrameSubmission,
        escalation: Vec<u32>,
        want_diag: bool,
        controls: Vec<Control>,
    },
    Finish {
        seq: u32,
        action: FinishAction,
        controls: Vec<Control>,
    },
    /// `FrameBackend::encode_cdf53_tiles`, for tiles the loop needs encoded
    /// while committing a frame. Answered on `reply`. The loop is single
    /// threaded and waits for the answer, so no frame step is outstanding.
    Encode {
        tiles: Vec<Vec<u8>>,
        reply: std_mpsc::Sender<Result<Vec<Cdf53Encoded>, String>>,
    },
    /// `FrameBackend::encode_cdf53_frame_tiles`: the same, for tiles of the
    /// frame just finished that the loop has no pixels of.
    EncodeFrameTiles {
        tiles: Vec<(u32, u32)>,
        reply: std_mpsc::Sender<Result<Vec<Cdf53Encoded>, String>>,
    },
    /// `FrameBackend::release_screen`: sent once the frame in flight has been
    /// committed, when the tile states say no tick will read the screen. Not
    /// answered.
    ReleaseScreen,
}

pub(super) enum FromWorker {
    /// The GPU stage succeeded.
    Analysed {
        seq: u32,
        analysed: Box<Analysed>,
        worker_us: u64,
    },
    /// The GPU stage failed. There is no software path, so the loop drops the
    /// frame.
    AnalyseFailed {
        seq: u32,
        error: AnalyseError,
    },
    /// The answer to `FinishAction::H264Planned`.
    H264Planned {
        seq: u32,
        reply: H264Reply,
        worker_us: u64,
    },
    TileDone {
        seq: u32,
        out: Box<TileOut>,
        /// The frame's own pixels, when `out.pixels` is `PixelSource::Frame`.
        frame_pixels: FrameBuf,
        worker_us: u64,
    },
    Discarded {
        seq: u32,
    },
}

/// The loop's handle on the worker thread.
pub(super) struct FramePipeline {
    tx: Option<std_mpsc::Sender<ToWorker>>,
    pub(super) rx: mpsc::Receiver<FromWorker>,
    exited: std_mpsc::Receiver<()>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// The panic message, if the worker died of one. Set before the result
    /// channel closes.
    failure: std::sync::Arc<Mutex<Option<String>>>,
    /// Blocking `Forward` requests made, for the trace and the tests: with
    /// the worker pre-encoding the fallback tiles it can know about, the common
    /// full-screen case makes none.
    encode_requests: std::sync::atomic::AtomicU64,
    /// Dma-buf frames sent to the worker whose release has not run yet. The
    /// drop does not give up on the worker while this is not zero.
    releases_owed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// [`SHUTDOWN_JOIN`], unless a test shortened it.
    shutdown_join: Duration,
}

impl FramePipeline {
    pub(super) fn new(backend: Box<dyn FrameBackend>) -> Self {
        let (tx, worker_rx) = std_mpsc::channel::<ToWorker>();
        let (result_tx, rx) = mpsc::channel::<FromWorker>(2);
        let (exited_tx, exited) = std_mpsc::channel::<()>();
        let failure = std::sync::Arc::new(Mutex::new(None));
        let worker_failure = failure.clone();
        let handle = std::thread::Builder::new()
            .name("gf-frame-worker".into())
            .spawn(move || {
                let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_worker(backend, worker_rx, &result_tx)
                }));
                if let Err(payload) = ran {
                    let msg = payload
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".into());
                    *worker_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
                }
                // The result channel closes here, after the failure is recorded.
                drop(result_tx);
                let _ = exited_tx.send(());
            })
            .expect("spawn the frame worker thread");
        Self {
            tx: Some(tx),
            rx,
            exited,
            handle: Some(handle),
            failure,
            encode_requests: std::sync::atomic::AtomicU64::new(0),
            releases_owed: std::sync::Arc::default(),
            shutdown_join: SHUTDOWN_JOIN,
        }
    }

    /// Give up on a worker that owes nothing after `bound`, so that a test
    /// can outlast the bound without holding the hardware lock for seconds.
    #[cfg(test)]
    pub(super) fn set_shutdown_join(&mut self, bound: Duration) {
        self.shutdown_join = bound;
    }

    /// How many blocking `Encode` requests the loop has made.
    pub(super) fn encode_requests(&self) -> u64 {
        self.encode_requests
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Why the worker died, if it panicked.
    pub(super) fn failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `false` when the worker has gone (it panicked or was told to stop).
    pub(super) fn send(&self, mut msg: ToWorker) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        if let ToWorker::Analyse { frame, .. } = &mut msg
            && let Some(dmabuf) = &mut frame.dmabuf_fd
        {
            // Uncounted by the release itself, wherever the frame is dropped:
            // by the worker, or right here when the worker has gone.
            let owed = self.releases_owed.clone();
            if dmabuf.after_release(move || {
                owed.fetch_sub(1, SeqCst);
            }) {
                self.releases_owed.fetch_add(1, SeqCst);
            }
        }
        self.tx.as_ref().is_some_and(|tx| tx.send(msg).is_ok())
    }

    /// Encode `tiles` on the worker and wait for the encodings.
    ///
    /// Called from the loop while it commits a frame, for the CDF 5/3 fallback
    /// tiles the worker did not already encode with the frame's finish (a PalRle
    /// tile that lost its palette at commit; the always-fallback states are
    /// encoded by the worker in `FinishAction::Tile`, with no wait). The loop waits: the worker is idle
    /// then (the frame's own finish has returned and no other step can be
    /// outstanding), the call is one GPU round trip, and the commit cannot
    /// proceed without the result. No session event can be handled meanwhile,
    /// so a frame's epoch cannot change under it. Bounded, so a stuck GPU
    /// fails the batch (its tiles are retried) instead of freezing the loop.
    pub(super) fn encode_cdf53_tiles(&self, tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String> {
        let tiles = tiles.iter().map(|t| t.to_vec()).collect();
        self.encode_on_worker(|reply| ToWorker::Encode { tiles, reply })
    }

    /// [`Self::encode_cdf53_tiles`] for tiles `(x, y)` of the frame the worker
    /// just finished, read from the backend's own image of it: for a frame
    /// whose pixels were left on the GPU (`PixelSource::Gpu`). The worker has
    /// started no other frame since (the loop has one in flight at most and
    /// is committing it) and has not been told to free the image (the loop
    /// sends `ReleaseScreen` after the commit), so that image is still this
    /// frame's.
    pub(super) fn encode_cdf53_frame_tiles(
        &self,
        tiles: &[(u32, u32)],
    ) -> Result<Vec<Cdf53Encoded>, String> {
        let tiles = tiles.to_vec();
        self.encode_on_worker(|reply| ToWorker::EncodeFrameTiles { tiles, reply })
    }

    /// Send the worker an encode request and wait for its answer.
    fn encode_on_worker(
        &self,
        request: impl FnOnce(std_mpsc::Sender<Result<Vec<Cdf53Encoded>, String>>) -> ToWorker,
    ) -> Result<Vec<Cdf53Encoded>, String> {
        self.encode_requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (reply, answer) = std_mpsc::channel();
        let sent = self.send(request(reply));
        if !sent {
            return Err("the frame worker has stopped".into());
        }
        match answer.recv_timeout(ENCODE_TIMEOUT) {
            Ok(result) => result,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                Err("the frame worker did not answer a CDF 5/3 encode in time".into())
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                Err("the frame worker stopped during a CDF 5/3 encode".into())
            }
        }
    }
}

impl Drop for FramePipeline {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        self.tx = None;
        let mut said_waiting = false;
        loop {
            match self.exited.recv_timeout(self.shutdown_join) {
                // Exited (cleanly, or by panic: the channel is then disconnected).
                Ok(()) | Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                    if let Some(h) = self.handle.take() {
                        let _ = h.join();
                    }
                    return;
                }
                Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            }
            let owed = self.releases_owed.load(SeqCst);
            if owed == 0 {
                tracing::error!(
                    target: "ghostframe_lib::transport::io_bridge",
                    timeout_ms = self.shutdown_join.as_millis() as u64,
                    "frame worker did not stop in time (a GPU or encoder call is stuck); \
                     leaving the thread behind"
                );
                return;
            }
            if !said_waiting {
                said_waiting = true;
                tracing::warn!(
                    target: "ghostframe_lib::transport::io_bridge",
                    owed,
                    "frame worker has not stopped (a GPU or encoder call is slow or stuck) \
                     and holds dma-buf frames their producer wants back; waiting for it"
                );
            }
        }
    }
}

/// How long to wait for the hardware lock before saying so. A backend call
/// stuck inside the driver (a fence wait with no timeout) holds the lock
/// forever, and a replacement bridge in the same process would otherwise go
/// silent behind it.
const LOCK_WARN_EVERY: Duration = Duration::from_secs(5);

#[allow(
    clippy::disallowed_methods,
    reason = "times lock waits and worker calls on the worker thread: real CPU/wall cost, not protocol time, and the worker has no tokio clock"
)]
fn locked<T>(f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let mut next_warning = LOCK_WARN_EVERY;
    // A panic while holding the lock poisons it; the worker that panicked is
    // already fatal, and another bridge's worker must still be able to run.
    let _guard = loop {
        match FRAME_HW_LOCK.try_lock() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(2));
                #[allow(
                    clippy::disallowed_methods,
                    reason = "real time spent waiting on a lock, for a log line"
                )]
                let waited = started.elapsed();
                if waited >= next_warning {
                    tracing::warn!(
                        target: "ghostframe_lib::transport::io_bridge",
                        waited_s = waited.as_secs(),
                        "frame worker is waiting for the process-wide hardware lock; \
                         another frame worker's GPU or encoder call has not returned"
                    );
                    next_warning += LOCK_WARN_EVERY;
                }
            }
        }
    };
    // The window the loop is NOT held for, for the measurement scenes.
    tracing::trace!(target: "ghostframe::io_bridge::diag", "[BRIDGE] worker call ENTER");
    let t0 = std::time::Instant::now();
    let out = f();
    tracing::trace!(
        target: "ghostframe::io_bridge::diag",
        dt_us = elapsed_us(t0),
        "[BRIDGE] worker call EXIT"
    );
    out
}

/// Real wall time, deliberately not `now_std()`: this is what the call cost the
/// worker, and the worker stamps nothing protocol-visible.
#[allow(
    clippy::disallowed_methods,
    reason = "measures real elapsed time for the stage trace; never a protocol deadline"
)]
fn elapsed_us(t0: std::time::Instant) -> u64 {
    t0.elapsed().as_micros() as u64
}

#[allow(
    clippy::disallowed_methods,
    reason = "times each worker call (`t0`): real CPU cost on the worker thread, not protocol time; the worker has no tokio clock"
)]
fn run_worker(
    mut backend: Box<dyn FrameBackend>,
    rx: std_mpsc::Receiver<ToWorker>,
    tx: &mpsc::Sender<FromWorker>,
) {
    // The frame of the call in flight, kept between `Analyse` and `Finish`.
    let mut held: Option<FrameSubmission> = None;
    while let Ok(msg) = rx.recv() {
        match msg {
            ToWorker::Analyse {
                seq,
                frame,
                escalation,
                want_diag,
                controls,
            } => {
                held = None;
                let t0 = std::time::Instant::now();
                let result = locked(|| {
                    for c in controls {
                        backend.apply(c);
                    }
                    backend.analyse(&frame, &escalation, want_diag)
                });
                let reply = match result {
                    Ok(analysed) => {
                        held = Some(frame);
                        FromWorker::Analysed {
                            seq,
                            analysed: Box::new(analysed),
                            worker_us: elapsed_us(t0),
                        }
                    }
                    Err(error) => FromWorker::AnalyseFailed { seq, error },
                };
                if tx.blocking_send(reply).is_err() {
                    return;
                }
            }
            ToWorker::Encode { tiles, reply } => {
                let refs: Vec<&[u8]> = tiles.iter().map(|t| t.as_slice()).collect();
                let result = locked(|| backend.encode_cdf53_tiles(&refs));
                let _ = reply.send(result);
            }
            ToWorker::EncodeFrameTiles { tiles, reply } => {
                let result = locked(|| backend.encode_cdf53_frame_tiles(&tiles));
                let _ = reply.send(result);
            }
            ToWorker::ReleaseScreen => locked(|| backend.release_screen()),
            ToWorker::Finish {
                seq,
                action,
                controls,
            } => {
                // A Finish without a held frame is a protocol bug in the loop.
                let mut frame = held
                    .take()
                    .expect("frame worker: Finish without a frame in flight");
                let t0 = std::time::Instant::now();
                let reply = locked(|| {
                    for c in controls {
                        backend.apply(c);
                    }
                    match action {
                        FinishAction::H264Planned(req) => FromWorker::H264Planned {
                            seq,
                            reply: backend.finish_h264_planned(&frame, &req),
                            worker_us: elapsed_us(t0),
                        },
                        FinishAction::Tile {
                            cols,
                            rows,
                            slots,
                            fallback,
                        } => {
                            let out = backend.finish_tile(
                                &frame,
                                &TileRequest {
                                    cols,
                                    rows,
                                    escalation: &slots,
                                    fallback: &fallback,
                                },
                            );
                            let frame_pixels = if matches!(out.pixels, Ok(PixelSource::Frame)) {
                                std::mem::take(&mut frame.pixels)
                            } else {
                                FrameBuf::empty()
                            };
                            FromWorker::TileDone {
                                seq,
                                out: Box::new(out),
                                frame_pixels,
                                worker_us: elapsed_us(t0),
                            }
                        }
                        FinishAction::Discard => {
                            backend.finish_discard();
                            FromWorker::Discarded { seq }
                        }
                    }
                });
                if tx.blocking_send(reply).is_err() {
                    return;
                }
            }
        }
    }
}
