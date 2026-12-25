// SPDX-License-Identifier: AGPL-3.0-or-later
//! High-level server API: `FrameSubmission` and `GhostframeServer`.
//!
//! `GhostframeServer` wraps an `IoBridge` event loop and exposes a
//! `submit_frame` channel for pushing captured frames into the pipeline.

use std::os::unix::io::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, watch};

use crate::frame_damage::FrameDamage;
use crate::frame_pool::FrameBuf;
use crate::transport::ghostbridge::GhostbridgeConfig;
use crate::transport::io_bridge::{BridgeError, IoBridge};

// ── DmabufFrame ──────────────────────────────────────────────────────────────

/// The dma-buf of a [`FrameSubmission`]: one linear plane of XRGB8888/BGRA
/// pixels starting at byte 0, of the submission's `width`, `height` and
/// `stride`.
///
/// The producer must not write the buffer while this value lives. A producer
/// that wants the buffer back says so with [`on_release`](Self::on_release):
/// the closure runs exactly once, when the value is dropped, wherever and on
/// whichever thread the frame ends (processed, dropped unread, or still
/// queued when the server goes away). The library does not read the buffer
/// after that.
pub struct DmabufFrame {
    fd: OwnedFd,
    on_release: Option<Box<dyn FnOnce() + Send>>,
    cpu_ingest: Option<Arc<AtomicBool>>,
}

impl DmabufFrame {
    /// A dma-buf the library owns a descriptor of; closed when the frame is
    /// dropped.
    pub fn new(fd: OwnedFd) -> Self {
        Self {
            fd,
            on_release: None,
            cpu_ingest: None,
        }
    }

    /// Run `release` when the library is done with the buffer; see the type.
    #[must_use]
    pub fn on_release(mut self, release: impl FnOnce() + Send + 'static) -> Self {
        self.on_release = Some(Box::new(release));
        self
    }

    /// Set `flag` if the GPU could not import this buffer and its pixels were
    /// read through a CPU mapping instead. The picture is the same; a
    /// producer that can submit CPU pixels as cheaply may then stop sending
    /// dma-bufs.
    #[must_use]
    pub fn report_cpu_ingest(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cpu_ingest = Some(flag);
        self
    }

    /// Run `then` right after the producer's release, on the same thread.
    /// `false`, and `then` is dropped unrun, for a buffer nobody wants back.
    pub(crate) fn after_release(&mut self, then: impl FnOnce() + Send + 'static) -> bool {
        let Some(release) = self.on_release.take() else {
            return false;
        };
        self.on_release = Some(Box::new(move || {
            release();
            then();
        }));
        true
    }

    /// The GPU refused the import and the frame went through a CPU mapping.
    pub(crate) fn note_cpu_ingest(&self) {
        if let Some(flag) = &self.cpu_ingest {
            flag.store(true, Ordering::Release);
        }
    }
}

