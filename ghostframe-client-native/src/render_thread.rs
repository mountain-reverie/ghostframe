// SPDX-License-Identifier: MIT OR Apache-2.0
//! The render thread: owns `WgpuContext` and the per-session `Renderer`.
//!
//! Kept off the net thread deliberately. `ExportRing::publish` no longer waits
//! for its blit, except with `GHOSTFRAME_BLOCKING_PUBLISH` or on a Vulkan device
//! with no exportable semaphore, where it calls
//! `device.poll(PollType::wait_indefinitely())` -- a real GPU stall, not a fast path. If that lived
//! on the same thread that owns `ClientNet`, a stall there would delay
//! ACK/NACK batching and timer-driven feedback, and much of the
//! transport stack is timing-sensitive. Splitting the threads means a GPU
//! hiccup only ever delays a frame, never the transport's own clock.
//!
//! `ghostframe_client_core::Event`s arrive over an `mpsc` channel from the
//! net thread; `RenderMsg::Release` arrives from whichever thread the
//! embedder calls `Client::release_frame` from. A batch of whatever is
//! immediately available is applied, then `flush` + `publish` run once --
//! this is the "frame boundary" the crate-level docs describe, since
//! `ClientCore` has no explicit end-of-frame event of its own to key off.
//!
//! `flush` + `publish` are further paced by a [`FrameClock`]: events are applied
//! as they arrive, but the expensive half runs at most once per display
//! interval, and the loop wakes at the deadline on its own.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ghostframe_client_core::Event as CoreEvent;
use ghostframe_client_core::trace::TracePhase;
use ghostframe_client_gpu::renderer::{Renderer, frame_fits};
use ghostframe_client_gpu::ring::PublishedFrame;
use ghostframe_client_gpu::upload_pool::{SlotAllocator, SlotRef, UploadPool};
use ghostframe_client_gpu::wgpu_ctx::WgpuContext;

use crate::DebugFrameBytes;
use crate::backlog::{CountedRx, CountedTx};
use crate::event::{ClientEvent, EventQueue};
use crate::frame_clock::{FrameClock, Pace, Presentation};
use crate::supervise::ThreadFailure;

/// Default export-ring buffer count used when [`crate::Config::n_export_buffers`]
/// is `0`. Kept here, in the caller, rather than inside `Renderer` -- the
/// renderer treats 0 as a rejected configuration (see
/// [`ghostframe_client_gpu::GpuError::NoExportBuffers`]), and it is this
/// thread's job to decide what a client that didn't specify a count gets.
const DEFAULT_EXPORT_BUFFER_COUNT: u32 = 3;

/// What the render thread tells `connect` once it has a GPU context.
pub(crate) struct GpuReady {
    /// The write side of the upload slabs, if any could be made.
    pub(crate) slots: Option<SlotAllocator>,
    /// Whether CDF 5/3 tiles are reconstructed by the GPU grid: its start-up
    /// self-test passed on this device and `GHOSTFRAME_CDF53_DECODE` does not
    /// say `cpu`. Decided once; the decode thread forwards CDF 5/3 passes
    /// undecoded when it is true and decodes them itself when it is not.
    pub(crate) cdf53_on_gpu: bool,
}

pub(crate) enum RenderMsg {
    Core(CoreEvent),
    /// A `TileReady` whose pixels the decode thread already wrote into an
    /// upload slab. Rides the same channel as [`RenderMsg::Core`], so it keeps
    /// its place among tiles, dimensions and H.264 frames.
    SlabTile {
        frame_seq: u32,
        tile_x: u16,
        tile_y: u16,
        slot: SlotRef,
    },
    Release(u32),
    /// Map a published frame's exported dmabuf and reply with its bytes.
    /// Test and diagnostic use only -- see [`crate::Client::debug_map_frame`].
    /// The render thread owns the `Renderer` (and therefore the
    /// `ExportedImage`), so this round-trips through here rather than
    /// letting the caller reach the buffer directly.
    DebugMapFrame(u32, Sender<Result<DebugFrameBytes, String>>),
    /// The H.264 decoder finished a frame after the access unit that fed it
    /// was applied. Sent from a decoder thread; see
    /// [`Renderer::set_h264_frame_ready_notify`].
    H264FramesReady,
    /// Mark the whole surface dirty and publish: the host lost what it was
    /// showing and a quiet remote screen would never resend it.
    Redraw,
    /// The host showed a frame: latch the frame clock to the display (see
    /// [`crate::frame_clock`]).
    Presentation(Presentation),
    Shutdown,
}

/// Feed the echo tracker from one core event: a FRAME_INFO's echo is held,
/// and tile content of its `frame_seq` marks it applied (the next publish
/// presents it).
/// An H.264 picture the renderer reports decoded is drawn into the surface the
/// next publish shows: mark its frame's echo applied.
fn track_h264_results(
    echoes: &mut ghostframe_client_core::echo::EchoTracker,
    results: &[(u32, ghostframe_client_core::H264Outcome)],
    trace_epoch: Option<u64>,
) {
    for (frame_seq, outcome) in results {
        if *outcome == ghostframe_client_core::H264Outcome::Decoded {
            match trace_epoch {
                Some(epoch) => echoes.content_applied_in_epoch(*frame_seq, epoch),
                None => echoes.content_applied(*frame_seq),
            }
        }
    }
}

fn track_echo(
    echoes: &mut ghostframe_client_core::echo::EchoTracker,
    ev: &CoreEvent,
    trace_epoch: Option<u64>,
) {
    match ev {
        CoreEvent::InputEcho(e) => echoes.note(*e),
        CoreEvent::TileReady { frame_seq, .. } | CoreEvent::TilePayload { frame_seq, .. } => {
            match trace_epoch {
                Some(epoch) => echoes.content_applied_in_epoch(*frame_seq, epoch),
                None => echoes.content_applied(*frame_seq),
            }
        }
        // H.264 content counts when the picture is decoded (`track_h264_results`),
        // not when the access unit is handed over: that publish still shows the
        // previous picture.
        CoreEvent::NeedsH264 { .. }
        | CoreEvent::FrameDimensions { .. }
        | CoreEvent::PaletteUpdated { .. }
        | CoreEvent::DecodeError { .. }
        | CoreEvent::Evicted { .. } => {}
    }
}

/// Handle a [`RenderMsg::DebugMapFrame`]: look up the exported buffer, map
/// it, and reply. Never panics on a bad `buffer_id` or an unconstructed
/// renderer -- errors are reported to the caller instead, since this is a
/// debug path a test may call before the first frame exists.
fn handle_debug_map_frame(
    renderer: &Option<Renderer>,
    buffer_id: u32,
) -> Result<DebugFrameBytes, String> {
    let renderer = renderer
        .as_ref()
        .ok_or_else(|| "renderer not yet constructed (no frame published yet)".to_string())?;
    let exported = renderer.export_buffer(buffer_id);
    let plane = exported
        .planes
        .first()
        .copied()
        .ok_or_else(|| "exported image has no plane layout".to_string())?;
    let bytes = exported.map_read().map_err(|e| e.to_string())?;
    Ok(DebugFrameBytes {
        bytes,
        stride: plane.stride,
        offset: plane.offset,
        width: exported.width,
        height: exported.height,
    })
}

/// Withdraw a published frame the host has not acquired, releasing its buffer
/// back to the ring.
///
/// The `published` slot holds the LATEST frame only. Publishing over a frame
/// the host never acquired drops its `PublishedFrame` on the floor, but the
/// ring still counts that buffer `in_flight` and only `release` clears it --
/// and the host will never release a frame it was never handed. Each such
/// overwrite therefore leaked one export buffer for good, until a host that
/// presents slower than the server sends starved the ring (`publish` returning
/// `None` forever).
///
/// Also run before a `FrameDimensions` resize: the unacquired frame names a
/// buffer from the old ring, and handing out its fd afterwards is a
/// use-after-close.
fn withdraw_unacquired(published: &Mutex<Option<PublishedFrame>>, renderer: &mut Option<Renderer>) {
    let stale = published.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let (Some(pf), Some(r)) = (stale, renderer.as_mut()) {
        r.withdraw_frame(pf.frame_id);
    }
}

fn make_trace_hook(
    diagnostics: &crate::DiagnosticsHandle,
    clock_base: Instant,
    expected_epoch: u64,
) -> Box<dyn FnMut(TracePhase)> {
    let diagnostics = diagnostics.clone();
    Box::new(move |phase| {
        if !diagnostics.is_trace_capturing_fast() || diagnostics.trace_epoch() != expected_epoch {
            return;
        }
        let at_us = Instant::now()
            .saturating_duration_since(clock_base)
            .as_micros()
            .min(u128::from(u64::MAX)) as u64;
        diagnostics.apply_trace_phase_if_epoch(phase, at_us, expected_epoch);
    })
}

/// Keep the renderer's trace hook in step with the capture flag and epoch.
/// A new capture window -- off/on, or a ring reset -- bumps the epoch, so the
/// hook is replaced and the renderer forgets any frame armed under the old
/// window. `installed_epoch` is the single record of what was last installed
/// (None: no hook), shared with lazy renderer creation.
fn sync_trace_hook(
    renderer: &mut Renderer,
    diagnostics: &crate::DiagnosticsHandle,
    clock_base: Instant,
    installed_epoch: &std::cell::Cell<Option<u64>>,
) {
    let desired = diagnostics
        .is_trace_capturing_fast()
        .then(|| diagnostics.trace_epoch());
    if installed_epoch.get() == desired {
        return;
    }
    match desired {
        Some(epoch) => {
            renderer.set_trace_hook(Some(make_trace_hook(diagnostics, clock_base, epoch)), epoch)
        }
        None => renderer.set_trace_hook(None, 0),
    }
    installed_epoch.set(desired);
}

/// What [`handle_core_event`] reads but never changes: the thread's context
/// and the settings `Renderer::new` is built from. Built once, before the
/// loop, from locals of [`run`] that are dropped in their own order (this holds
/// only shared references, so it changes none of that).
struct CoreEventEnv<'a> {
    ctx: &'a WgpuContext,
    queue: &'a EventQueue,
    published: &'a Mutex<Option<PublishedFrame>>,
    diagnostics: &'a crate::DiagnosticsHandle,
    export_buffers: usize,
    host_visible: bool,
    preferred_modifiers: &'a [u64],
    open_h264_eagerly: bool,
    self_tx: &'a CountedTx<RenderMsg>,
    pool: Option<&'a UploadPool>,
    /// Framebuffer dump settings handed to each new renderer.
    dump: &'a ghostframe_client_gpu::config::DumpConfig,
    clock_base: Instant,
    /// Capture epoch of the renderer's installed trace hook (None: no hook).
    trace_hook_epoch: &'a std::cell::Cell<Option<u64>>,
}