impl AsFd for DmabufFrame {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for DmabufFrame {
    fn drop(&mut self) {
        // Before `fd` closes: the producer is told while the library still
        // holds its descriptor, never the other way round.
        if let Some(release) = self.on_release.take() {
            release();
        }
    }
}

// ── FrameSubmission ──────────────────────────────────────────────────────────

/// A single captured video frame ready for submission to the server.
pub struct FrameSubmission {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Bytes per row (may include padding beyond `width * 4`).
    pub stride: u32,
    /// BGRA pixel data; length must equal `stride * height`.
    /// Pooled when the producer has a [`crate::FramePool`]: the slot returns
    /// to it when the frame is dropped, wherever that happens.
    pub pixels: FrameBuf,
    /// Whether `pixels` is a frame or empty because nothing changed;
    /// see [`crate::frame_damage::Content`].
    pub content: crate::frame_damage::Content,
    /// DMA-BUF for zero-copy GPU access.
    /// When present, the GPU pipeline uses this directly instead of `pixels`.
    /// Dropping the submission releases it; see [`DmabufFrame`].
    pub dmabuf_fd: Option<DmabufFrame>,
    /// Capture timestamp in microseconds.
    pub timestamp_us: u32,
    /// What changed since the previous submission, if the producer knows.
    /// [`FrameDamage::Unknown`] (always safe) uploads and compares the whole
    /// frame; `Tiles` narrows both to the tile rows it names (GPU path only).
    pub damage: FrameDamage,
    /// Monotonic-clock timestamp (CLOCK_MONOTONIC nanoseconds) at the
    /// moment capture finished. Used by the codec bench to compute the
    /// capture-to-send latency interval on the server.
    /// Capture sites that lack a precise read timestamp set this to 0;
    /// the bench filters records with capture_done_ns == 0.
    pub capture_done_ns: u64,
    /// Monotonic-clock timestamp (CLOCK_MONOTONIC nanoseconds) at the
    /// moment capture work began, paired with `capture_done_ns` for the
    /// producer capture interval. `0` means unknown (or no capture work, as
    /// on an unchanged tick): the trace record omits `capture_done_us` rather
    /// than inventing a duration.
    pub capture_start_ns: u64,
    /// The `client_time_us` of the INPUT whose effect this frame shows, when
    /// the producer knows (a C API embedder, spec 8.5). `None` leaves the
    /// echo to the library's heuristic (8.2). Ignored without
    /// `CAP_INPUT_ECHO`, and when the stamp is not one this session injected.
    pub input_echo: Option<u32>,
}

// ── TrySubmitError ───────────────────────────────────────────────────────────

/// Why [`GhostframeServer::try_submit_frame`] queued nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrySubmitError {
    /// Both queue slots are taken. The frame was not built and is dropped.
    Full,
    /// The server has shut down.
    Closed,
}

/// Reserve a slot in `tx` first, and only then build the item: a full queue
/// costs the caller nothing. Never waits.
fn try_send_with<T>(tx: &mpsc::Sender<T>, make: impl FnOnce() -> T) -> Result<(), TrySubmitError> {
    match tx.try_reserve() {
        Ok(permit) => {
            permit.send(make());
            Ok(())
        }
        Err(mpsc::error::TrySendError::Full(())) => Err(TrySubmitError::Full),
        Err(mpsc::error::TrySendError::Closed(())) => Err(TrySubmitError::Closed),
    }
}

// ── ServerShutDown ───────────────────────────────────────────────────────────

/// The `IoBridge` event loop has exited, so the connected-session count will
/// never change again.
///
/// Returned by [`GhostframeServer::wait_for_client`]. Terminal: a caller
/// looping on it should break out, not retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerShutDown;

impl std::fmt::Display for ServerShutDown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ghostframe server event loop has shut down")
    }
}

impl std::error::Error for ServerShutDown {}

// ── IoExit ───────────────────────────────────────────────────────────────────

/// Why the `IoBridge` event loop ended. Nothing but a fault ends it: the
/// daemon is stopped by SIGTERM, which ends the process (the server binary's
/// `commands::stop`) and not this loop, so every variant means "the server is gone and will not come back".
///
/// Read with [`GhostframeServer::closed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoExit {
    /// `run` returned `Ok(())`, which it does when ghostbridge closes its
    /// event stream.
    Eof,
    /// `run` returned an error.
    Error(String),
    /// The task panicked; the payload, when it was a string.
    Panicked(String),
}

impl std::fmt::Display for IoExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoExit::Eof => f.write_str("the event stream ended"),
            IoExit::Error(e) => write!(f, "error: {e}"),
            IoExit::Panicked(p) => write!(f, "panicked: {p}"),
        }
    }
}

// ── GhostframeServer ─────────────────────────────────────────────────────────