/// Route one core event to the renderer, lazily constructing it on the
/// first `FrameDimensions` (the earliest point at which a size is known).
/// Returns whether a render-worthy change happened, i.e. whether
/// `flush`+`publish` are worth running this batch.
fn handle_core_event(
    env: &CoreEventEnv<'_>,
    renderer: &mut Option<Renderer>,
    cdf53_gpu: &mut Option<Cdf53Setup>,
    ev: CoreEvent,
) -> bool {
    let CoreEventEnv {
        ctx,
        queue,
        published,
        diagnostics,
        export_buffers,
        host_visible,
        preferred_modifiers,
        open_h264_eagerly,
        self_tx,
        pool,
        dump,
        clock_base,
        trace_hook_epoch,
    } = *env;
    // A bigger frame needs a bigger pool. Before the renderer sees the event:
    // the decode thread has already been decoding the new size's tiles.
    //
    // Not for a size the renderer is about to refuse (outside the wire bound or
    // beyond this GPU's texture limit): the slabs would be grown, and their
    // failure warned about, for a picture that is then turned down.
    if let (CoreEvent::FrameDimensions { width, height }, Some(pool)) = (&ev, pool) {
        if !frame_fits(*width, *height, ctx.max_frame_dimension()) {
            tracing::debug!(
                width,
                height,
                "frame size refused below; upload pool left alone"
            );
        } else if let Err(e) = pool.ensure_for(ctx, *width, *height) {
            tracing::warn!(error = %e, "could not grow the upload pool; extra tiles use Vecs");
        }
    }
    if renderer.is_none() {
        let CoreEvent::FrameDimensions { width, height } = &ev else {
            tracing::warn!(
                ?ev,
                "core event before the first FrameDimensions; renderer not \
                 yet constructed, dropping"
            );
            return false;
        };
        match Renderer::new(
            ctx,
            *width,
            *height,
            export_buffers,
            preferred_modifiers,
            host_visible,
            open_h264_eagerly,
        ) {
            Ok(mut r) => {
                r.set_dump(dump.clone());
                // A Sender into this thread's own channel, held by the decoder,
                // so `rx.recv()` cannot end by every Sender dropping while the
                // renderer lives. It does not need to: the loop ends on the
                // explicit `RenderMsg::Shutdown` the client always sends.
                let tx = self_tx.clone();
                r.set_h264_frame_ready_notify(Arc::new(move || {
                    // A send error means the loop has already exited.
                    let _ = tx.send(RenderMsg::H264FramesReady);
                }));
                if let Some(pool) = pool {
                    r.attach_upload_pool(ctx, pool);
                }
                // The grid that passed the start-up probe, handed over once.
                if let Some(setup) = cdf53_gpu.take() {
                    r.enable_cdf53_gpu_with(ctx, setup.probed, setup.max_tiles);
                }
                sync_trace_hook(&mut r, diagnostics, clock_base, trace_hook_epoch);
                *renderer = Some(r);
            }
            Err(e) => {
                let message = format!("renderer init failed: {e}");
                diagnostics.note_error(&message);
                queue.push(ClientEvent::Error { message });
                return false;
            }
        }
        // `Renderer::new` already sized the framebuffer/ring to this
        // event's dimensions; there is nothing further to apply from it.
        return true;
    }
    if matches!(ev, CoreEvent::FrameDimensions { .. }) {
        withdraw_unacquired(published, renderer);
    }
    if let Err(e) = renderer
        .as_mut()
        .expect("renderer.is_none() handled above")
        .apply_event(ctx, ev)
    {
        let message = format!("renderer failed applying event: {e}");
        diagnostics.note_error(&message);
        queue.push(ClientEvent::Error { message });
        return false;
    }
    true
}

/// Route one slab tile to the renderer. Returns whether it was taken.
///
/// A tile that cannot be drawn (no renderer yet, no pool attached) still holds
/// a slot the decode thread issued, so it is handed back at once: dropping it
/// silently would pin its slab until the pool is gone.
fn handle_slab_tile(
    renderer: &mut Option<Renderer>,
    pool: Option<&UploadPool>,
    frame_seq: u32,
    tile_x: u16,
    tile_y: u16,
    slot: SlotRef,
) -> bool {
    let taken = renderer
        .as_mut()
        .is_some_and(|r| r.apply_slot_tile(frame_seq, tile_x, tile_y, slot));
    if !taken && let Some(pool) = pool {
        let mut counts = vec![0u32; pool.slab_count()];
        counts[slot.slab()] = 1;
        pool.retire_now(&counts);
    }
    taken
}

/// Why the render thread must stop for the GPU's sake, if it must: the device
/// reported its loss (`lost`, from [`WgpuContext::lost`]), or the flush failed
/// with [`ghostframe_client_gpu::GpuError::DeviceLost`]. Anything else is an
/// error to report and carry on from.
fn gpu_failure(
    lost: Option<String>,
    flushed: Result<(), &ghostframe_client_gpu::GpuError>,
) -> Option<String> {
    if lost.is_some() {
        return lost;
    }
    match flushed {
        Err(ghostframe_client_gpu::GpuError::DeviceLost(why)) => Some(why.clone()),
        _ => None,
    }
}

/// The message for the uncaptured wgpu errors since `reported` of them were
/// last passed on, out of `total`: the first one not yet reported, as far as
/// the device kept it (`kept` holds the first few only). `None` when there is
/// nothing new.
fn uncaptured_report(total: u64, reported: u64, kept: &[String]) -> Option<String> {
    if total <= reported {
        return None;
    }
    let new = total - reported;
    // The device keeps only its first few messages. Past them there is no
    // message for this error; saying so beats naming an older, different one.
    let first_new = kept.get(reported as usize).map_or(
        "(details not kept; see the log at debug level)",
        String::as_str,
    );
    Some(if new == 1 {
        format!("gpu error: {first_new}")
    } else {
        format!("gpu error: {first_new} (and {} more)", new - 1)
    })
}

/// Answer [`RenderMsg::Redraw`]: re-damage everything. `true` when a publish
/// is due, i.e. there is a renderer to publish from.
fn redraw(renderer: &mut Option<Renderer>) -> bool {
    match renderer.as_mut() {
        Some(r) => {
            r.mark_all_dirty();
            true
        }
        None => false,
    }
}

/// Answer [`RenderMsg::H264FramesReady`]: blit what the decoder finished.
/// `true` when a publish is due -- including on an error, so the batch's
/// `flush` meets and reports it the usual way rather than this reporting it
/// a second time.
fn poll_h264(ctx: &WgpuContext, renderer: &mut Option<Renderer>) -> bool {
    let Some(r) = renderer.as_mut() else {
        return false;
    };
    match r.poll_h264(ctx) {
        Ok(drew) => drew,
        Err(e) => {
            tracing::warn!(error = %e, "H.264 late-frame blit failed");
            true
        }
    }
}

/// Dump the EXPORTED dmabuf's own pixels when `GHOSTFRAME_CLIENT_DUMP_EXPORT`
/// names a path prefix, up to `GHOSTFRAME_CLIENT_DUMP_COUNT` times.
///
/// The counterpart to the framebuffer dump, and the pair is the point. The
/// framebuffer dump reads through wgpu and so says whether *rendering* is
/// right; this reads the buffer the window actually imports, and so says
/// whether what leaves the client matches what it drew. Between them:
///
/// - framebuffer full, export full  -> the client is correct end to end and a
///   wrong window is the consumer's import or present path.
/// - framebuffer full, export partial -> the export ring's damage blit is
///   losing content, and the window is faithfully showing a bad buffer.
///
/// Only possible because the GLES export is LINEAR (see `export_gles.rs`);
/// `map_read` refuses a tiled or compressed buffer rather than returning
/// plausible garbage.
fn maybe_dump_export(
    renderer: &Renderer,
    pf: &PublishedFrame,
    written: &mut u64,
    dump: &ghostframe_client_gpu::config::DumpConfig,
) {
    let Some(prefix) = dump.export_prefix.as_deref() else {
        return;
    };
    // `GHOSTFRAME_CLIENT_DUMP_EVERY=n` samples every nth publish instead,
    // overwriting `<prefix>.latest.ppm`. A fixed count always lands in the
    // opening paint -- a server's first second is thousands of tiles -- so it
    // cannot answer "what does a buffer hold once things have settled", which
    // is a different question and the one that matters for a steady-state
    // artefact.
    let n = *written;
    *written += 1;
    if !dump.should_dump(n) {
        return;
    }

    let exported = renderer.export_buffer(pf.buffer_id);
    let bytes = match exported.map_read() {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "export dump failed");
            return;
        }
    };
    let (w, h) = (exported.width, exported.height);
    let stride = exported.planes.first().map(|p| p.stride).unwrap_or(0) as usize;
    if stride == 0 {
        tracing::warn!("export dump: plane 0 has no stride");
        return;
    }

    let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
    let mut non_black = 0usize;
    for y in 0..h as usize {
        let row = &bytes[y * stride..y * stride + w as usize * 4];
        for px in row.chunks_exact(4) {
            if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                non_black += 1;
            }
            ppm.extend_from_slice(&px[..3]);
        }
    }

    let path = if dump.every > 0 {
        format!("{prefix}.latest.ppm")
    } else {
        format!("{prefix}.{n}.ppm")
    };
    match std::fs::write(&path, &ppm) {
        Ok(()) => tracing::info!(
            path = %path,
            publish_n = n,
            buffer_id = pf.buffer_id,
            frame_id = pf.frame_id,
            damage_rects = pf.damage.len(),
            non_black_px = non_black,
            total_px = w as usize * h as usize,
            "dumped the EXPORTED dmabuf (what the window imports)"
        ),
        Err(e) => tracing::warn!(path = %path, error = %e, "export dump write failed"),
    }
}

/// Rolling tally of what the render thread is actually being handed.
///
/// `ghostframe-client-net` and `ghostframe-client-core` carry no tracing at
/// all, so before this there was no way to tell "the server is sending nothing"
/// apart from "tiles arrive and decode to nothing" -- and those need completely
/// different fixes. A black window looks identical either way.
///
/// Logged as one line per second rather than per event: at 60fps with a full
/// tile grid, per-event logging is both a flood and a measurable cost on a
/// weak CPU, which is the machine this instrumentation exists for.
#[derive(Default)]
struct EventTally {
    tile_ready: u64,
    /// Of `tile_ready`, the tiles that arrived in an upload slab. Their pixels
    /// are not scanned for `tile_ready_nonblack`: reading them back from
    /// write-combined memory on the render thread would cost more than the
    /// path saves, and only to feed a debug line.
    tile_slab: u64,
    /// `TileReady` tiles carrying at least one non-black pixel.
    ///
    /// Distinguishes the two explanations for a black framebuffer that no
    /// amount of GPU-side logging can separate: the upload path is broken, or
    /// the server is faithfully sending a black desktop (a headless Xorg whose
    /// WM never started is genuinely black, and the encoder has no opinion
    /// about that). If this is 0 while `tile_ready` is in the thousands, the
    /// client is working and the remote screen is blank.
    tile_ready_nonblack: u64,
    /// Whether `record` scans each `TileReady` for non-black pixels. That is
    /// a pass over every tile's bytes on the render thread, and the result
    /// only reaches the debug-level summary, so it runs only when that level
    /// was enabled when the tally was built.
    scan_nonblack: bool,
    tile_payload: u64,
    frame_dimensions: u64,
    needs_h264: u64,
    decode_error: u64,
    /// Tiles the GPU rejected after decode (see `Renderer::take_decode_errors`).
    gpu_decode_errors: u64,
    palette_updated: u64,
    other: u64,
    publishes: u64,
    /// `publish` calls that returned `None` because every export buffer was
    /// still in flight. Paired with `releases`, this says whether the ring is
    /// starved and, if so, which side stopped: no releases means the consumer
    /// is not presenting; releases without publishes means something else.
    publish_starved: u64,
    releases: u64,
}

impl EventTally {
    fn new() -> Self {
        Self::with_scan(tracing::enabled!(tracing::Level::DEBUG))
    }

    fn with_scan(scan_nonblack: bool) -> Self {
        EventTally {
            scan_nonblack,
            ..Self::default()
        }
    }

    fn record(&mut self, ev: &ghostframe_client_core::Event) {
        use ghostframe_client_core::Event as E;
        match ev {
            E::TileReady { rgba, .. } => {
                self.tile_ready += 1;
                if self.scan_nonblack
                    && rgba
                        .chunks_exact(4)
                        .any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
                {
                    self.tile_ready_nonblack += 1;
                }
            }
            E::TilePayload { .. } => self.tile_payload += 1,
            E::FrameDimensions { .. } => self.frame_dimensions += 1,
            E::NeedsH264 { .. } => self.needs_h264 += 1,
            E::DecodeError { .. } => self.decode_error += 1,
            E::PaletteUpdated { .. } => self.palette_updated += 1,
            _ => self.other += 1,
        }
    }

    fn total(&self) -> u64 {
        self.tile_ready
            + self.tile_payload
            + self.frame_dimensions
            + self.needs_h264
            + self.decode_error
            + self.palette_updated
            + self.other
    }

    /// Emit and reset. `total() == 0` is the interesting case, not the boring
    /// one, so it is logged too -- "the client received nothing for a second"
    /// is precisely the fact a silent log would hide.
    fn flush_log(&mut self) {
        tracing::debug!(
            events = self.total(),
            tile_ready = self.tile_ready,
            tile_slab = self.tile_slab,
            tile_ready_nonblack = self.tile_ready_nonblack,
            tile_payload = self.tile_payload,
            frame_dimensions = self.frame_dimensions,
            needs_h264 = self.needs_h264,
            decode_error = self.decode_error,
            gpu_decode_errors = self.gpu_decode_errors,
            palette_updated = self.palette_updated,
            other = self.other,
            publishes = self.publishes,
            publish_starved = self.publish_starved,
            releases = self.releases,
            "render thread: 1s summary"
        );
        *self = Self::with_scan(self.scan_nonblack);
    }
}

/// How the render thread tells the net thread what the decoder did with an
/// H.264 access unit (`frame_seq`, outcome).
pub(crate) type ResultSink = Box<dyn Fn(u32, ghostframe_client_core::H264Outcome) + Send>;

/// A GPU CDF 5/3 grid that passed the start-up probe, waiting for the renderer.
pub(crate) struct Cdf53Setup {
    probed: ghostframe_client_gpu::pipelines::cdf53_grid::Probed,
    /// Most tiles one submit may carry.
    max_tiles: usize,
}

/// Where CDF 5/3 tiles are reconstructed, decided once per context:
/// `GHOSTFRAME_CDF53_DECODE=cpu` says the CPU; otherwise the GPU grid, if it
/// builds and its probe passes on this device. The reconstruct shader is
/// sensitive to register allocation on panfrost -- a build that tips over it
/// silently writes nothing -- so it is not trusted until it has drawn known
/// tiles correctly; and a pipeline that fails to build comes back as an error
/// here, not a panic. The probe also times a 256-tile dispatch, from which the
/// renderer sizes a flush's share of tiles (a Mali is ~10x slower than a
/// desktop GPU).
///
/// The cap on tiles per submit is a watchdog matter: panfrost/GL kills a job
/// after ~500 ms, so GL keeps the 1000-tile cap; Vulkan drivers need none
/// below the dispatch limit.
fn choose_cdf53_decode(
    ctx: &WgpuContext,
    mode: ghostframe_client_gpu::config::Cdf53Decode,
) -> Option<Cdf53Setup> {
    use ghostframe_client_gpu::config::Cdf53Decode;
    if mode == Cdf53Decode::Cpu {
        tracing::info!(
            "CDF 5/3 decode on the CPU (the embedder asked for it; GHOSTFRAME_CDF53_DECODE=cpu)"
        );
        return None;
    }
    match ghostframe_client_gpu::pipelines::cdf53_grid::probe(&ctx.device, &ctx.queue) {
        Ok(probed) => {
            let gl = ctx.is_gl();
            tracing::info!(
                us_per_tile_k14 = probed.us_per_tile_k14,
                gl,
                "CDF 5/3 decode on the GPU (self-test passed)"
            );
            Some(Cdf53Setup {
                probed,
                max_tiles: if gl { 1000 } else { 60_000 },
            })
        }
        Err(e) => {
            tracing::warn!(error = %e, "CDF 5/3 GPU probe failed; decoding on the CPU");
            None
        }
    }
}

/// Build the GPU context *on this thread*, then run the render loop.
///
/// The context is constructed here rather than by the caller because a GL
/// context is current per-thread: `WgpuContext` records the thread that
/// created it and asserts on it (see `wgpu_ctx.rs`'s `assert_render_thread`),
/// and on the GLES backend using it from another thread is undefined
/// behaviour that merely happens to work sometimes. Constructing it on the
/// caller's thread and moving it here panicked this thread at the first
/// export -- a black window, because nothing else is wrong enough to fail
/// loudly.
///
/// `ready` carries the construction result back so `Client::connect` can
/// still report "no adapter" / "cannot export" synchronously, which is why
/// the caller built it in the first place. The caller blocks on it, so the
/// error surfaces from `connect` exactly as before; only the thread it is
/// built on changed.
/// Empties the `published` slot when the render loop ends, however it ends.
///
/// The slot holds a `PublishedFrame` naming a dmabuf fd the renderer's export
/// ring owns. When the render thread dies (a panic unwinds it, dropping the
/// ring and closing every fd) a host that still has a `FrameReady` queued
/// would `acquire_frame` a dead -- or already reused -- fd number. Declared
/// after the renderer, so it drops, and clears, first.
struct ClearPublishedOnExit(Arc<Mutex<Option<PublishedFrame>>>);

impl Drop for ClearPublishedOnExit {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// Everything [`run`] is started with.
pub(crate) struct RenderThreadArgs {
    /// Carries the GPU construction result back to `Client::connect`.
    pub ready: Sender<Result<GpuReady, crate::ClientError>>,
    pub rx: CountedRx<RenderMsg>,
    pub queue: Arc<EventQueue>,
    pub published: Arc<Mutex<Option<PublishedFrame>>>,
    /// Always-on diagnostics counters/events updated on successful publishes
    /// and errors.
    pub diagnostics: crate::DiagnosticsHandle,
    /// `0` means "the embedder didn't specify a count".
    pub export_buffers: u32,
    pub host_visible: bool,
    pub preferred_modifiers: Vec<u64>,
    pub open_h264_eagerly: bool,
    pub result_sink: ResultSink,
    /// A `Sender` into `rx`, for the H.264 decoder's notify.
    pub self_tx: CountedTx<RenderMsg>,
    pub frame_interval: std::time::Duration,
    /// The host's last reported presentation, if it reported one before this
    /// session started; later ones arrive as [`RenderMsg::Presentation`].
    pub presentation: Option<Presentation>,
    /// The instant the session clock reads zero: the clock INPUT is stamped
    /// from, which an echoed input's latency is measured against.
    pub clock_base: Instant,
    /// The embedder's GPU knobs. This thread reads no environment.
    pub gpu: ghostframe_client_gpu::config::GpuOptions,
}

/// `Err` is a failure the supervisor reports as the session's end: the GPU
/// device was lost. A normal end (shutdown, every sender gone) is `Ok`, and so
/// is a context that never came up: that reaches `connect` through `ready`.
pub(crate) fn run(args: RenderThreadArgs) -> Result<(), ThreadFailure> {
    // On this thread, which is the one that will own it (see
    // `WgpuContext::assert_render_thread`).
    let ctx = WgpuContext::new_with(&args.gpu.publish);
    run_with_context(args, ctx)
}

/// [`run`] with the GPU context already made, or the error making it gave.
/// Split out so a test can hand the loop a device in a state `new` never
/// produces (one that has already reported its loss).
fn run_with_context(
    args: RenderThreadArgs,
    ctx: Result<WgpuContext, ghostframe_client_gpu::GpuError>,
) -> Result<(), ThreadFailure> {
    let RenderThreadArgs {
        ready,
        rx,
        queue,
        published,
        diagnostics,
        export_buffers,
        host_visible,
        preferred_modifiers,
        open_h264_eagerly,
        result_sink,
        self_tx,
        frame_interval,
        presentation,
        clock_base,
        gpu,
    } = args;
    let ctx = match ctx {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = ready.send(Err(crate::ClientError::Gpu(e)));
            return Ok(());
        }
    };
    // The upload slabs. They belong to the GPU context, not to a session's
    // renderer, so a renderer replaced mid-run keeps drawing from the same
    // pool; the decode thread gets the write side with the readiness message.
    // A backend that cannot make them is not an error -- tiles then travel as
    // `Vec`s, exactly as before.
    let (upload_pool, slot_allocator) = if gpu.upload.slabs_disabled {
        tracing::info!(
            "upload slabs disabled (the embedder asked for it; GHOSTFRAME_NO_UPLOAD_SLABS)"
        );
        (None, None)
    } else {
        match UploadPool::new(&ctx) {
            Ok((pool, alloc)) => (Some(pool), Some(alloc)),
            Err(e) => {
                tracing::warn!(error = %e, "upload slabs unavailable; tiles travel as Vecs");
                (None, None)
            }
        }
    };
    let mut cdf53_gpu = choose_cdf53_decode(&ctx, gpu.cdf53);
    let cdf53_on_gpu = cdf53_gpu.is_some();
    // Ignore a send failure: it only means `connect` gave up first, and there
    // is nothing useful to do about it here.
    let _ = ready.send(Ok(GpuReady {
        slots: slot_allocator,
        cdf53_on_gpu,
    }));
    let mut renderer: Option<Renderer> = None;
    // AFTER `renderer`: locals drop in reverse order, so this clears the slot
    // before the renderer closes the fds it names.
    let _clear_published = ClearPublishedOnExit(Arc::clone(&published));
    let mut tally = EventTally::new();
    let mut export_dumps: u64 = 0;
    let mut flush_error_reported = false;
    // Uncaptured wgpu errors already passed on to the host.
    let mut uncaptured_reported: u64 = 0;
    // A publish was due but every export buffer was held. Nothing will make
    // the host's picture current on a quiet screen until a buffer comes back,
    // so the next `Release` must trigger the publish that was skipped.
    let mut publish_pending = false;
    let mut clock = FrameClock::new(frame_interval);
    if let Some(p) = presentation {
        clock.set_presentation(p);
    }
    // Echoed inputs waiting for their frame's content to reach a publish.
    let mut echoes = ghostframe_client_core::echo::EchoTracker::default();
    // Events were applied (or a publish was retried) and `flush` + `publish`
    // have not run for them yet because the clock said wait.
    let mut render_due = false;
    let mut wake_at: Option<Instant> = None;
    let dump_cfg = gpu.dump;
    let mut last_summary = Instant::now();
    // `0` means "the embedder didn't specify a count"; a `Renderer` with
    // zero export buffers is a rejected config (it could never publish a
    // frame), so this thread -- not the renderer -- decides what "didn't
    // specify" defaults to.
    let export_buffers = if export_buffers == 0 {
        DEFAULT_EXPORT_BUFFER_COUNT as usize
    } else {
        export_buffers as usize
    };
    let trace_hook_epoch = std::cell::Cell::new(None);
    let env = CoreEventEnv {
        ctx: &ctx,
        queue: &queue,
        published: &published,
        diagnostics: &diagnostics,
        export_buffers,
        host_visible,
        preferred_modifiers: &preferred_modifiers,
        open_h264_eagerly,
        self_tx: &self_tx,
        pool: upload_pool.as_ref(),
        dump: &dump_cfg,
        clock_base,
        trace_hook_epoch: &trace_hook_epoch,
    };