/// Wraps an `IoBridge` event loop and provides a frame submission channel.
///
/// Construct with [`GhostframeServer::new`], then call [`submit_frame`] to
/// push frames into the pipeline.
///
/// [`submit_frame`]: GhostframeServer::submit_frame
pub struct GhostframeServer {
    frame_tx: mpsc::Sender<FrameSubmission>,
    cert_hash: String,
    /// Published by the `IoBridge` event loop; non-zero means at least one
    /// WebTransport session is currently connected. Read by the capture loop
    /// to avoid scraping frames nobody will consume, either by polling
    /// [`connected_session_count`] or by parking on [`wait_for_client`].
    ///
    /// [`connected_session_count`]: GhostframeServer::connected_session_count
    /// [`wait_for_client`]: GhostframeServer::wait_for_client
    connected_session_count: watch::Receiver<usize>,
    /// The full compare's verdict on each frame; see [`crate::feedback`].
    feedback: Arc<crate::feedback::FeedbackSink>,
    /// `Some` once the `IoBridge` task has ended, with the reason. Published
    /// by [`supervise_io`]; read through [`GhostframeServer::closed`].
    io_exit: watch::Receiver<Option<IoExit>>,
    /// The supervisor of the `IoBridge` task (which it owns).
    _io_task: tokio::task::JoinHandle<()>,
    /// Republishes the cert hash list as the certificate rotates.
    _cert_task: Option<tokio::task::JoinHandle<()>>,
    /// The last snapshot published by the `IoBridge` event loop; see
    /// [`GhostframeServer::diagnostic_snapshot`].
    snapshot_rx: watch::Receiver<crate::transport::io_bridge::BridgeSnapshot>,
    /// The server trace ring snapshot published by the `IoBridge`, filtered
    /// at read time against the live runtime gate and its generation.
    trace_snapshot_rx: watch::Receiver<crate::transport::io_bridge::TraceSnapshot>,
    /// The process-local runtime gate (shared with the daemon's control
    /// task), used to filter trace records after disable/expiry before the
    /// bridge's next loop turn.
    diagnostics: Option<ghostframe_diagnostics::Diagnostics>,
}

impl GhostframeServer {
    /// Create a new server.
    ///
    /// - Connects to ghostbridge using `config`.
    /// - Binds the QUIC/WebTransport listener on `listen_addr` (e.g. `":443"`).
    /// - Spawns the `IoBridge` event loop as a background tokio task.
    /// - Returns a `GhostframeServer` with a frame submission channel
    ///   (capacity 2).
    ///
    /// `lib_config` is passed straight through to `IoBridge`: this is the
    /// executable boundary. `GhostframeServer` itself never reads the
    /// process environment; callers (the `ghostframe-server` binary and the
    /// C FFI layer) build it once via `crate::config::LibConfig::from_env()`
    /// and hand it in here.
    pub async fn new(
        config: GhostbridgeConfig,
        listen_addr: &str,
        lib_config: crate::config::LibConfig,
        input_injector: Option<Arc<dyn crate::transport::input_inject::InputInjector>>,
        display_controller: Option<Arc<dyn crate::transport::display::DisplayController>>,
    ) -> Result<Self, BridgeError> {
        let (frame_tx, frame_rx) = mpsc::channel::<FrameSubmission>(2);
        let diagnostics = lib_config.diagnostics.clone();

        let mut bridge =
            IoBridge::new_with_frames(&config, listen_addr, frame_rx, lib_config).await?;
        bridge.host.input_injector = input_injector;
        bridge.host.display_controller = display_controller;
        let feedback = Arc::new(crate::feedback::FeedbackSink::new());
        bridge.host.feedback = Some(feedback.clone());
        let cert_hash = bridge.cert_hash_sha256().to_owned();
        let connected_session_count = bridge.connected_session_count_handle();
        // Taken before the bridge moves into its task: a `watch` receiver
        // keeps the last published value even after the sender is dropped.
        let snapshot_rx = bridge.snapshot_rx();
        let trace_snapshot_rx = bridge.trace_snapshot_rx();

        // Start the tsnet :443 (HTTPS) + :80 (redirect) listeners. Failures
        // are fatal: a misconfigured tailnet or a port bind error means the
        // first-connection URL will not work. Surface them at startup
        // rather than at user-connect time.
        //
        // `ghostbridge()` returns None only on the test-only IoBridge path
        // (no real tsnet node); production callers always have a handle.
        let mut cert_task = None;
        if let Some(bridge_handle) = bridge.ghostbridge() {
            // Publish every hash a client may need to pin (current + next),
            // and keep the list fresh as the certificate rotates.
            let schedule = bridge.cert_schedule();
            let initial = schedule.hashes_hex();
            // The web server applies the same access rule as the QUIC
            // listener, and must have it before it binds: until a check is
            // installed ghostbridge refuses every request. A production
            // bridge always has a policy; one without is a wiring bug, and
            // starting the web server anyway would serve nobody.
            let (policy, denials) = bridge.peer_access().ok_or(BridgeError::NoAccessPolicy)?;
            bridge_handle.set_peer_authorizer(Box::new(move |peer, lookup| {
                crate::transport::peer_auth::authorize_web(
                    &policy,
                    &denials,
                    crate::transport::io_bridge::now_std(),
                    peer,
                    lookup,
                )
            }))?;
            bridge_handle.start_web_server(&initial.join(","))?;
            cert_task = Some(tokio::spawn(publish_cert_hashes(
                schedule,
                bridge_handle.cert_hash_publisher(),
                initial,
            )));
            // Stable readiness signal: emitted only after the :80 + :443
            // listeners are bound on tsnet. The e2e harness greps for this
            // line; production operators see it as confirmation the daemon
            // is reachable.
            tracing::info!("ghostbridge web server listening on :80 + :443");
        }

        // The bridge's own task returns `run`'s result unchanged; a second
        // task awaits it, so a panic, an error and a plain EOF are all seen
        // and published instead of vanishing with the dropped handle.
        let (io_task, io_exit) =
            spawn_supervised_io(async move { bridge.run().await.map_err(|e| e.to_string()) });

        Ok(Self {
            frame_tx,
            cert_hash,
            connected_session_count,
            feedback,
            io_exit,
            _io_task: io_task,
            _cert_task: cert_task,
            snapshot_rx,
            trace_snapshot_rx,
            diagnostics,
        })
    }