    loop {
        // While a render is deferred, wake at its deadline even if nothing
        // arrives; otherwise block as before.
        let first = match wake_at {
            Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                Ok(m) => Some(m),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                // Every `Sender` was dropped.
                Err(_) => break,
            },
        };
        if let Some(r) = renderer.as_mut() {
            sync_trace_hook(r, &diagnostics, clock_base, &trace_hook_epoch);
        }
        // The device reported its loss (a failed poll records it, so does the
        // driver's own callback). Checked here, before any message is handled,
        // so it ends the session even while there is no renderer to flush and
        // while the pace clock keeps deferring one.
        if let Some(why) = gpu_failure(ctx.lost(), Ok(())) {
            return Err(ThreadFailure::Gpu(why));
        }
        let mut got_event = false;
        let mut released = false;
        let mut shutdown = false;

        if let Some(first) = first {
            match first {
                RenderMsg::Shutdown => break,
                RenderMsg::Release(id) => {
                    released = true;
                    tally.releases += 1;
                    if let Some(r) = renderer.as_mut() {
                        r.release(id);
                    }
                }
                RenderMsg::Core(ev) => {
                    tally.record(&ev);
                    let trace_epoch = diagnostics
                        .is_trace_capturing_fast()
                        .then(|| diagnostics.trace_epoch());
                    track_echo(&mut echoes, &ev, trace_epoch);
                    got_event |= handle_core_event(&env, &mut renderer, &mut cdf53_gpu, ev);
                }
                RenderMsg::SlabTile {
                    frame_seq,
                    tile_x,
                    tile_y,
                    slot,
                } => {
                    tally.tile_ready += 1;
                    tally.tile_slab += 1;
                    if diagnostics.is_trace_capturing_fast() {
                        echoes.content_applied_in_epoch(frame_seq, diagnostics.trace_epoch());
                    } else {
                        echoes.content_applied(frame_seq);
                    }
                    got_event |= handle_slab_tile(
                        &mut renderer,
                        upload_pool.as_ref(),
                        frame_seq,
                        tile_x,
                        tile_y,
                        slot,
                    );
                }
                RenderMsg::DebugMapFrame(buffer_id, reply) => {
                    let _ = reply.send(handle_debug_map_frame(&renderer, buffer_id));
                }
                RenderMsg::H264FramesReady => {
                    got_event |= poll_h264(&ctx, &mut renderer);
                }
                RenderMsg::Redraw => {
                    got_event |= redraw(&mut renderer);
                }
                RenderMsg::Presentation(p) => clock.set_presentation(p),
            }
        }

        // Drain what is already queued without blocking, so a burst lands in
        // one render pass instead of one per message -- but BOUNDED.
        //
        // An unbounded drain is a starvation hazard: `try_recv` only stops when
        // the channel is momentarily empty, and every event here costs render
        // thread time (and the flush GPU work), so against a producer faster
        // than the consumer there is no guaranteed bound on how long `flush`
        // and `publish` below are deferred. The cap is one screen's worth of
        // tiles at 1080p (60x34 = 2040, rounded up), which makes the invariant
        // easy to state: never apply more than a full frame's tiles before the
        // clock is consulted again. The bound on how long `flush` and `publish`
        // are deferred is therefore time -- one frame interval (two while the
        // host holds the last frame) plus at most one drain -- not a batch
        // size. On a machine that keeps up, the channel empties first and this
        // never binds.
        //
        // Do NOT read this as the fix for a low frame rate -- it was tried as
        // exactly that and measured not to be: on a Pinebook Pro the rate was
        // ~3 publishes/sec before and after; capping the drain only changed
        // the batch size. The cost was per-tile `write_texture` calls, since
        // replaced by `Renderer::upload_pending_rgba`'s batching (one call per
        // large rectangle, one compute dispatch for all other tiles).
        const MAX_DRAIN: usize = 2048;
        let mut drained = 0usize;
        while drained < MAX_DRAIN {
            drained += 1;
            match rx.try_recv() {
                Ok(RenderMsg::Shutdown) => {
                    shutdown = true;
                    break;
                }
                Ok(RenderMsg::Release(id)) => {
                    released = true;
                    tally.releases += 1;
                    if let Some(r) = renderer.as_mut() {
                        r.release(id);
                    }
                }
                Ok(RenderMsg::Core(ev)) => {
                    tally.record(&ev);
                    let trace_epoch = diagnostics
                        .is_trace_capturing_fast()
                        .then(|| diagnostics.trace_epoch());
                    track_echo(&mut echoes, &ev, trace_epoch);
                    got_event |= handle_core_event(&env, &mut renderer, &mut cdf53_gpu, ev);
                }
                Ok(RenderMsg::SlabTile {
                    frame_seq,
                    tile_x,
                    tile_y,
                    slot,
                }) => {
                    tally.tile_ready += 1;
                    tally.tile_slab += 1;
                    if diagnostics.is_trace_capturing_fast() {
                        echoes.content_applied_in_epoch(frame_seq, diagnostics.trace_epoch());
                    } else {
                        echoes.content_applied(frame_seq);
                    }
                    got_event |= handle_slab_tile(
                        &mut renderer,
                        upload_pool.as_ref(),
                        frame_seq,
                        tile_x,
                        tile_y,
                        slot,
                    );
                }
                Ok(RenderMsg::DebugMapFrame(buffer_id, reply)) => {
                    let _ = reply.send(handle_debug_map_frame(&renderer, buffer_id));
                }
                Ok(RenderMsg::H264FramesReady) => {
                    got_event |= poll_h264(&ctx, &mut renderer);
                }
                Ok(RenderMsg::Redraw) => {
                    got_event |= redraw(&mut renderer);
                }
                Ok(RenderMsg::Presentation(p)) => clock.set_presentation(p),
                Err(_) => break,
            }
        }

        // What the decoder did with this batch's H.264 access units goes back
        // to the core: the gate, the frame ack, and (after a decode error)
        // the IDR request all hang off it.
        if let Some(r) = renderer.as_mut() {
            let results = r.take_h264_results();
            let trace_epoch = diagnostics
                .is_trace_capturing_fast()
                .then(|| diagnostics.trace_epoch());
            track_h264_results(&mut echoes, &results, trace_epoch);
            for (frame_seq, outcome) in results {
                result_sink(frame_seq, outcome);
            }
        }

        render_due |= got_event || (released && publish_pending);
        let woke_for = wake_at.take();
        let mut run_render = false;
        if render_due {
            let pace_now = Instant::now();
            let unacquired = published
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            match clock.decide(pace_now, unacquired, woke_for) {
                Pace::Now => {
                    clock.attempted(pace_now, woke_for);
                    render_due = false;
                    run_render = true;
                }
                Pace::WaitUntil(t) => wake_at = Some(t),
            }
        }
        if run_render {
            // The slot is latest-wins: whatever the host has not picked up is
            // superseded by what we publish next. Release it first, so its
            // buffer is free for this very publish.
            withdraw_unacquired(&published, &mut renderer);
            if let Some(r) = renderer.as_mut() {
                // Flush and publish in one GPU submit: the export blit is
                // recorded into the flush's own command encoder.
                let flushed = r.flush_and_publish(&ctx);
                // A lost device is the one GPU error that ends the session:
                // every later poll and submit fails. Before the generic report
                // below, which would otherwise name it a flush error and go on.
                if let Some(why) = gpu_failure(ctx.lost(), flushed.as_ref().map(|_| ())) {
                    return Err(ThreadFailure::Gpu(why));
                }
                if let Err(e) = &flushed {
                    // E.g. device loss while waiting on the GPU. Report it
                    // (once: a device that keeps failing would otherwise push
                    // one error per frame) and skip this publish rather than
                    // panic the thread.
                    if !flush_error_reported {
                        flush_error_reported = true;
                        let message = format!("renderer flush failed: {e}");
                        diagnostics.note_error(&message);
                        queue.push(ClientEvent::Error { message });
                    }
                } else {
                    flush_error_reported = false;
                }
                // GPU-detected decode failures. They belong on the feedback
                // stream as DECODE_ERROR, but `ClientCore` owns the
                // rate-limited batcher and the net thread owns `ClientCore`;
                // there is no render-to-net command for this yet, so they
                // are logged and counted.
                let gpu_errors = r.take_decode_errors();
                if !gpu_errors.is_empty() {
                    tally.gpu_decode_errors += gpu_errors.len() as u64;
                    tracing::warn!(
                        count = gpu_errors.len(),
                        first = ?gpu_errors[0],
                        "GPU tile decode errors (not yet sent to server)"
                    );
                    diagnostics.note_warning(&format!(
                        "{} GPU tile decode error(s) (not yet sent to server)",
                        gpu_errors.len()
                    ));
                }
                let flush_ok = flushed.is_ok();
                let published_frame = flushed.unwrap_or(None);
                if flush_ok && published_frame.is_none() {
                    tally.publish_starved += 1;
                }
                publish_pending = flush_ok && published_frame.is_none();
                if let Some(mut pf) = published_frame {
                    tally.publishes += 1;
                    // The newest echo whose content this publish is the first to show
                    // (an earlier one on the same publish is dropped).
                    // The first publish after an echoed frame's content was
                    // applied is when that content reaches the host.
                    let now_instant = Instant::now();
                    let presented_at_us = now_instant
                        .saturating_duration_since(clock_base)
                        .as_micros() as u64;
                    let presented = echoes.presented_with_epoch(presented_at_us);
                    let chosen = presented.into_iter().next_back();
                    let content_epoch = chosen.as_ref().and_then(|(_, epoch)| *epoch);
                    pf.input_latency = chosen.map(|(latency, _)| latency);
                    if diagnostics.is_trace_capturing_fast()
                        && let Some(latency) = pf.input_latency
                        && let Some(epoch) = content_epoch
                        && let Some(latch_us) = clock
                            .predicted_presentation_after(now_instant)
                            .and_then(|when| when.checked_duration_since(now_instant))
                            .and_then(|delay| u32::try_from(delay.as_micros()).ok())
                    {
                        diagnostics.apply_trace_phase_if_epoch(
                            TracePhase::PresentLatch {
                                frame_seq: latency.frame_seq,
                                latch_us,
                            },
                            presented_at_us,
                            epoch,
                        );
                    }
                    diagnostics.record_publish_in_epoch(&pf, presented_at_us, content_epoch);
                    maybe_dump_export(r, &pf, &mut export_dumps, &dump_cfg);
                    let frame_id = pf.frame_id;
                    *published.lock().unwrap_or_else(|e| e.into_inner()) = Some(pf);
                    queue.push(ClientEvent::FrameReady { frame_id });
                }
                // CDF 5/3 tiles the GPU budget (or the refinement throttle,
                // or the hold on a new generation) held back are drawn by a
                // later flush; nothing else may arrive to ask for one, so ask
                // for it here: at the next latch, or one interval on.
                if r.has_deferred_work() {
                    render_due = true;
                    wake_at = Some(clock.next_deadline(Instant::now()));
                }
            }
        }

        // Once a second while the loop is running -- including a second in
        // which nothing was applied. See `EventTally`'s doc for why a quiet
        // second is the interesting case. The loop blocks in `recv` when
        // nothing is deferred, so a fully idle client logs nothing until the
        // next message; the first line after an idle spell covers all of it.
        //
        // `saturating_duration_since`, not `elapsed()`: the latter is banned in
        // this workspace (see the clippy config) because it reads the real wall
        // clock even on an Instant derived from a virtual one, and silently
        // returns 0ns forever instead of erroring.
        let now = Instant::now();
        if now.saturating_duration_since(last_summary) >= std::time::Duration::from_secs(1) {
            if let Some(pool) = &upload_pool {
                let st = pool.stats();
                tracing::debug!(
                    exhausted = st.exhausted,
                    sync_ms = st.sync_ns as f64 / 1e6,
                    sync_end_ms = st.sync_end_ns as f64 / 1e6,
                    sync_calls = st.sync_calls,
                    slabs = ?st.slabs,
                    "upload pool (issued, consumed) per slab; totals since start"
                );
            }
            if let Some((st, grid_frames)) = renderer.as_mut().and_then(|r| r.take_cdf53_stats()) {
                tracing::debug!(
                    passes = st.passes,
                    listed = st.listed,
                    deferred = st.deferred,
                    throttled = st.throttled,
                    held_fresh = st.held_fresh,
                    skipped_no_magnitude = st.skipped_no_magnitude,
                    skipped_same_k = st.skipped_same_k,
                    skipped_no_pass0 = st.skipped_no_pass0,
                    dropped_superseded = st.dropped_superseded,
                    cancelled_superseded = st.cancelled_superseded,
                    dropped_off_grid = st.dropped_off_grid,
                    grid_frames,
                    "render thread: cdf53 grid, 1s summary"
                );
            }
            // wgpu's own errors that no scope caught. They used to panic this
            // thread; now they are reported, once per second at most, and the
            // session goes on (only a lost device is terminal).
            let health = ctx.health();
            // The CLI ends its session on any `ClientEvent::Error`, so for it an
            // uncaptured error is as fatal as the panic it replaced; an
            // embedder that wants to carry on can read it as a warning.
            if let Some(message) = uncaptured_report(
                health.uncaptured_count(),
                uncaptured_reported,
                &health.uncaptured_messages(),
            ) {
                uncaptured_reported = health.uncaptured_count();
                diagnostics.note_error(&message);
                queue.push(ClientEvent::Error { message });
            }
            // What waited on the decode thread's channel this second.
            let queued = rx.backlog().take_reading();
            if queued.peak_events > 0 {
                tracing::debug!(
                    depth = queued.events,
                    depth_max = queued.peak_events,
                    bytes = queued.bytes,
                    bytes_max = queued.peak_bytes,
                    "render thread: input queue"
                );
            }
            tally.flush_log();
            last_summary = now;
        }

        if shutdown {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn a_published_frame() -> PublishedFrame {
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
            input_latency: None,
        }
    }

    /// Every publish increments the diagnostics frame counter, and a frame
    /// carrying an echoed input records its latency as the latest one.
    #[test]
    fn published_frames_update_the_diagnostics_snapshot_counters() {
        let handle = crate::DiagnosticsHandle::default();
        let mut frame = a_published_frame();
        handle.record_publish(&frame, 10_000);
        assert_eq!(handle.frames_presented(), 1);
        {
            let state = handle.state().lock().unwrap();
            assert_eq!(state.last_input_latency, None);
            assert!(state.trace_samples.is_empty());
            assert!(!state.trace_capture);
        }

        let latency = ghostframe_client_core::echo::InputLatency {
            total_us: 1_250,
            server_us: 400,
            echo_source: 1,
            frame_seq: 9,
            input_echo: 900,
            stages: [250, 150],
        };
        frame.input_latency = Some(latency);
        handle.record_publish(&frame, 12_500);
        assert_eq!(handle.frames_presented(), 2);
        {
            let state = handle.state().lock().unwrap();
            assert_eq!(state.last_input_latency, Some(latency));
            assert!(
                state.trace_samples.is_empty(),
                "trace capture is off by default"
            );
        }

        handle.set_trace_capture(true);
        handle.record_publish(&frame, 12_500);
        assert_eq!(handle.frames_presented(), 3);
        assert_eq!(
            handle.state().lock().unwrap().trace_samples.as_slice()[0],
            ghostframe_client_core::trace::TraceSample {
                frame_seq: 9,
                input_echo: 900,
                echo_source: 1,
                total_us: 1_250,
                server_us: 400,
                stages: [250, 150],
                captured_at_us: 11_250,
                presented_at_us: 12_500,
                client: Default::default(),
            }
        );

        frame.input_latency = None;
        handle.record_publish(&frame, 13_000);
        assert_eq!(handle.frames_presented(), 4);
        {
            let state = handle.state().lock().unwrap();
            assert_eq!(
                state.last_input_latency,
                Some(latency),
                "a frame without an echo leaves the last observed latency in place"
            );
            assert_eq!(state.trace_samples.len(), 1, "no echo, no sample");
        }

        handle.set_trace_capture(false);
        assert!(
            handle.state().lock().unwrap().trace_samples.is_empty(),
            "off clears the ring"
        );
        handle.record_publish(&frame, 14_000);
        handle.set_trace_capture(true);
        handle.record_publish(&frame, 15_000);
        assert!(handle.state().lock().unwrap().trace_samples.is_empty());
    }

    #[test]
    fn an_echo_from_an_earlier_capture_window_is_not_a_trace_sample() {
        let handle = crate::DiagnosticsHandle::default();
        handle.set_trace_capture(true);
        let old_epoch = handle.trace_epoch();
        handle.clear_trace_marks();
        let latency = ghostframe_client_core::echo::InputLatency {
            total_us: 1_250,
            server_us: 400,
            echo_source: 1,
            frame_seq: 9,
            input_echo: 900,
            stages: [250, 150],
        };
        let mut frame = a_published_frame();
        frame.input_latency = Some(latency);
        handle.record_publish_in_epoch(&frame, 12_500, Some(old_epoch));
        assert!(
            handle.trace_samples().is_empty(),
            "an old-window echo must not enter the new trace ring"
        );
        assert_eq!(
            handle.state().lock().unwrap().last_input_latency,
            Some(latency),
            "the latency reading itself is preserved"
        );
        let current_epoch = handle.trace_epoch();
        handle.record_publish_in_epoch(&frame, 13_000, Some(current_epoch));
        assert_eq!(handle.trace_samples().len(), 1);
    }

    /// An echo is presented by the content of its own frame, whichever kind
    /// (a tile, an H.264 access unit), and by no other frame's.
    #[test]
    fn track_echo_pairs_an_echo_with_its_frames_content() {
        use ghostframe_client_core::echo::{EchoTracker, FrameEcho};
        let echo = |frame_seq| {
            CoreEvent::InputEcho(FrameEcho {
                frame_seq,
                input_echo: 100,
                stages: [10, 20],
                echo_source: 0,
            })
        };
        let tile = |frame_seq| CoreEvent::TileReady {
            frame_seq,
            tile_x: 0,
            tile_y: 0,
            rgba: Vec::new(),
        };
        let h264 = |frame_seq| CoreEvent::NeedsH264 {
            frame_seq,
            timestamp_us: 0,
            is_keyframe: true,
            ref_frame_seq: 0,
            flags: 0,
            slots: 0,
            reset_decoder: false,
            payload: Vec::new(),
        };
        let mut t = EchoTracker::default();
        track_echo(&mut t, &echo(5), None);
        track_echo(&mut t, &echo(6), None);
        track_echo(&mut t, &tile(4), None);
        assert!(t.presented(1_000).is_empty(), "another frame's tile");
        track_echo(&mut t, &tile(5), None);
        // Handing the access unit to the decoder shows no new picture: nothing yet.
        track_echo(&mut t, &h264(6), None);
        let got = t.presented(1_050);
        assert_eq!(got.len(), 1, "only the tile frame: {got:?}");
        // The renderer reports frame 6's picture decoded (a NotOutput does not count).
        use ghostframe_client_core::H264Outcome;
        track_h264_results(&mut t, &[(6, H264Outcome::NotOutput)], None);
        assert!(t.presented(1_080).is_empty());
        track_h264_results(&mut t, &[(6, H264Outcome::Decoded)], None);
        let got = t.presented(1_100);
        assert_eq!(got.len(), 1);
        assert!(got.iter().all(|l| l.total_us == 1_000 && l.server_us == 30));
    }

    /// The slot must not outlive the renderer whose fds its frame names.
    #[test]
    fn the_published_slot_is_emptied_when_the_render_loop_ends() {
        let published = Arc::new(Mutex::new(Some(a_published_frame())));
        drop(ClearPublishedOnExit(Arc::clone(&published)));
        assert!(published.lock().unwrap().is_none());
    }