    /// Return a privacy-safe snapshot of the server's runtime diagnostics
    /// counters: the `IoBridge`'s published counters plus the connected
    /// session count. Numeric/allowlisted fields only; no hostnames, paths,
    /// user IDs or pixels.
    pub fn diagnostic_snapshot(&self) -> crate::diagnostics::DiagnosticSnapshot {
        let snapshot = self.snapshot_rx.borrow();
        let mut out = crate::diagnostics::DiagnosticSnapshot::from_bridge(
            &snapshot,
            self.connected_session_count(),
        );
        let trace = self.trace_snapshot_rx.borrow();
        out.attach_recent_traces(self.diagnostics.as_ref(), &trace);
        out
    }

    /// Number of WebTransport sessions currently connected to the server.
    ///
    /// `0` means the capture loop can safely skip capture work — nobody will
    /// consume the frame. Refreshed by the `IoBridge` event loop on every
    /// frame and on connect/disconnect events. Non-blocking; prefer
    /// [`wait_for_client`] over polling this in a sleep loop, which puts the
    /// whole poll interval between a client connecting and the first frame.
    ///
    /// [`wait_for_client`]: GhostframeServer::wait_for_client
    pub fn connected_session_count(&self) -> usize {
        *self.connected_session_count.borrow()
    }

    /// Resolve as soon as at least one WebTransport session is connected,
    /// returning how many are. Returns immediately if one already is.
    ///
    /// This is the gate a capture loop should park on while idle: it wakes on
    /// the connect event itself, so the first frame is scraped without the
    /// extra latency a poll interval would add. Only an actual change to the
    /// count wakes a waiter, so the `IoBridge`'s per-frame refresh does not.
    ///
    /// `Err(ServerShutDown)` means the `IoBridge` event loop has exited and
    /// no client can ever arrive — a terminal condition for the caller's
    /// loop, not something to retry.
    pub async fn wait_for_client(&self) -> Result<usize, ServerShutDown> {
        wait_for_nonzero(&self.connected_session_count).await
    }