    /// Including when the loop ends by panicking.
    #[test]
    fn the_published_slot_is_emptied_when_the_render_loop_panics() {
        let published = Arc::new(Mutex::new(Some(a_published_frame())));
        let p2 = Arc::clone(&published);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = ClearPublishedOnExit(p2);
            panic!("render loop died");
        }));
        assert!(r.is_err());
        assert!(published.lock().unwrap().is_none());
    }

    /// Turning trace capture off and back on while a paced frame is still
    /// waiting to render starts a new capture window: the frame armed in the
    /// old window must not emit render/present marks when the deferred render
    /// finally runs.
    #[test]
    fn capture_toggle_before_a_deferred_render_drops_the_old_traced_frame() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tx, rx) = crate::backlog::counted();
        let queue = Arc::new(EventQueue::new().expect("event queue"));
        let published = Arc::new(Mutex::new(None));
        let diagnostics = crate::DiagnosticsHandle::default();
        diagnostics.set_trace_capture(true);
        let handle = {
            let (queue, published, self_tx) =
                (Arc::clone(&queue), Arc::clone(&published), tx.clone());
            let diagnostics = diagnostics.clone();
            std::thread::spawn(move || {
                run(RenderThreadArgs {
                    ready: ready_tx,
                    rx,
                    queue,
                    published,
                    diagnostics,
                    export_buffers: 3,
                    host_visible: false,
                    preferred_modifiers: vec![],
                    open_h264_eagerly: false,
                    result_sink: Box::new(|_, _| {}),
                    self_tx,
                    frame_interval: Duration::from_millis(500),
                    presentation: None,
                    clock_base: Instant::now(),
                    gpu: Default::default(),
                })
                .expect("the render loop ended without a GPU failure")
            })
        };
        if ready_rx.recv().expect("ready").is_err() {
            eprintln!("SKIP: no GPU adapter that can export dmabufs");
            let _ = handle.join();
            return;
        }
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        let _initial =
            next_frame_ready(&queue, Duration::from_secs(10)).expect("initialization publish");
        let initial = published
            .lock()
            .unwrap()
            .take()
            .expect("the published frame is held for the host");
        tx.send(RenderMsg::Release(initial.frame_id)).unwrap();

        // Frame 7 arrives and its RenderStart is recorded, but the 500 ms
        // frame interval defers its flush/publish.
        tx.send(tile(0)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while diagnostics.trace_mark_count() == 0 {
            assert!(
                Instant::now() < deadline,
                "the tile never reached the renderer while capturing"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // A new capture window opens before the deferred render runs. No
        // message is sent to the render thread in between, so this is exactly
        // the between-turns toggle.
        diagnostics.set_trace_capture(false);
        diagnostics.set_trace_capture(true);
        assert_eq!(diagnostics.trace_mark_count(), 0);

        let _frame = next_frame_ready(&queue, Duration::from_secs(10))
            .expect("the deferred frame still publishes");
        let frame = published.lock().unwrap().take().expect("published frame");
        tx.send(RenderMsg::Release(frame.frame_id)).unwrap();
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();

        assert_eq!(
            diagnostics.trace_mark_count(),
            0,
            "a frame from the previous capture window must not be traced: {:?}",
            diagnostics.trace_stages_for(0)
        );
        assert_eq!(
            diagnostics.trace_stages_for(0).render_us,
            None,
            "the stale frame must not emit render marks"
        );
    }

    #[test]
    fn a_stale_trace_hook_cannot_emit_into_a_new_capture_window() {
        use ghostframe_client_core::trace::TracePhase;
        let handle = crate::DiagnosticsHandle::default();
        handle.set_trace_capture(true);
        let base = Instant::now();
        let mut hook = make_trace_hook(&handle, base, handle.trace_epoch());
        hook(TracePhase::RenderStart { frame_seq: 7 });
        assert_eq!(handle.trace_mark_count(), 1);

        handle.clear_trace_marks();
        assert_eq!(handle.trace_mark_count(), 0);
        hook(TracePhase::RenderEnd { frame_seq: 7 });
        hook(TracePhase::PresentStart { frame_seq: 7 });
        hook(TracePhase::PresentEnd { frame_seq: 7 });
        assert_eq!(
            handle.trace_mark_count(),
            0,
            "a hook from the previous capture window must not apply phases: {:?}",
            handle.trace_stages_for(7)
        );
        assert_eq!(handle.trace_stages_for(7).render_us, None);

        let mut current = make_trace_hook(&handle, base, handle.trace_epoch());
        current(TracePhase::RenderStart { frame_seq: 8 });
        assert_eq!(handle.trace_mark_count(), 1, "the new window's hook works");
    }

    #[test]
    fn nonblack_scan_runs_only_when_enabled() {
        let ev = CoreEvent::TileReady {
            frame_seq: 0,
            tile_x: 0,
            tile_y: 0,
            rgba: vec![9u8; 32 * 32 * 4],
        };
        let mut on = EventTally::with_scan(true);
        let mut off = EventTally::with_scan(false);
        on.record(&ev);
        off.record(&ev);
        assert_eq!((on.tile_ready, on.tile_ready_nonblack), (1, 1));
        assert_eq!((off.tile_ready, off.tile_ready_nonblack), (1, 0));
        // The setting survives the once-a-second reset.
        on.flush_log();
        assert!(on.scan_nonblack && on.tile_ready == 0);
    }

    /// A slab tile that arrives before any renderer exists cannot be drawn, but
    /// its slot was issued: it must be handed back or its slab is pinned.
    #[test]
    fn a_slab_tile_with_no_renderer_is_retired_at_once() {
        use ghostframe_client_core::TileSink;
        let Ok(ctx) = WgpuContext::new() else {
            eprintln!("SKIP: no GPU");
            return;
        };
        let (pool, mut alloc) = UploadPool::with_slabs(&ctx, 1).expect("pool");
        let mut out = alloc.acquire().expect("slot");
        out.row_mut(0).fill(1);
        let slot = alloc.commit(0, 0, 0);
        alloc.end_cpu_writes();
        let mut renderer = None;
        assert!(!handle_slab_tile(&mut renderer, Some(&pool), 0, 0, 0, slot));
        assert_eq!(pool.consumed(0), 1);
    }

    fn tile(x: u16) -> RenderMsg {
        RenderMsg::Core(CoreEvent::TileReady {
            frame_seq: 0,
            tile_x: x,
            tile_y: 0,
            rgba: vec![0x80; 32 * 32 * 4],
        })
    }

    /// Wait for the next `FrameReady`, or `None` after `timeout`.
    fn next_frame_ready(queue: &EventQueue, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            match queue.pop() {
                Some(ClientEvent::FrameReady { frame_id }) => return Some(frame_id),
                Some(ClientEvent::Error { message }) => panic!("render thread error: {message}"),
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        None
    }

    /// A host that never acquires a frame must not be able to starve the export
    /// ring. Two buffers, a host that acquires nothing, and far more publishes
    /// than buffers: every publish overwrites the unacquired frame in the
    /// `published` slot, and unless that overwrite releases the superseded
    /// frame's buffer, the ring runs dry after two and `FrameReady` stops.
    #[test]
    fn overwriting_an_unacquired_frame_releases_its_buffer() {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tx, rx) = crate::backlog::counted();
        let queue = Arc::new(EventQueue::new().expect("event queue"));
        let published = Arc::new(Mutex::new(None));
        let diagnostics = crate::DiagnosticsHandle::default();
        let handle = {
            let (queue, published, self_tx) =
                (Arc::clone(&queue), Arc::clone(&published), tx.clone());
            let diagnostics = diagnostics.clone();
            std::thread::spawn(move || {
                run(RenderThreadArgs {
                    ready: ready_tx,
                    rx,
                    queue,
                    published,
                    diagnostics,
                    export_buffers: 2,
                    host_visible: false,
                    preferred_modifiers: vec![],
                    open_h264_eagerly: false,
                    result_sink: Box::new(|_, _| {}),
                    self_tx,
                    frame_interval: Duration::ZERO,
                    presentation: None,
                    clock_base: Instant::now(),
                    gpu: Default::default(),
                })
                .expect("the render loop ended without a GPU failure")
            })
        };
        if ready_rx.recv().expect("ready").is_err() {
            eprintln!("SKIP: no GPU adapter that can export dmabufs");
            let _ = handle.join();
            return;
        }

        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        // The first FrameDimensions event constructs the renderer and
        // publishes its initial frame. Wait for that publish so it cannot be
        // mistaken for one of the measured tile publishes, and record its
        // diagnostics count as the baseline.
        let _initial_frame =
            next_frame_ready(&queue, Duration::from_secs(10)).expect("initialization FrameReady");
        let baseline = diagnostics.frames_presented();
        assert!(baseline >= 1, "the initialization publish is counted");
        // Strictly more publishes than export buffers (2). Each batch is
        // separated by waiting for its FrameReady so they cannot coalesce.
        let publishes = 6;
        let mut seen = 0;
        for i in 0..publishes {
            tx.send(tile((i % 4) as u16)).unwrap();
            if next_frame_ready(&queue, Duration::from_secs(10)).is_none() {
                break;
            }
            seen += 1;
        }
        // Taken BEFORE the shutdown: the loop empties the slot when it ends
        // (see `ClearPublishedOnExit`), and nothing publishes after the last
        // `FrameReady` seen above.
        //
        // Every publish after the first superseded a frame the host never saw,
        // so the host's picture is older than any one buffer's watermark. Its
        // damage must therefore cover the whole surface, not just the single
        // tile this frame changed.
        let last = published.lock().unwrap().take().expect("a published frame");
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert_eq!(
            diagnostics.frames_presented().saturating_sub(baseline) as usize,
            seen,
            "every measured publish is counted"
        );
        let damaged: u64 = last.damage.iter().map(|r| r.w as u64 * r.h as u64).sum();
        assert_eq!(
            damaged,
            128 * 128,
            "withdrawn frames lost their damage: {:?}",
            last.damage
        );
        assert_eq!(
            seen, publishes,
            "ring starved after {seen} publishes with 2 buffers: an overwritten, \
             never-acquired frame kept its buffer in flight"
        );
    }

    /// Spawn a render thread with `buffers` export buffers; `None` when this
    /// machine cannot export dmabufs.
    #[allow(
        clippy::type_complexity,
        reason = "a test helper's return tuple, unpacked at each call site"
    )]
    fn spawn_render_thread(
        buffers: u32,
    ) -> Option<(
        CountedTx<RenderMsg>,
        Arc<EventQueue>,
        Arc<Mutex<Option<PublishedFrame>>>,
        std::thread::JoinHandle<()>,
    )> {
        spawn_paced_render_thread(buffers, Duration::ZERO)
    }

    /// As [`spawn_render_thread`], with the frame clock set to `interval`.
    /// The older tests use zero (no pacing) so each event publishes on its own.
    #[allow(
        clippy::type_complexity,
        reason = "a test helper's return tuple, unpacked at each call site"
    )]
    fn spawn_paced_render_thread(
        buffers: u32,
        interval: Duration,
    ) -> Option<(
        CountedTx<RenderMsg>,
        Arc<EventQueue>,
        Arc<Mutex<Option<PublishedFrame>>>,
        std::thread::JoinHandle<()>,
    )> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tx, rx) = crate::backlog::counted();
        let queue = Arc::new(EventQueue::new().expect("event queue"));
        let published = Arc::new(Mutex::new(None));
        let handle = {
            let (queue, published, self_tx) =
                (Arc::clone(&queue), Arc::clone(&published), tx.clone());
            std::thread::spawn(move || {
                run(RenderThreadArgs {
                    ready: ready_tx,
                    rx,
                    queue,
                    published,
                    diagnostics: crate::DiagnosticsHandle::default(),
                    export_buffers: buffers,
                    host_visible: false,
                    preferred_modifiers: vec![],
                    open_h264_eagerly: false,
                    result_sink: Box::new(|_, _| {}),
                    self_tx,
                    frame_interval: interval,
                    presentation: None,
                    clock_base: Instant::now(),
                    gpu: Default::default(),
                })
                .expect("the render loop ended without a GPU failure")
            })
        };
        if ready_rx.recv().expect("ready").is_err() {
            eprintln!("SKIP: no GPU adapter that can export dmabufs");
            let _ = handle.join();
            return None;
        }
        Some((tx, queue, published, handle))
    }

    /// Latched to the display, the first event after a quiet spell no longer
    /// publishes at once: it waits for the next latch, so the rest of a burst
    /// can land in the same picture. Only a lower bound is asserted (the
    /// publish may run late under load, never early).
    #[test]
    fn a_latched_render_thread_publishes_at_the_latch_not_on_the_first_event() {
        let Some((tx, queue, published, handle)) =
            spawn_paced_render_thread(3, crate::frame_clock::DEFAULT_FRAME_INTERVAL)
        else {
            return;
        };
        let t0 = Instant::now();
        // A 200 ms refresh whose latches (100 ms before each presentation)
        // fall on t0 + 0, 200, 400 ms ...: the next one after now is t0 + 200.
        tx.send(RenderMsg::Presentation(Presentation {
            presented: t0 + Duration::from_millis(500),
            refresh: Duration::from_millis(200),
        }))
        .unwrap();
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        next_frame_ready(&queue, Duration::from_secs(10)).expect("published at the latch");
        let waited = Instant::now().saturating_duration_since(t0);
        published.lock().unwrap().take();
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(
            waited >= Duration::from_millis(199),
            "published {waited:?} after the event, before the latch at 200 ms"
        );
    }

    fn pixels(rects: &[ghostframe_client_gpu::coalesce::Rect]) -> u64 {
        rects.iter().map(|r| r.w as u64 * r.h as u64).sum()
    }

    /// After a quiet period a `Redraw` publishes a frame whose damage, both
    /// against its own buffer and against the previous frame, is the whole
    /// surface -- the host lost its contents and nothing else is changing.
    #[test]
    fn redraw_after_quiet_publishes_the_whole_surface() {
        let Some((tx, queue, published, handle)) = spawn_render_thread(3) else {
            return;
        };
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        let first = next_frame_ready(&queue, Duration::from_secs(10)).expect("first frame");
        published.lock().unwrap().take();
        tx.send(RenderMsg::Release(first)).unwrap();
        tx.send(tile(0)).unwrap();
        let second = next_frame_ready(&queue, Duration::from_secs(10)).expect("tile frame");
        published.lock().unwrap().take();
        tx.send(RenderMsg::Release(second)).unwrap();
        assert!(
            next_frame_ready(&queue, Duration::from_millis(300)).is_none(),
            "a quiet screen must not publish"
        );

        tx.send(RenderMsg::Redraw).unwrap();
        next_frame_ready(&queue, Duration::from_secs(10)).expect("redraw publishes");
        let pf = published.lock().unwrap().take().expect("redraw frame");
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert_eq!(pixels(&pf.damage), 128 * 128);
        let since = pf.since_previous.expect("follows an earlier frame");
        assert_eq!(pixels(&since.damage), 128 * 128, "{:?}", since.damage);
    }

    /// A publish skipped because every buffer is held must happen once a
    /// buffer returns, with no new event to trigger it.
    #[test]
    fn a_starved_publish_is_retried_when_a_buffer_is_released() {
        let Some((tx, queue, published, handle)) = spawn_render_thread(2) else {
            return;
        };
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        // The host acquires both buffers and keeps them.
        let held = next_frame_ready(&queue, Duration::from_secs(10)).expect("frame 1");
        published.lock().unwrap().take();
        tx.send(tile(0)).unwrap();
        next_frame_ready(&queue, Duration::from_secs(10)).expect("frame 2");
        published.lock().unwrap().take();

        tx.send(tile(1)).unwrap();
        assert!(
            next_frame_ready(&queue, Duration::from_millis(300)).is_none(),
            "no free buffer: nothing can publish yet"
        );
        tx.send(RenderMsg::Release(held)).unwrap();
        let retried = next_frame_ready(&queue, Duration::from_secs(10));
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(retried.is_some(), "the starved publish was never retried");
    }
    /// Count `FrameReady`s arriving within `window`, releasing each so the ring
    /// never starves, and acquiring it so the host is never "behind".
    fn count_frames(
        tx: &CountedTx<RenderMsg>,
        queue: &EventQueue,
        published: &Mutex<Option<PublishedFrame>>,
        window: Duration,
    ) -> u32 {
        let deadline = Instant::now() + window;
        let mut n = 0;
        while let Some(id) =
            next_frame_ready(queue, deadline.saturating_duration_since(Instant::now()))
        {
            published.lock().unwrap().take();
            tx.send(RenderMsg::Release(id)).unwrap();
            n += 1;
        }
        n
    }

    const TEST_INTERVAL: Duration = Duration::from_millis(400);

    /// A burst of events inside one interval costs one flush + publish, not
    /// one per event -- and that one still happens without any further event.
    #[test]
    fn a_burst_within_one_interval_publishes_once_at_the_deadline() {
        let Some((tx, queue, published, handle)) = spawn_paced_render_thread(3, TEST_INTERVAL)
        else {
            return;
        };
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 256,
            height: 128,
        }))
        .unwrap();
        let first = next_frame_ready(&queue, Duration::from_secs(10)).expect("first frame");
        published.lock().unwrap().take();
        tx.send(RenderMsg::Release(first)).unwrap();

        let burst = 8;
        // Spread out (they would otherwise drain as one batch whether or not
        // anything paces them), yet well inside one interval: unpaced this is
        // one publish per tile.
        for i in 0..burst {
            tx.send(tile(i)).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
        let frames = count_frames(&tx, &queue, &published, TEST_INTERVAL * 3);
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert_eq!(
            frames, 1,
            "{burst} events in one interval must publish once"
        );
    }

    /// An event after a quiet period is not delayed, and a deferred one lands
    /// by the end of the interval with no further event to wake the loop.
    #[test]
    fn isolated_event_is_immediate_and_a_deferred_one_lands_by_the_deadline() {
        let Some((tx, queue, published, handle)) = spawn_paced_render_thread(3, TEST_INTERVAL)
        else {
            return;
        };
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 256,
            height: 128,
        }))
        .unwrap();
        let first = next_frame_ready(&queue, Duration::from_secs(10)).expect("first frame");
        published.lock().unwrap().take();
        tx.send(RenderMsg::Release(first)).unwrap();

        // Quiet for longer than an interval, then one event.
        std::thread::sleep(TEST_INTERVAL * 2);
        let t0 = Instant::now();
        tx.send(tile(0)).unwrap();
        let second = next_frame_ready(&queue, Duration::from_secs(10)).expect("isolated frame");
        let isolated = Instant::now().saturating_duration_since(t0);
        published.lock().unwrap().take();
        tx.send(RenderMsg::Release(second)).unwrap();
        assert!(
            isolated < TEST_INTERVAL / 2,
            "an isolated event waited {isolated:?}"
        );

        // Right behind it: deferred to the deadline, with nothing else sent.
        let t1 = Instant::now();
        tx.send(tile(1)).unwrap();
        let third = next_frame_ready(&queue, Duration::from_secs(10)).expect("deferred frame");
        let deferred = Instant::now().saturating_duration_since(t1);
        tx.send(RenderMsg::Release(third)).unwrap();
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        // The test thread polls every 5 ms, so allow slack on the high side
        // only; the low side proves the frame really was deferred.
        assert!(
            deferred >= TEST_INTERVAL / 2,
            "the second event published after {deferred:?}: not deferred"
        );
        assert!(
            deferred < TEST_INTERVAL * 3,
            "deferred publish took {deferred:?}: the loop did not wake at the deadline"
        );
    }

    /// Shutdown while a render is deferred must not wait for the deadline.
    #[test]
    fn shutdown_does_not_wait_for_a_deferred_render() {
        let Some((tx, queue, published, handle)) =
            spawn_paced_render_thread(3, Duration::from_secs(30))
        else {
            return;
        };
        tx.send(RenderMsg::Core(CoreEvent::FrameDimensions {
            width: 128,
            height: 128,
        }))
        .unwrap();
        next_frame_ready(&queue, Duration::from_secs(10)).expect("first frame");
        published.lock().unwrap().take();
        tx.send(tile(0)).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        tx.send(RenderMsg::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(Instant::now().saturating_duration_since(t0) < Duration::from_secs(5));
    }

    // ---- GPU failure handling ----------

    #[test]
    fn only_a_lost_device_stops_the_render_thread() {
        use ghostframe_client_gpu::GpuError;
        let lost = "device lost (Unknown): hang".to_string();
        // The device said so.
        assert_eq!(gpu_failure(Some(lost.clone()), Ok(())), Some(lost.clone()));
        // A wait on it failed.
        let e = GpuError::DeviceLost("poll failed".into());
        assert_eq!(gpu_failure(None, Err(&e)), Some("poll failed".into()));
        // Everything else is reported by the caller and survived.
        assert_eq!(gpu_failure(None, Ok(())), None);
        for e in [
            GpuError::Device("map failed".into()),
            GpuError::InvalidDimensions {
                width: 0,
                height: 0,
            },
            GpuError::FrameTooLarge {
                width: 9000,
                height: 1,
                max: 8192,
            },
        ] {
            assert_eq!(gpu_failure(None, Err(&e)), None, "{e}");
        }
    }

    #[test]
    fn uncaptured_errors_are_passed_on_once_per_new_error() {
        let kept: Vec<String> = ["a", "b", "c"].map(String::from).to_vec();
        assert_eq!(uncaptured_report(0, 0, &[]), None);
        assert_eq!(uncaptured_report(3, 3, &kept), None);
        assert_eq!(
            uncaptured_report(1, 0, &kept[..1]),
            Some("gpu error: a".into())
        );
        // Two new ones: the first of them, and how many followed.
        assert_eq!(
            uncaptured_report(3, 1, &kept),
            Some("gpu error: b (and 1 more)".into())
        );
        // Errors past the ones the device keeps messages for are counted, but
        // not given another error's message.
        assert_eq!(
            uncaptured_report(40, 3, &kept),
            Some("gpu error: (details not kept; see the log at debug level) (and 36 more)".into())
        );
        // Nothing kept at all is not a panic.
        assert_eq!(
            uncaptured_report(2, 0, &[]),
            Some("gpu error: (details not kept; see the log at debug level) (and 1 more)".into())
        );
    }

    /// Run the render loop on a device that has already reported its loss, send
    /// it `messages`, and give back how it ended and what it queued. `None`
    /// when there is no GPU.
    fn run_on_a_lost_device(
        messages: Vec<RenderMsg>,
    ) -> Option<(Result<(), ThreadFailure>, Arc<EventQueue>)> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tx, rx) = crate::backlog::counted();
        let queue = Arc::new(EventQueue::new().expect("event queue"));
        let published = Arc::new(Mutex::new(None));
        let handle = {
            let (queue, published, self_tx) =
                (Arc::clone(&queue), Arc::clone(&published), tx.clone());
            std::thread::spawn(move || {
                let ctx = WgpuContext::new();
                if let Ok(ctx) = &ctx {
                    ctx.health().record_loss("test loss");
                }
                run_with_context(
                    RenderThreadArgs {
                        ready: ready_tx,
                        rx,
                        queue,
                        published,
                        diagnostics: crate::DiagnosticsHandle::default(),
                        export_buffers: 2,
                        host_visible: false,
                        preferred_modifiers: vec![],
                        open_h264_eagerly: false,
                        result_sink: Box::new(|_, _| {}),
                        self_tx,
                        frame_interval: Duration::ZERO,
                        presentation: None,
                        clock_base: Instant::now(),
                        gpu: Default::default(),
                    },
                    ctx,
                )
            })
        };
        if ready_rx.recv().expect("ready").is_err() {
            eprintln!("SKIP: no GPU adapter that can export dmabufs");
            let _ = handle.join();
            return None;
        }
        for m in messages {
            tx.send(m).unwrap();
        }
        // The loop ends by itself; the shutdown is only so a mutant that does
        // not end it fails on the assertions rather than hanging.
        std::thread::sleep(Duration::from_millis(300));
        let _ = tx.send(RenderMsg::Shutdown);
        let ended = handle.join().expect("the render thread did not panic");
        Some((ended, queue))
    }

    fn assert_a_gpu_failure_and_no_frame(ended: Result<(), ThreadFailure>, queue: &EventQueue) {
        match ended {
            Err(ThreadFailure::Gpu(why)) => assert!(why.contains("test loss"), "{why}"),
            other => panic!("expected a GPU failure, got {other:?}"),
        }
        // `ClearPublishedOnExit` empties the slot whatever happened, so the
        // queue is what shows that nothing was published.
        while let Some(ev) = queue.pop() {
            assert!(
                !matches!(ev, ClientEvent::FrameReady { .. }),
                "a frame was published on a device that had already been lost"
            );
        }
    }

    /// A device that has lost itself ends the loop with `ThreadFailure::Gpu`
    /// and publishes nothing, instead of reporting "flush failed" forever on a
    /// session that can no longer draw.
    #[test]
    fn a_lost_device_ends_the_render_thread_with_a_gpu_failure() {
        let Some((ended, queue)) =
            run_on_a_lost_device(vec![RenderMsg::Core(CoreEvent::FrameDimensions {
                width: 128,
                height: 128,
            })])
        else {
            return;
        };
        assert_a_gpu_failure_and_no_frame(ended, &queue);
    }

    /// The loss ends the session even when there is nothing to flush: no
    /// renderer exists, and the message only asks for a redraw of nothing. A
    /// check that ran only after a flush would never run.
    #[test]
    fn a_lost_device_ends_the_render_thread_with_nothing_to_render() {
        let Some((ended, queue)) = run_on_a_lost_device(vec![RenderMsg::Redraw]) else {
            return;
        };
        assert_a_gpu_failure_and_no_frame(ended, &queue);
    }

    /// The dump settings the loop was handed reach the renderer it builds: they
    /// are no longer read from the environment where the renderer is made.
    #[test]
    fn a_new_renderer_gets_the_dump_settings_of_its_env() {
        let Ok(ctx) = WgpuContext::new() else {
            eprintln!("SKIP: no GPU");
            return;
        };
        let dir = std::env::temp_dir().join(format!("gf-rt-dump-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let dump = ghostframe_client_gpu::config::DumpConfig {
            frame_prefix: Some(dir.join("frame").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let queue = EventQueue::new().expect("event queue");
        let published = Mutex::new(None);
        let diagnostics = crate::DiagnosticsHandle::default();
        let (self_tx, _self_rx) = crate::backlog::counted();
        let trace_hook_epoch = std::cell::Cell::new(None);
        let env = CoreEventEnv {
            ctx: &ctx,
            queue: &queue,
            published: &published,
            diagnostics: &diagnostics,
            export_buffers: 2,
            host_visible: false,
            preferred_modifiers: &[],
            open_h264_eagerly: false,
            self_tx: &self_tx,
            pool: None,
            dump: &dump,
            clock_base: Instant::now(),
            trace_hook_epoch: &trace_hook_epoch,
        };
        let mut renderer = None;
        let mut cdf53 = None;
        assert!(handle_core_event(
            &env,
            &mut renderer,
            &mut cdf53,
            CoreEvent::FrameDimensions {
                width: 64,
                height: 64
            },
        ));
        renderer
            .as_mut()
            .expect("renderer")
            .flush(&ctx)
            .expect("flush");
        assert!(
            dir.join("frame.0.ppm").exists(),
            "the renderer built by the loop did not take the dump settings"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Start the render thread the way `connect` does (through `run`, which
    /// opens the device from `gpu.publish`), take its readiness report and end
    /// it. `None` when there is no GPU.
    fn readiness_with(gpu: ghostframe_client_gpu::config::GpuOptions) -> Option<GpuReady> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (tx, rx) = crate::backlog::counted();
        let queue = Arc::new(EventQueue::new().expect("event queue"));
        let published = Arc::new(Mutex::new(None));
        let self_tx = tx.clone();
        let handle = std::thread::spawn(move || {
            run(RenderThreadArgs {
                ready: ready_tx,
                rx,
                queue,
                published,
                diagnostics: crate::DiagnosticsHandle::default(),
                export_buffers: 2,
                host_visible: false,
                preferred_modifiers: vec![],
                open_h264_eagerly: false,
                result_sink: Box::new(|_, _| {}),
                self_tx,
                frame_interval: Duration::ZERO,
                presentation: None,
                clock_base: Instant::now(),
                gpu,
            })
        });
        let ready = ready_rx
            .recv()
            .expect("the render thread reports readiness");
        let _ = tx.send(RenderMsg::Shutdown);
        handle
            .join()
            .expect("the render thread did not panic")
            .expect("a normal end");
        match ready {
            Ok(ready) => Some(ready),
            Err(_) => {
                eprintln!("SKIP: no GPU adapter that can export dmabufs");
                None
            }
        }
    }

    /// The embedder's `GpuOptions` are what the render thread acts on: asking
    /// for the CPU's CDF 5/3 and no upload slabs is honoured, and the default
    /// (which asks for neither) is not the same outcome, so the first half is
    /// not a device that merely cannot do either.
    #[test]
    fn the_embedders_gpu_options_reach_the_render_thread() {
        use ghostframe_client_gpu::config::{Cdf53Decode, GpuOptions, UploadConfig};
        let Some(default) = readiness_with(GpuOptions::default()) else {
            return;
        };
        assert!(
            default.slots.is_some() || default.cdf53_on_gpu,
            "the default options enable neither the slabs nor the GPU CDF 5/3 on this device, \
             so this test cannot tell the options apart"
        );
        let off = readiness_with(GpuOptions {
            upload: UploadConfig {
                slabs_disabled: true,
            },
            cdf53: Cdf53Decode::Cpu,
            ..GpuOptions::default()
        })
        .expect("the same device again");
        assert!(off.slots.is_none(), "slabs_disabled was not honoured");
        assert!(!off.cdf53_on_gpu, "Cdf53Decode::Cpu was not honoured");
    }

    /// A picture the renderer is about to refuse must not first grow the upload
    /// pool: the slabs would be built, and a failure to build them warned
    /// about, for a size that is then turned down.
    #[test]
    fn a_refused_frame_size_does_not_grow_the_upload_pool() {
        let Ok(ctx) = WgpuContext::new_with_texture_limit(2048) else {
            eprintln!("SKIP: no GPU");
            return;
        };
        let (pool, _alloc) = UploadPool::with_slabs(&ctx, 1).expect("pool");
        let queue = EventQueue::new().expect("event queue");
        let published = Mutex::new(None);
        let diagnostics = crate::DiagnosticsHandle::default();
        let (self_tx, _self_rx) = crate::backlog::counted();
        let trace_hook_epoch = std::cell::Cell::new(None);
        let env = CoreEventEnv {
            ctx: &ctx,
            queue: &queue,
            published: &published,
            diagnostics: &diagnostics,
            export_buffers: 2,
            host_visible: false,
            preferred_modifiers: &[],
            open_h264_eagerly: false,
            self_tx: &self_tx,
            pool: Some(&pool),
            dump: &Default::default(),
            clock_base: Instant::now(),
            trace_hook_epoch: &trace_hook_epoch,
        };
        let mut renderer = None;
        let mut cdf53 = None;

        // Premise: a size that fits but needs more than the one slab does grow
        // the pool, so that "unchanged" below means something.
        let before = pool.slab_count();
        assert!(handle_core_event(
            &env,
            &mut renderer,
            &mut cdf53,
            CoreEvent::FrameDimensions {
                width: 2048,
                height: 2048
            },
        ));
        let grown = pool.slab_count();
        assert!(grown > before, "premise: 2048x2048 grows {before} slabs");

        // Past the device's limit (but inside the wire bound): refused, and the
        // pool is left as it was.
        assert!(!handle_core_event(
            &env,
            &mut renderer,
            &mut cdf53,
            CoreEvent::FrameDimensions {
                width: 4096,
                height: 4096
            },
        ));
        assert_eq!(pool.slab_count(), grown, "the pool grew for a refused size");
        match queue.pop() {
            Some(ClientEvent::Error { message }) => {
                assert!(message.contains("exceed"), "{message}")
            }
            other => panic!("expected the refusal as an Error, got {other:?}"),
        }
    }
}