    /// Resolve when the `IoBridge` event loop has ended, with the reason.
    ///
    /// Never resolves while the loop runs. A caller that awaits something
    /// the loop would otherwise unblock (a frame slot, a client) should
    /// `select!` on this so a dead server cannot strand it.
    pub async fn closed(&self) -> IoExit {
        wait_for_exit(&self.io_exit).await
    }

    /// Submit a frame to the pipeline.
    ///
    /// Returns `Err` if the channel is closed (i.e. the server has shut down).
    /// Blocks (asynchronously) if the channel buffer is full until space is
    /// available.
    pub async fn submit_frame(
        &self,
        frame: FrameSubmission,
    ) -> Result<(), mpsc::error::SendError<FrameSubmission>> {
        self.frame_tx.send(frame).await
    }

    /// Submit a frame without waiting.
    ///
    /// `make_frame` runs only when a queue slot was reserved for it, so a
    /// full queue costs no pixel copy. Returns [`TrySubmitError::Full`] when
    /// both slots are taken (nothing is kept or retried), and
    /// [`TrySubmitError::Closed`] after shutdown. Callable from any thread,
    /// with no runtime. Frames queued by concurrent callers, this method
    /// and [`submit_frame`](Self::submit_frame) alike, reach the encoder in
    /// the order they took their slot.
    pub fn try_submit_frame(
        &self,
        make_frame: impl FnOnce() -> FrameSubmission,
    ) -> Result<(), TrySubmitError> {
        try_send_with(&self.frame_tx, make_frame)
    }

    /// The mailbox for the library's per-frame compare verdicts. Records
    /// nothing until [`FeedbackSink::enable`](crate::feedback::FeedbackSink::enable).
    pub fn feedback(&self) -> &Arc<crate::feedback::FeedbackSink> {
        &self.feedback
    }

    /// Return the SHA-256 hex fingerprint of the server's TLS certificate.
    ///
    /// Pass this to the WebTransport client as the `serverCertificateHashes`
    /// value. A startup snapshot: the daemon rotates its certificate, so
    /// anything long-lived must read `/config.json` instead.
    pub fn cert_hash(&self) -> &str {
        &self.cert_hash
    }
}

/// Run `fut` (the `IoBridge` event loop) as a task and supervise it: returns
/// the supervisor's handle and the receiver [`GhostframeServer::closed`]
/// reads. Split out of [`GhostframeServer::new`], which needs a live tsnet
/// node, so the wiring is testable.
fn spawn_supervised_io<F>(fut: F) -> (tokio::task::JoinHandle<()>, watch::Receiver<Option<IoExit>>)
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let task = tokio::spawn(fut);
    let (tx, rx) = watch::channel(None);
    (tokio::spawn(supervise_io(task, tx)), rx)
}

/// Await the `IoBridge` task and publish how it ended.
///
/// Every non-`Eof` outcome is logged at error level, `Eof` at warn: either
/// way the server is gone, and the capture loop turns that into a non-zero
/// exit so the service manager restarts the daemon.
async fn supervise_io(
    task: tokio::task::JoinHandle<Result<(), String>>,
    tx: watch::Sender<Option<IoExit>>,
) {
    let exit = match task.await {
        Ok(Ok(())) => {
            tracing::warn!("IoBridge event loop ended (event stream closed)");
            IoExit::Eof
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "IoBridge event loop exited with error");
            IoExit::Error(e)
        }
        Err(join) if join.is_panic() => {
            let payload = join.into_panic();
            let msg = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_owned())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "<non-string panic>".to_owned());
            tracing::error!(panic = %msg, "IoBridge event loop panicked");
            IoExit::Panicked(msg)
        }
        Err(join) => {
            // Cancelled: only an abort on the handle does this, and nothing
            // aborts it. Still a dead server.
            tracing::error!(error = %join, "IoBridge task was cancelled");
            IoExit::Error(join.to_string())
        }
    };
    tx.send_replace(Some(exit));
}

/// Resolve once `rx` holds `Some`. A sender dropped without a value (the
/// supervisor itself died) reads as an error, never as a wait forever.
///
/// Split out from [`GhostframeServer::closed`] for the same reason as
/// [`wait_for_nonzero`]: constructing a server needs a live tsnet node.
async fn wait_for_exit(rx: &watch::Receiver<Option<IoExit>>) -> IoExit {
    let mut rx = rx.clone();
    loop {
        if let Some(exit) = rx.borrow_and_update().clone() {
            return exit;
        }
        if rx.changed().await.is_err() {
            return IoExit::Error("supervisor gone".into());
        }
    }
}

/// Keep the web server's `/config.json` hash list in step with the QUIC
/// server's certificate rotation. Sleeps until the next rotation is due
/// (never longer than an hour, so a clock step cannot strand it), then
/// republishes if the list changed. Ends when the bridge handle is gone.
async fn publish_cert_hashes(
    schedule: Arc<crate::transport::quic::CertSchedule>,
    publisher: crate::transport::ghostbridge::CertHashPublisher,
    mut last: Vec<String>,
) {
    use std::time::Duration;
    let mut rotations = schedule.subscribe_rotations();
    loop {
        // Wake on a rotation notification (which also covers a resume from
        // suspend, where a monotonic sleep would not have elapsed), or when
        // the next rotation is due, capped so nothing can strand us.
        let wait = schedule
            .until_next_rotation()
            .saturating_add(Duration::from_secs(1))
            .clamp(Duration::from_secs(1), Duration::from_secs(3600));
        tokio::select! {
            _ = rotations.changed() => {}
            _ = tokio::time::sleep(wait) => {}
        }
        let now = schedule.hashes_hex();
        if now == last {
            continue;
        }
        match publisher.publish(&now) {
            Ok(()) => {
                tracing::info!(current = %now[0], next = %now[1], "published rotated cert hashes");
                last = now;
            }
            // -1: the handle is gone, so the daemon is shutting down.
            Err(crate::transport::ghostbridge::WebServerError::Other(-1)) => return,
            Err(e) => {
                tracing::error!(error = %e, "could not publish rotated cert hashes; retrying");
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }
}

/// Resolve once `rx` holds a non-zero count, returning it.
///
/// Split out from [`GhostframeServer::wait_for_client`] so the parking
/// behaviour is unit-testable against a bare `watch` channel — constructing a
/// `GhostframeServer` needs a live tsnet node.
async fn wait_for_nonzero(rx: &watch::Receiver<usize>) -> Result<usize, ServerShutDown> {
    // Clone so we have an owned receiver whose version we may advance; the
    // caller's is never advanced, which keeps `connected_session_count()` a
    // plain non-blocking read. `borrow_and_update` reads the value and marks
    // that version seen in one step, so `changed()` below waits for something
    // strictly newer and a change landing between the two cannot be missed.
    let mut rx = rx.clone();
    loop {
        let connected = *rx.borrow_and_update();
        if connected > 0 {
            return Ok(connected);
        }
        rx.changed().await.map_err(|_| ServerShutDown)?;
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_submission_basic() {
        let sub = FrameSubmission {
            width: 1920,
            height: 1080,
            stride: 1920 * 4,
            pixels: vec![0u8; 1920 * 1080 * 4].into(),
            dmabuf_fd: None,
            timestamp_us: 0,
            content: crate::frame_damage::Content::Pixels,
            damage: FrameDamage::Unknown,
            capture_done_ns: 0,
            capture_start_ns: 0,
            input_echo: None,
        };
        assert_eq!(sub.width, 1920);
        assert_eq!(sub.pixels.len(), 1920 * 1080 * 4);
    }

    /// `after_release` is how a shutdown learns that a release it waits for
    /// has run: after the producer's own, once, and only for a buffer whose
    /// producer asked for it back.
    #[test]
    fn after_release_runs_once_behind_the_producers_release() {
        let fd = || OwnedFd::from(std::fs::File::open("/dev/null").expect("/dev/null"));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (first, second) = (order.clone(), order.clone());
        let mut wanted_back =
            DmabufFrame::new(fd()).on_release(move || first.lock().unwrap().push("release"));
        assert!(wanted_back.after_release(move || second.lock().unwrap().push("after")));
        assert!(order.lock().unwrap().is_empty());
        drop(wanted_back);
        assert_eq!(*order.lock().unwrap(), ["release", "after"]);

        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let mut never_written_again = DmabufFrame::new(fd());
        assert!(!never_written_again.after_release(move || flag.store(true, Ordering::SeqCst)));
        drop(never_written_again);
        assert!(!ran.load(Ordering::SeqCst));
    }

    // ── try_send_with: the non-blocking frame queue ──────────────────────

    #[test]
    fn try_send_with_queues_when_there_is_room() {
        let (tx, mut rx) = mpsc::channel::<u32>(2);
        assert_eq!(try_send_with(&tx, || 7), Ok(()));
        assert_eq!(try_send_with(&tx, || 8), Ok(()));
        assert_eq!(rx.try_recv(), Ok(7));
        assert_eq!(rx.try_recv(), Ok(8));
    }

    /// A full queue must not build the frame: that is the full-frame copy
    /// the compositor's thread would otherwise pay for nothing.
    #[test]
    fn try_send_with_on_a_full_queue_does_not_build_the_item() {
        let (tx, _rx) = mpsc::channel::<u32>(1);
        assert_eq!(try_send_with(&tx, || 1), Ok(()));
        let mut built = false;
        let r = try_send_with(&tx, || {
            built = true;
            2
        });
        assert_eq!(r, Err(TrySubmitError::Full));
        assert!(!built);
    }

    #[test]
    fn try_send_with_on_a_closed_queue_is_an_error_without_building() {
        let (tx, rx) = mpsc::channel::<u32>(2);
        drop(rx);
        let mut built = false;
        let r = try_send_with(&tx, || {
            built = true;
            1
        });
        assert_eq!(r, Err(TrySubmitError::Closed));
        assert!(!built);
    }

    // ── wait_for_nonzero: the capture-loop idle gate ─────────────────────

    /// A client that is already connected must not cost a park at all —
    /// otherwise every capture iteration after the first would wait for the
    /// *next* connect event, which may never come.
    #[tokio::test]
    async fn wait_for_nonzero_returns_immediately_when_already_connected() {
        let (_tx, rx) = watch::channel(3usize);
        assert_eq!(wait_for_nonzero(&rx).await, Ok(3));
    }

    /// The point of the channel: the wait resolves on the publish itself.
    ///
    /// Driven by hand with a no-op waker rather than a runtime, so the two
    /// polls pin down exactly what a poll-interval implementation got wrong:
    /// pending while the count is 0, ready on the very next poll after it
    /// changes — no timer in between, nothing to tune.
    #[test]
    fn wait_for_nonzero_is_pending_until_the_count_changes() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (tx, rx) = watch::channel(0usize);
        let mut fut = std::pin::pin!(wait_for_nonzero(&rx));
        let mut cx = Context::from_waker(Waker::noop());

        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
            "must park while no client is connected, not resolve on 0"
        );

        tx.send_replace(1);

        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(1))),
            "must be ready on the first poll after the count changes — any \
             delay here lands in full between a client connecting and the \
             first frame"
        );
    }

    /// A count that changes but stays 0 (e.g. a handshake that never
    /// completed) must not be mistaken for a client.
    #[tokio::test]
    async fn wait_for_nonzero_ignores_changes_that_stay_at_zero() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (tx, rx) = watch::channel(1usize);
        // Drop to 0, then churn without ever reaching a connected client.
        tx.send_replace(0);
        let mut fut = std::pin::pin!(wait_for_nonzero(&rx));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));

        tx.send_replace(0);
        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
            "0 -> 0 is not a client arriving"
        );

        tx.send_replace(2);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(2))));
    }

    /// With the sender gone the count can never change again, so a waiter
    /// must be told rather than parked forever. This is what lets the capture
    /// loop exit when the IoBridge event loop dies — it cannot learn that
    /// from `submit_frame`, which it never reaches while the gate is shut.
    #[tokio::test]
    async fn wait_for_nonzero_reports_shutdown_when_the_sender_is_dropped() {
        let (tx, rx) = watch::channel(0usize);
        drop(tx);
        assert_eq!(wait_for_nonzero(&rx).await, Err(ServerShutDown));
    }

    /// A sender dropped *while* a waiter is parked must wake it, not leave it
    /// parked on a channel nobody can ever write to again.
    #[tokio::test]
    async fn wait_for_nonzero_wakes_on_shutdown_mid_park() {
        let (tx, rx) = watch::channel(0usize);
        let waiter = tokio::spawn(async move { wait_for_nonzero(&rx).await });
        tokio::task::yield_now().await;
        drop(tx);
        assert_eq!(
            waiter.await.expect("waiter task panicked"),
            Err(ServerShutDown)
        );
    }

    // ── supervise_io / closed: a dead event loop is reported, not lost ───

    async fn supervised(task: tokio::task::JoinHandle<Result<(), String>>) -> IoExit {
        let (tx, rx) = watch::channel(None);
        tokio::spawn(supervise_io(task, tx));
        wait_for_exit(&rx).await
    }

    #[tokio::test]
    async fn supervise_io_reports_a_panic() {
        let task = tokio::spawn(async { panic!("boom") });
        match supervised(task).await {
            IoExit::Panicked(s) => assert!(s.contains("boom"), "{s}"),
            other => panic!("a panic must publish Panicked, got {other:?}"),
        }
        // A `String` payload (a formatted panic) is read too.
        let task = tokio::spawn(async { panic!("{}", String::from("formatted")) });
        assert_eq!(supervised(task).await, IoExit::Panicked("formatted".into()));
    }

    /// The wiring `GhostframeServer::new` uses: a future that panics reaches
    /// the receiver `closed()` reads, with nobody holding its handle.
    #[tokio::test]
    async fn spawn_supervised_io_publishes_how_the_event_loop_ended() {
        let (_sup, rx) = spawn_supervised_io(async { panic!("loop died") });
        match wait_for_exit(&rx).await {
            IoExit::Panicked(s) => assert!(s.contains("loop died"), "{s}"),
            other => panic!("expected Panicked, got {other:?}"),
        }
        let (_sup, rx) = spawn_supervised_io(async { Ok(()) });
        assert_eq!(wait_for_exit(&rx).await, IoExit::Eof);
    }

    #[tokio::test]
    async fn supervise_io_reports_eof_and_error() {
        let eof = tokio::spawn(async { Ok(()) });
        assert_eq!(supervised(eof).await, IoExit::Eof);
        let err = tokio::spawn(async { Err("x".to_owned()) });
        assert_eq!(supervised(err).await, IoExit::Error("x".into()));
    }

    /// Driven by hand with a no-op waker, as for `wait_for_nonzero`: pending
    /// while the loop runs, ready on the poll after the supervisor publishes.
    #[test]
    fn closed_resolves_when_the_supervisor_publishes() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (tx, rx) = watch::channel(None);
        let mut fut = std::pin::pin!(wait_for_exit(&rx));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
            "must stay pending while the event loop runs"
        );
        tx.send_replace(Some(IoExit::Eof));
        assert!(matches!(
            fut.as_mut().poll(&mut cx),
            Poll::Ready(IoExit::Eof)
        ));
    }

    #[tokio::test]
    async fn closed_reports_a_supervisor_that_vanished() {
        let (tx, rx) = watch::channel(None::<IoExit>);
        drop(tx);
        assert_eq!(
            wait_for_exit(&rx).await,
            IoExit::Error("supervisor gone".into())
        );
    }
}
