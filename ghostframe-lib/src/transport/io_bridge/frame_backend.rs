// SPDX-License-Identifier: AGPL-3.0-or-later
//! The seam between the transport event loop and the GPU and encoder work of a
//! frame.
//!
//! A captured frame needs a GPU analysis (dirty tiles, per-tile colour data,
//! NV12), then either a hardware H.264 encode or the lossless tile path (a
//! readback, PalRle inputs, CDF 5/3 coefficients to turn into passes). None of
//! that touches transport state: it reads the GPU's buffers and the frame, and
//! produces owned results. Everything that does touch transport state (the
//! classifier, metrics, scheduler, palette table, the `now_std()` stamps) stays
//! on the loop and consumes those results.
//!
//! `FrameBackend` is that boundary. A frame is two calls, in order:
//!
//! 1. [`FrameBackend::analyse`]: GPU submit and fence wait. Returns an owned
//!    [`Analysed`]; the backend keeps the raw GPU outputs for step 2.
//! 2. one of [`FrameBackend::finish_h264_planned`], [`FrameBackend::finish_tile`] or
//!    [`FrameBackend::finish_discard`], chosen by the loop once it has
//!    classified the frame. This releases the GPU outputs.
//!
//! The loop decides between H.264 and the tile path after step 1, from
//! classifier state it owns, so the work cannot be one call.
//!
//! Today the loop calls both steps itself, back to back. The point of the seam
//! is that the backend
//! owns its GPU processor and encoder and hands out only owned data, so it can
//! later run on its own thread without the loop's state following it. The GPU
//! outputs are lent by the processor (`GpuFrameProcessor::outputs`) and are
//! valid only until its next frame; the type system holds that line, and the
//! plain-data `FrameAnalysis` kept in between is refused once it is stale. They
//! never cross the seam.
//!
//! A GPU call that must run between a frame's fence and its tile commit
//! (`encode_cdf53_tiles`, for tiles the tile encoders cannot carry) is one
//! more method here, not a reach into the processor.
//!
//! The backend must stamp nothing protocol-visible: no `now_std()`. Time on the
//! loop is tokio's clock; a worker thread would read a different one under the
//! paused browserless harness.
#![cfg_attr(not(test), warn(clippy::cast_possible_truncation))]

use std::os::fd::AsFd;

use crate::capture::dmabuf::ReadbackFrame;
use crate::capture::gpu_pipeline::{
    FrameAnalysis, FramePaletteEntryRaw, GpuError, GpuFrameProcessor, IngestTier, TileAnalysis,
};
use crate::config::H264BackendChoice;
use crate::encoder::h264::backend::{
    BackendError, BackendFeedback, EncodedAu, H264Backend, Nv12View, RateTarget, StreamConfig,
};
use crate::encoder::h264::openh264::OpenH264Backend;
use crate::encoder::h264::refs::{FramePlan, ResidentRef};
use crate::encoder::h264::tracker::PicKind;
use crate::encoder::h264::vaapi_direct::VaapiDirect;
use crate::server::FrameSubmission;

use super::frame::clamp_gpu_tile_count;

const LOG_TARGET: &str = "ghostframe_lib::transport::io_bridge";

/// Something the loop asks the backend to do to its hardware state, outside a
/// frame. Applied in the order issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Drop the GPU's previous-frame baseline and report the next `n` frames
    /// as fully dirty.
    InvalidateBaseline(u32),
    /// A frame that named only some tile rows was dropped before the GPU
    /// stage saw it: upload and compare the next frame whole.
    ForgetDamage,
}

/// The GPU stage's outputs, owned.
#[derive(Debug, Default)]
pub struct Analysed {
    /// Flat indices of tiles that changed since the previous frame.
    pub dirty_tiles: Vec<u32>,
    /// For each tile of `dirty_tiles`: sent, but a faint change (SAD at most `MOTION_SAD`): its bytes are
    /// demand, but the frame-mode classifier does not count it as live motion on its own. Missing entries mean not faint.
    pub dirty_faint: Vec<bool>,
    /// The per-tile analysis of each tile in `dirty_tiles`, same order. `None`
    /// where the GPU's analysis buffer has no entry for that index (the first
    /// frame, before it exists).
    pub dirty_analysis: Vec<Option<TileAnalysis>>,
    pub palrle_compact_count: u32,
    pub frame_palette_set_count: u32,
    /// What the backend holds of the screen now, for the ticks to come.
    pub screen: ScreenImage,
    /// Filled only when asked for (`analyse`'s `want_diag`).
    pub diag: Option<GpuDiag>,
}

/// What a backend holds of the screen after a GPU stage, for the tiles an
/// unchanged tick may be asked to encode from it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ScreenImage {
    /// Nothing the loop has a say on: the image the from-pixels path uploads
    /// every frame into, or none at all.
    #[default]
    Persistent,
    /// An image of the frame, made to process it: the memory of one frame,
    /// held until the next frame or [`FrameBackend::release_screen`].
    Kept,
    /// That image was freed, and the frame is still the screen: an unchanged
    /// tick with nothing to encode is applied, one with escalation candidates
    /// is refused.
    Released,
}

/// What the `diagnose_gpu_pipeline` log line prints about the GPU buffers.
#[derive(Debug, Clone)]
pub struct GpuDiag {
    pub tile_analysis_is_null: bool,
    pub tile_analysis_len: u32,
    pub tile_analysis_slice_len: usize,
    /// `(index, count, edge_density_thou)` of the first non-empty entry among
    /// the first 2048.
    pub first_nonzero: Option<(usize, u32, u32)>,
}

pub use crate::capture::gpu_pipeline::Cdf53Encoded;

/// A dirty tile from the GPU's CDF 5/3 compact list, encoded.
#[derive(Debug)]
pub struct Cdf53Tile {
    pub tile_x: u8,
    pub tile_y: u8,
    pub encoded: Cdf53Encoded,
    /// The tile's coefficients, for the `cdf53-diag` GPU-versus-CPU diff.
    #[cfg(feature = "cdf53-diag")]
    pub coeffs_i16: Vec<i16>,
}

/// One escalation candidate, as the loop saw it when it asked for the frame.
#[derive(Debug, Clone, Copy)]
pub struct EscalationSlot {
    /// The tile's flat index, as given to `analyse`.
    pub tile_idx: u32,
    /// A stranded-recovery slot: always encoded. The others are H.264
    /// escalations, skipped when the tile is already CDF 5/3 this frame.
    pub stranded: bool,
    /// The tile's codec state was already CDF 5/3 when the loop asked.
    pub tile_is_cdf53: bool,
}

/// What the tile path needs from the backend for one frame.
#[derive(Debug)]
pub struct TileRequest<'a> {
    pub cols: u32,
    pub rows: u32,
    /// Same order and length as the candidates handed to `analyse`.
    pub escalation: &'a [EscalationSlot],
    /// Dirty tiles that no tile encoder will carry (their codec state is
    /// Skip, H264 or PixelPerfect), which the loop will send as CDF 5/3. The
    /// backend encodes them here, in the same call,
    /// so the loop does not have to wait for the GPU when it commits.
    pub fallback: &'a [(u32, u32)],
}

/// Where the tile path reads pixels from.
pub enum PixelSource {
    /// `frame.pixels` (the CPU-pixel capture path).
    Frame,
    /// A read-back of the frame's DMA-BUF, of the frame's size. Only the tiles
    /// the frame's tile path reads are this frame's pixels: the dirty tiles,
    /// and the escalation tiles whose GPU record was refused.
    Readback(ReadbackFrame),
    /// Pixels the backend holds itself: none, for an unchanged tick.
    Owned(Vec<u8>),
    /// No pixels on the CPU: the frame is a dma-buf whose whole image the
    /// backend keeps on the GPU. A solid tile's colour is in the analysis
    /// (`Analysed::dirty_analysis`), and a tile the loop needs encoded when it
    /// commits is asked for by coordinate
    /// ([`FrameBackend::encode_cdf53_frame_tiles`]).
    Gpu,
}

/// Real-clock nanoseconds the tile stage spent, for the `frame.tile_stages`
/// trace. Zero unless the trace is on.
#[derive(Debug, Default, Clone, Copy)]
pub struct TileTimings {
    /// Checking the dirty and escalation records and copying their payloads out.
    pub payload_copy_ns: u64,
    /// The fallback encode, GPU round trip included, and the CPU re-encode of
    /// refused records.
    pub fallback_encode_ns: u64,
}

/// The PalRle inputs the GPU wrote, copied out, with the same clamps the
/// loop applied when it read them in place.
#[derive(Debug, Default)]
pub struct OwnedPalRle {
    pub compact_list: Vec<u32>,
    pub palette_ids: Vec<u8>,
    pub folded_into: Vec<u32>,
    pub palette_set: Vec<FramePaletteEntryRaw>,
    pub index: Vec<u8>,
}

/// Everything the tile path takes from the GPU and the frame.
pub struct TileOut {
    /// `Err` carries the warning text: the frame is skipped.
    pub pixels: Result<PixelSource, String>,
    pub palrle: OwnedPalRle,
    /// In compact-list order, tiles off the grid dropped.
    pub cdf53_dirty: Vec<Cdf53Tile>,
    /// Same length as `TileRequest::escalation`; `None` where a slot was skipped.
    pub cdf53_escalation: Vec<Option<Cdf53Encoded>>,
    /// `TileRequest::fallback` tiles, encoded. A tile whose encode failed is
    /// simply absent; the loop then asks for it again when it commits.
    pub cdf53_fallback: Vec<((u32, u32), Cdf53Encoded)>,
    pub timings: TileTimings,
}

/// An encoded H.264 frame.
#[derive(Clone)]
pub(crate) struct H264Out {
    pub payload: Vec<u8>,
    pub is_keyframe: bool,
}

/// A frame planned by the `RefManager` for a backend that executes plans.
/// Opaque outside the crate.
pub struct H264Request {
    pub(crate) plan: FramePlan,
    /// The encoder-side DPB before this frame: the backend lists all of it.
    pub(crate) refs: Vec<ResidentRef>,
    /// Frame rate the stream is opened with, and the rate target this frame
    /// is coded under: the rate with its frame caps and VBV, made by the
    /// planner so the worker applies exactly what the budget was measured
    /// against (`RateTarget::steady`).
    pub(crate) fps: u32,
    pub(crate) rate: RateTarget,
    /// What the stream's receiver told the reference manager since the last
    /// plan, for a backend that keeps its own long-term bookkeeping: applied
    /// before the frame is encoded, in order.
    pub(crate) feedback: Vec<BackendFeedback>,
    /// Which backends may open, and the openh264 library to load.
    pub(crate) backend: H264BackendChoice,
    pub(crate) openh264_lib: Option<std::sync::Arc<std::path::Path>>,
    /// The VA-API render node libva-direct opens (`GHOSTFRAME_VAAPI_DEVICE`).
    pub(crate) vaapi_device: Option<std::sync::Arc<str>>,
}

/// An access unit a plan-executing backend made, and the name of the backend
/// that made it (`H264Backend::name`).
pub struct CodedAu(pub(crate) EncodedAu, pub(crate) &'static str);

/// What [`FrameBackend::finish_h264_planned`] came back with.
pub enum H264Reply {
    /// The plan was executed.
    Coded(CodedAu),
    /// No backend can code this stream: libva-direct is not here (or refused
    /// it) and openh264 is not here either, or is outside its limits.
    /// Nothing was encoded for this frame; the caller stops offering H.264.
    /// `process_wide` says whether that is a fact about the machine (every
    /// backend tried is absent: no device, no library; or a backend gave up)
    /// or only about this picture size (a backend refused the configuration or
    /// failed at open: `Incapable`, `Driver`), in which case a later,
    /// different size may still open (see `unavailable_scope`).
    Unavailable { process_wide: bool, why: String },
    /// Nothing was encoded: the frame's GPU outputs were gone.
    Nothing,
    /// The backend failed (or could not follow the plan). It is dropped and
    /// reopens on the next IDR plan.
    Failed,
}

/// The `fallback` tiles the GPU's own CDF 5/3 compact list does not already
/// cover. `in_compact_list` holds the flat indices of that list.
pub(super) fn fallback_not_in_compact_list(
    fallback: &[(u32, u32)],
    cols: u32,
    in_compact_list: &std::collections::HashSet<u32>,
) -> Vec<(u32, u32)> {
    fallback
        .iter()
        .copied()
        .filter(|&(x, y)| !in_compact_list.contains(&(y * cols + x)))
        .collect()
}

/// Why `analyse` produced nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalyseError {
    /// An unchanged tick the backend cannot honour: the producer's claim, not
    /// a GPU fault. The loop drops the frame quietly and tells the producer.
    Refused(String),
    /// The GPU stage failed; the loop logs it and counts it.
    Failed(String),
}

/// An unchanged tick the processor refused is the producer's claim, not a GPU
/// fault; every other error is a failure of the stage.
impl From<GpuError> for AnalyseError {
    fn from(e: GpuError) -> Self {
        match e {
            GpuError::UnchangedRefused(why) => Self::Refused(why),
            // Listed, not `_`: a new `GpuError` variant must be placed here
            // on purpose (a refusal quietly counted as a failure, or the
            // reverse, is the bug this seam exists to prevent).
            e @ (GpuError::Vk(_)
            | GpuError::Loader(_)
            | GpuError::NoDevice(_)
            | GpuError::NoMemoryType { .. }
            | GpuError::NoMemory(_)
            | GpuError::TooManyTiles { .. }
            | GpuError::Io(_)
            | GpuError::Geometry(_)
            | GpuError::Import(_)
            | GpuError::Cdf53Encode(_)) => Self::Failed(e.to_string()),
            #[cfg(test)]
            e @ GpuError::Injected(_) => Self::Failed(e.to_string()),
        }
    }
}

impl From<String> for AnalyseError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl std::fmt::Display for AnalyseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(e) | Self::Failed(e)) = self;
        f.write_str(e)
    }
}

/// See the module docs.
pub trait FrameBackend: Send {
    /// Apply a control. Controls are applied in the order the loop issued them.
    fn apply(&mut self, control: Control);

    /// GPU stage. `escalation` is the flat tile indices to encode for
    /// escalation in the same command buffer. Errors carry the message the
    /// loop logs before falling back to the CPU path.
    fn analyse(
        &mut self,
        frame: &FrameSubmission,
        escalation: &[u32],
        want_diag: bool,
    ) -> Result<Analysed, AnalyseError>;

    /// H.264 arm: execute the `RefManager`'s plan. A backend without plan support answers
    /// [`H264Reply::Unavailable`].
    fn finish_h264_planned(&mut self, frame: &FrameSubmission, req: &H264Request) -> H264Reply {
        let _ = (frame, req);
        H264Reply::Unavailable {
            process_wide: true,
            why: "this frame backend executes no plans".into(),
        }
    }

    /// Tile arm.
    fn finish_tile(&mut self, frame: &FrameSubmission, req: &TileRequest<'_>) -> TileOut;

    /// The loop will not use this frame's outputs.
    fn finish_discard(&mut self);

    /// Free the image kept of the last frame ([`ScreenImage::Kept`]), if any.
    /// The loop calls this between frames, after it has committed the last
    /// one (its commit may still ask for tiles of that image, see
    /// [`Self::encode_cdf53_frame_tiles`]), once no tile's state can make it
    /// ask a tick for an encode from the screen (`IoBridge::screen_may_be_read`).
    /// The ticks that follow are still applied.
    fn release_screen(&mut self) {}

    /// CDF 5/3 encode of the given 32x32 BGRA tiles (4096 bytes each): one
    /// [`Cdf53Encoded`] per tile, in order. For tiles the frame's own compact
    /// pass did not list and no tile encoder can carry (see
    /// `dispatch_dirty_tiles_via_scheduler`). Independent of any frame in
    /// flight: it reads the tiles it is given, not the GPU's outputs. One GPU
    /// round trip per 512 tiles.
    fn encode_cdf53_tiles(&mut self, tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String>;

    /// CDF 5/3 encode of the tiles `(x, y)` of the frame `finish_tile` last
    /// finished, read from the backend's own image of that frame: one
    /// [`Cdf53Encoded`] per tile, in order. What
    /// [`Self::encode_cdf53_tiles`] is to a frame whose pixels the loop
    /// holds, for a frame it holds none of ([`PixelSource::Gpu`]). `Err`,
    /// with nothing encoded, when the backend holds no image of that frame.
    ///
    /// The image of a frame left on the GPU lives from its `analyse` to the
    /// [`Self::release_screen`] or the `analyse` that follows, whatever the
    /// tile states: `finish_tile` reads it, then this call, which the loop
    /// makes while it commits the frame. The loop sends `release_screen` only
    /// once that commit is done.
    fn encode_cdf53_frame_tiles(
        &mut self,
        tiles: &[(u32, u32)],
    ) -> Result<Vec<Cdf53Encoded>, String> {
        let _ = tiles;
        Err("this frame backend keeps no image of a frame".into())
    }
}

/// The stream a planned request opens: its picture size, rate and frame rate,
/// and the VA-API device the daemon's config named.
fn stream_config_for(req: &H264Request, dims: (u32, u32)) -> StreamConfig {
    StreamConfig {
        rate: req.rate,
        device: req.vaapi_device.clone(),
        ..StreamConfig::new(dims.0, dims.1, req.fps, req.rate.bps)
    }
}

/// The first rung of the ladder: libva-direct, when the machine has it.
fn open_direct(cfg: &StreamConfig) -> Result<Box<dyn H264Backend>, BackendError> {
    let mut b = VaapiDirect::new();
    b.open(cfg)?;
    Ok(Box::new(b))
}

fn open_openh264(
    cfg: &StreamConfig,
    lib: Option<&std::path::Path>,
) -> Result<Box<dyn H264Backend>, BackendError> {
    let mut b = OpenH264Backend::new(lib.map(std::path::Path::to_path_buf));
    b.open(cfg)?;
    Ok(Box::new(b))
}

/// Why libva-direct cannot serve this process, once a probe found out: the
/// next stream does not probe again (each IDR would otherwise open and fail
/// the same way). Per process, like the machine it describes, whatever device
/// a request names: a daemon has one config, and a restart picks up a new
/// device.
static DIRECT_PROBE_FAILURE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Open the backend a session runs on: libva-direct, then openh264 for
/// `auto`; one of them alone when the operator chose it. `Err` means neither
/// is available and the caller stops offering H.264 (see
/// [`H264Reply::Unavailable`]): `Unavailable` only if every backend tried
/// said it is not here (the machine); `Incapable` or `Driver` if any of them
/// refused or failed on this stream's configuration (see
/// [`unavailable_scope`]).
///
/// A libva-direct open that fails as *unavailable* (no device, driver or
/// entrypoint) is a probe result about the machine and is remembered in
/// `probe`; later calls go straight to the next backend. *Incapable* is about
/// the stream asked for (a picture under 128x128, a rate-control mode the
/// driver lacks for this configuration), so a later, larger stream can still
/// open: it is not remembered, and neither is a fault at run time.
fn open_backend(
    choice: H264BackendChoice,
    cfg: &StreamConfig,
    direct: impl FnOnce(&StreamConfig) -> Result<Box<dyn H264Backend>, BackendError>,
    openh264: impl FnOnce(&StreamConfig) -> Result<Box<dyn H264Backend>, BackendError>,
    probe: &std::sync::OnceLock<String>,
) -> Result<Box<dyn H264Backend>, BackendError> {
    let try_direct = |cfg: &StreamConfig| -> Result<Box<dyn H264Backend>, BackendError> {
        if let Some(why) = probe.get() {
            return Err(BackendError::Unavailable(why.clone()));
        }
        direct(cfg).inspect_err(|e| {
            if matches!(e, BackendError::Unavailable(_)) {
                let _ = probe.set(e.to_string());
            }
        })
    };
    match choice {
        H264BackendChoice::Vaapi => try_direct(cfg),
        H264BackendChoice::Openh264 => openh264(cfg),
        H264BackendChoice::Auto => match try_direct(cfg) {
            Ok(b) => Ok(b),
            Err(first) => {
                // Said once: afterwards the cached probe makes this the same
                // line on every IDR.
                tracing::info!(
                    target: LOG_TARGET,
                    "libva-direct H.264 unavailable ({first}); trying openh264"
                );
                openh264(cfg).map_err(|second| {
                    let both = format!("{first}; {second}");
                    // "Unavailable" is the machine, and only when every
                    // backend tried said so (no device, no library). If any
                    // of them refused this configuration or failed at open,
                    // that is about this stream: a later, smaller one may
                    // still open.
                    if matches!(first, BackendError::Unavailable(_))
                        && matches!(second, BackendError::Unavailable(_))
                    {
                        BackendError::Unavailable(both)
                    } else {
                        BackendError::Incapable(both)
                    }
                })
            }
        },
    }
}

/// Whether an open failure is a fact about the machine (a latch for the
/// process) rather than about one stream's configuration (picture size, level,
/// frame rate) or a transient driver failure, which a later, different stream
/// may not share. Only `Unavailable` (no device, no library) is the machine.
fn unavailable_scope(e: &BackendError) -> bool {
    matches!(e, BackendError::Unavailable(_))
}

/// What a failed open becomes: "H.264 unavailable", with the scope
/// [`unavailable_scope`] gives it.
fn open_failure_reply(e: &BackendError) -> H264Reply {
    H264Reply::Unavailable {
        process_wide: unavailable_scope(e),
        why: e.to_string(),
    }
}

/// One planned frame through `backend`: the rate, the receiver's feedback in
/// order, then the picture.
#[allow(
    clippy::disallowed_methods,
    reason = "times the encode call on the worker thread: real CPU cost, which a paused tokio clock would report as zero"
)]
pub(crate) fn encode_planned(
    backend: &mut dyn H264Backend,
    view: &Nv12View<'_>,
    req: &H264Request,
) -> Result<EncodedAu, BackendError> {
    backend.set_rate(req.rate);
    for fb in &req.feedback {
        backend.feedback(*fb);
    }
    let t = std::time::Instant::now();
    let mut au = backend.encode(view, &req.plan, &req.refs)?;
    let took = std::time::Instant::now().saturating_duration_since(t);
    au.meta.encode_us = u32::try_from(took.as_micros()).unwrap_or(u32::MAX);
    Ok(au)
}

/// A plan-executing backend, the frame size and the choice it was opened for.
type OpenedBackend = (Box<dyn H264Backend>, (u32, u32), H264BackendChoice);

/// The production backend: a Vulkan `GpuFrameProcessor` and, lazily, the
/// H.264 backend the ladder picked.
pub(crate) struct GpuBackend {
    processor: GpuFrameProcessor,
    /// The plan-executing backend, the frame size it was opened for and the
    /// choice that opened it (a demotion changes the choice, which reopens at
    /// the next IDR). `None` until the first planned frame.
    direct: Option<OpenedBackend>,
    /// The GPU outputs of the frame in flight, between `analyse` and `finish_*`.
    held: Option<FrameAnalysis>,
    /// Consecutive frames with a refused GPU record, for the doubling log rule
    /// (a persistent shader fault must not write a line per frame).
    refused_record_frames: u32,
    /// What the tile path copied out of dma-buf frames through a CPU mapping.
    dmabuf_readback: DmabufReadbackStats,
    /// The frame `finish_tile` last finished is the dma-buf frame whose
    /// image the processor keeps (`GpuFrameProcessor::dmabuf_screen_size`),
    /// and its pixels were left there ([`PixelSource::Gpu`]). Cleared by the
    /// next `analyse`, which replaces that image, and by `release_screen`,
    /// which frees it.
    frame_on_gpu: bool,
}

/// The tile path's CPU reads of dma-buf frames, since the backend started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DmabufReadbackStats {
    /// Dma-buf frames the tile path finished, whether or not it read any
    /// pixel of them.
    pub frames: u64,
    /// Bytes of them copied to the CPU: out of a mapping of the dma-buf, or
    /// read back from the image the GPU keeps of it.
    pub copied_bytes: u64,
    /// `stride * height` of the same frames: what whole copies would have been.
    pub frame_bytes: u64,
}

/// The pixel rectangles of the `tiles` (flat indices) of `grid`, one per run
/// of neighbours in a tile row. An index off the grid is ignored.
fn tile_rects(
    grid: &crate::tile::TileGrid,
    tiles: impl Iterator<Item = u32>,
) -> Vec<crate::capture::dmabuf::PixelRect> {
    use crate::tile::TILE_SIZE;
    let mut wanted = vec![false; (grid.cols * grid.rows) as usize];
    for flat in tiles {
        if let Some(w) = wanted.get_mut(flat as usize) {
            *w = true;
        }
    }
    let mut rects = Vec::new();
    for (y, row) in (0u32..).zip(wanted.chunks(grid.cols.max(1) as usize)) {
        let rows = y * TILE_SIZE..((y + 1) * TILE_SIZE).min(grid.height);
        let mut x = 0;
        while x < grid.cols {
            if !row[x as usize] {
                x += 1;
                continue;
            }
            let start = x;
            while x < grid.cols && row[x as usize] {
                x += 1;
            }
            rects.push((
                start * TILE_SIZE..(x * TILE_SIZE).min(grid.width),
                rows.clone(),
            ));
        }
    }
    rects
}

impl GpuBackend {
    pub(crate) fn new(processor: GpuFrameProcessor) -> Self {
        Self {
            processor,
            direct: None,
            held: None,
            refused_record_frames: 0,
            dmabuf_readback: DmabufReadbackStats::default(),
            frame_on_gpu: false,
        }
    }

    /// What the tile path copied out of dma-buf frames so far.
    #[cfg(test)]
    pub(crate) fn dmabuf_readback_stats(&self) -> DmabufReadbackStats {
        self.dmabuf_readback
    }

    /// Where the tile path reads `frame`'s pixels from, for a frame that
    /// does not stay on the GPU ([`Self::stays_on_gpu`]). A dma-buf frame is
    /// read back through a CPU mapping: only `tiles` (flat indices) when the
    /// caller knows which tiles it will read, the whole frame otherwise.
    fn pixel_source(
        &mut self,
        frame: &FrameSubmission,
        tiles: Option<&[u32]>,
    ) -> Result<PixelSource, String> {
        // The CPU path populates `frame.pixels`; the GPU/DMA-BUF path leaves
        // it empty.
        if frame.content == crate::frame_damage::Content::Unchanged {
            // Nothing is dirty on an unchanged tick, so nothing reads pixels.
            return Ok(PixelSource::Owned(Vec::new()));
        }
        if !frame.pixels.is_empty() {
            return Ok(PixelSource::Frame);
        }
        let read = self.read_dmabuf(frame, tiles)?;
        self.count_dmabuf_frame(frame);
        Ok(PixelSource::Readback(read))
    }

    /// Copy `frame`'s dma-buf out through a CPU mapping, and count the bytes:
    /// only `tiles` (flat indices) when given, the whole frame otherwise.
    fn read_dmabuf(
        &mut self,
        frame: &FrameSubmission,
        tiles: Option<&[u32]>,
    ) -> Result<ReadbackFrame, String> {
        let Some(fd) = frame.dmabuf_fd.as_ref() else {
            return Err(
                "TileCodec mode but no pixels and no DMA-BUF fd; skipping frame".to_string(),
            );
        };
        let grid = crate::tile::TileGrid::try_new(frame.width, frame.height).ok();
        let read = match (tiles, grid) {
            (Some(tiles), Some(grid)) => crate::capture::dmabuf::readback_dmabuf_rects(
                fd.as_fd(),
                frame.height,
                frame.stride,
                &tile_rects(&grid, tiles.iter().copied()),
            ),
            _ => crate::capture::dmabuf::readback_dmabuf(
                fd.as_fd(),
                frame.width,
                frame.height,
                frame.stride,
            ),
        };
        let read = read.map_err(|e| {
            format!(
                "DMA-BUF readback failed in TileCodec mode: {e}; \
                 skipping frame to avoid emitting zero-filled tiles"
            )
        })?;
        self.dmabuf_readback.copied_bytes += read.copied_bytes() as u64;
        Ok(read)
    }

    /// Count a dma-buf frame the tile path finished, after what it copied of
    /// it was counted, and say where the totals stand.
    fn count_dmabuf_frame(&mut self, frame: &FrameSubmission) {
        let stats = &mut self.dmabuf_readback;
        stats.frames += 1;
        stats.frame_bytes += u64::from(frame.stride) * u64::from(frame.height);
        // At each doubling, so a session of any length writes a handful of lines.
        if stats.frames.is_power_of_two() {
            tracing::info!(target: LOG_TARGET,
                frames = stats.frames,
                copied_bytes = stats.copied_bytes,
                frame_bytes = stats.frame_bytes,
                "dmabuf tile readback (bytes of dma-buf frames the tile path copied to the \
                 CPU, through a mapping or back from the GPU, against the size of those \
                 frames; cumulative)");
        }
    }

    /// Whether the tile path leaves `frame`'s pixels on the GPU: a dma-buf
    /// frame the processor imported and kept whole in an image of its own, so
    /// the fallback tiles are encoded from that image and no dirty tile is
    /// copied to the CPU. Not so for a frame with pixels on the CPU, a
    /// dma-buf the GPU refused to import (read through a CPU mapping by the
    /// processor already), a frame whose image was given up before its finish
    /// (`Control::ForgetDamage`), or a `cdf53-diag` build, whose comparison
    /// reads the pixels of the dirty tiles.
    fn stays_on_gpu(&self, frame: &FrameSubmission) -> bool {
        !cfg!(feature = "cdf53-diag")
            && frame.content != crate::frame_damage::Content::Unchanged
            && frame.pixels.is_empty()
            && frame.dmabuf_fd.is_some()
            && self.processor.dmabuf_screen_size() == Some((frame.width, frame.height))
    }

    /// CDF 5/3 encodings of the tiles `(x, y)` of the dma-buf frame the
    /// processor keeps, read from its image on the GPU.
    fn encode_screen_tiles(&mut self, tiles: &[(u32, u32)]) -> Result<Vec<Cdf53Encoded>, String> {
        use crate::tile::TILE_SIZE;
        let (w, h) = self
            .processor
            .dmabuf_screen_size()
            .ok_or("no image of the last dma-buf frame is kept")?;
        let (cols, rows) = (w.div_ceil(TILE_SIZE), h.div_ceil(TILE_SIZE));
        let flat = tiles
            .iter()
            .map(|&(x, y)| {
                (x < cols && y < rows)
                    .then_some(y * cols + x)
                    .ok_or_else(|| format!("tile ({x}, {y}) is off the {cols}x{rows} grid"))
            })
            .collect::<Result<Vec<u32>, String>>()?;
        self.processor
            .encode_cdf53_screen_tiles(&flat)
            .map_err(|e| e.to_string())
    }

    /// The processor, for the tests that tamper with a frame's records between
    /// `analyse` and `finish_tile`.
    #[cfg(test)]
    pub(crate) fn processor_mut(&mut self) -> &mut GpuFrameProcessor {
        &mut self.processor
    }

    /// Consecutive frames with a refused GPU record, as of the last `finish_tile`.
    #[cfg(test)]
    pub(crate) fn refused_record_frames(&self) -> u32 {
        self.refused_record_frames
    }

    /// Encode the tiles whose GPU records were refused again, as new tiles, from
    /// the frame's own pixels, with the CPU encoder (`Cdf53Encoded::of_tile`,
    /// the oracle the start-up self-test holds the shader to): the dirty ones
    /// first, then the escalation ones. The GPU is not asked again: a tile its
    /// shader deterministically gets wrong would be refused again, every frame.
    /// Each tile is encoded on its own, so one cannot sink the others. `None`
    /// only when there are no pixels to extract from (an unchanged tick) or no
    /// grid; the caller invalidates the baseline then.
    fn reencode_refused(
        grid: Option<&crate::tile::TileGrid>,
        source_pixels: &[u8],
        stride: u32,
        cols: u32,
        dirty: &[Cdf53Tile],
        refused_dirty: &[(usize, u32)],
        refused_escalation: &[(usize, u32)],
    ) -> Option<Vec<Cdf53Encoded>> {
        // An unchanged tick has no pixels to extract from.
        let grid = grid.filter(|_| !source_pixels.is_empty())?;
        let coords = refused_dirty
            .iter()
            .map(|&(pos, _)| (u32::from(dirty[pos].tile_x), u32::from(dirty[pos].tile_y)))
            .chain(
                refused_escalation
                    .iter()
                    .map(|&(_, flat)| (flat % cols, flat / cols)),
            );
        Some(
            coords
                .map(|(x, y)| {
                    Cdf53Encoded::of_tile(&grid.extract_tile(source_pixels, stride, x, y))
                })
                .collect(),
        )
    }
}

/// Why a listed dirty slot with no record in the records buffer is refused.
const NO_RECORD: &str = "the slot has no record in the records buffer";

impl FrameBackend for GpuBackend {
    fn encode_cdf53_tiles(&mut self, tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, String> {
        debug_assert!(
            self.held.is_none(),
            "encode_cdf53_tiles during a frame in flight"
        );
        self.processor
            .encode_cdf53_tiles(tiles)
            .map_err(|e| e.to_string())
    }

    fn encode_cdf53_frame_tiles(
        &mut self,
        tiles: &[(u32, u32)],
    ) -> Result<Vec<Cdf53Encoded>, String> {
        debug_assert!(
            self.held.is_none(),
            "encode_cdf53_frame_tiles during a frame in flight"
        );
        if !self.frame_on_gpu {
            return Err("the last frame finished was not left on the GPU".into());
        }
        self.encode_screen_tiles(tiles)
    }

    fn apply(&mut self, control: Control) {
        match control {
            Control::InvalidateBaseline(n) => self.processor.invalidate_baseline(n),
            Control::ForgetDamage => self.processor.forget_damage(),
        }
    }

    fn analyse(
        &mut self,
        frame: &FrameSubmission,
        escalation: &[u32],
        want_diag: bool,
    ) -> Result<Analysed, AnalyseError> {
        self.held = None;
        self.frame_on_gpu = false;
        self.processor.set_escalation_candidates(escalation);
        let borrowed_fd = frame.dmabuf_fd.as_ref().map(|fd| fd.as_fd());
        let result = match borrowed_fd {
            _ if frame.content == crate::frame_damage::Content::Unchanged => self
                .processor
                .process_frame_unchanged(frame.width, frame.height),
            Some(fd) => {
                let result =
                    self.processor
                        .process_frame(fd, frame.width, frame.height, frame.stride);
                if self.processor.last_ingest_tier() == Some(IngestTier::CpuMmap)
                    && let Some(dmabuf) = &frame.dmabuf_fd
                {
                    dmabuf.note_cpu_ingest();
                }
                result
            }
            None => self.processor.process_frame_from_pixels_damaged(
                &frame.pixels,
                frame.width,
                frame.height,
                frame.stride,
                &frame.damage,
            ),
        };
        let analysis = result?;
        // The view ends with `diag` below; `held` keeps only the plain analysis.
        let view = self.processor.outputs(&analysis).map_err(|e| {
            debug_assert!(false, "a frame's own analysis is stale: {e}");
            AnalyseError::Failed(e.to_string())
        })?;
        let ta = view.tile_analysis_slice();
        let dirty_analysis = analysis
            .dirty_tiles
            .iter()
            .map(|&idx| ta.get(idx as usize).copied())
            .collect();
        let diag = want_diag.then(|| GpuDiag {
            tile_analysis_is_null: ta.is_empty(),
            tile_analysis_len: analysis.tile_analysis_len,
            tile_analysis_slice_len: ta.len(),
            first_nonzero: ta
                .iter()
                .take(2048)
                .enumerate()
                .find(|(_, t)| t.count != 0)
                .map(|(i, t)| (i, t.count, t.edge_density_thou)),
        });
        let out = Analysed {
            dirty_tiles: analysis.dirty_tiles.clone(),
            dirty_faint: analysis.dirty_faint.clone(),
            dirty_analysis,
            palrle_compact_count: analysis.palrle_compact_count,
            frame_palette_set_count: analysis.frame_palette_set_count,
            screen: if self.processor.dmabuf_screen_is_kept() {
                ScreenImage::Kept
            } else if self.processor.dmabuf_screen_is_released() {
                ScreenImage::Released
            } else {
                ScreenImage::Persistent
            },
            diag,
        };
        self.held = Some(analysis);
        Ok(out)
    }

    fn release_screen(&mut self) {
        #[cfg(test)]
        let _gpu = crate::gpu_test_lock::lock();
        debug_assert!(
            self.held.is_none(),
            "release_screen during a frame in flight"
        );
        self.frame_on_gpu = false;
        self.processor.release_dmabuf_screen();
    }

    fn finish_h264_planned(&mut self, frame: &FrameSubmission, req: &H264Request) -> H264Reply {
        // The tests of this binary share one GPU: the lock is reentrant on this
        // (the worker) thread, and no test thread may hold it while waiting for
        // the worker.
        #[cfg(test)]
        let _gpu = crate::gpu_test_lock::lock();
        let Some(analysis) = self.held.take() else {
            return H264Reply::Nothing;
        };
        let dims = (analysis.nv12_width, analysis.nv12_height);
        if self
            .direct
            .as_ref()
            .is_none_or(|(_, d, c)| *d != dims || *c != req.backend)
        {
            // A stream starts, or changes size, on an IDR; anything else
            // means the loop's plan outlived the backend it was made for.
            if req.plan.kind != PicKind::Idr {
                self.direct = None;
                return H264Reply::Failed;
            }
            self.direct = None;
            let cfg = stream_config_for(req, dims);
            let lib = req.openh264_lib.as_deref();
            match open_backend(
                req.backend,
                &cfg,
                open_direct,
                |c| open_openh264(c, lib),
                &DIRECT_PROBE_FAILURE,
            ) {
                Ok(b) => self.direct = Some((b, dims, req.backend)),
                Err(e) => return open_failure_reply(&e),
            }
        }
        let _ = frame;
        // The view borrows the processor only (a disjoint field from `direct`),
        // for the encode below; nothing can start a frame meanwhile.
        let out = match self.processor.outputs(&analysis) {
            Ok(out) => out,
            Err(e) => {
                debug_assert!(false, "a held analysis went stale: {e}");
                return H264Reply::Failed;
            }
        };
        let Some(data) = out.nv12() else {
            return H264Reply::Failed;
        };
        let view = Nv12View {
            data,
            width: dims.0,
            height: dims.1,
            y_stride: analysis.nv12_y_stride as usize,
            uv_stride: analysis.nv12_uv_stride as usize,
            uv_offset: analysis.nv12_uv_offset as usize,
        };
        let Some((backend, _, _)) = self.direct.as_mut() else {
            return H264Reply::Failed;
        };
        match encode_planned(backend.as_mut(), &view, req) {
            Ok(au) => H264Reply::Coded(CodedAu(au, backend.name())),
            Err(e) => {
                tracing::warn!(target: LOG_TARGET, "acked-reference H.264 encode failed: {e}");
                self.direct = None;
                H264Reply::Failed
            }
        }
    }

    fn finish_tile(&mut self, frame: &FrameSubmission, req: &TileRequest<'_>) -> TileOut {
        let analysis = self.held.take();
        let empty = |pixels| TileOut {
            pixels,
            palrle: OwnedPalRle::default(),
            cdf53_dirty: Vec::new(),
            cdf53_escalation: Vec::new(),
            cdf53_fallback: Vec::new(),
            timings: TileTimings::default(),
        };

        // Without the frame's analysis nothing says which tiles the loop will
        // read: it gets the whole frame.
        let Some(analysis) = analysis else {
            return empty(self.pixel_source(frame, None));
        };
        // The frame's GPU outputs, lent by the processor for the reads below.
        // The view borrows it shared, so it must be dead before the pixel
        // source, the re-encode and the fallback encode (`&mut`) further down:
        // the borrow checker enforces that.
        let out = match self.processor.outputs(&analysis) {
            Ok(out) => out,
            Err(e) => {
                debug_assert!(false, "a held analysis went stale: {e}");
                return empty(self.pixel_source(frame, None));
            }
        };

        let tiles = (req.cols * req.rows) as usize;
        let cols = req.cols;
        let trace_on = super::frame::stage_trace_enabled();
        let mut timings = TileTimings::default();
        let mut lap = super::frame::Lap::new(trace_on);

        // PalRle inputs, clamped as the in-place reader clamped them.
        let count = clamp_gpu_tile_count(analysis.palrle_compact_count, tiles);
        let compact = out.palrle_compact_list_slice();
        let ids = out.per_tile_frame_palette_id_slice();
        let palrle = OwnedPalRle {
            compact_list: compact[..count.min(compact.len())].to_vec(),
            palette_ids: ids[..count.min(ids.len())].to_vec(),
            folded_into: out.folded_into_slice().to_vec(),
            palette_set: out.frame_palette_set_slice().to_vec(),
            index: out.palrle_index(tiles).to_vec(),
        };

        // Dirty CDF 5/3 tiles: the GPU compact list, one record per compact
        // slot. A record the checks refuse keeps its place in the list with an
        // empty placeholder, filled below by encoding the tile again.
        let mut cdf53_dirty = Vec::new();
        let mut in_dirty_list = std::collections::HashSet::new();
        // `(position in cdf53_dirty, flat tile index)` of the refused records,
        // the same for the escalation slots, and the first refusal's reason.
        let mut refused_dirty: Vec<(usize, u32)> = Vec::new();
        let mut refused_escalation: Vec<(usize, u32)> = Vec::new();
        let mut first_refusal: Option<String> = None;
        lap.lap_ns();
        // The view clamps the count the GPU wrote to the frame's tile count
        // before it sizes the list.
        for (slot, &flat_tile_idx) in out.cdf53_compact_list().iter().take(tiles).enumerate() {
            // Also GPU-written: an index off the grid would address
            // the wrong tile (`TileCoord::from_flat` checks the wire range too).
            if flat_tile_idx as usize >= tiles {
                continue;
            }
            // `None` (no record for a slot the compact list names) is a
            // refusal like any other: dropping the tile silently would leave
            // the screen stale until something else dirtied it.
            let encoded = out
                .cdf53_encoded_for(slot)
                .map(|r| r.map_err(|e| e.to_string()))
                .unwrap_or_else(|| Err(NO_RECORD.to_string()));
            #[cfg(feature = "cdf53-diag")]
            let Some(coeffs_i32) = out.cdf53_coefficients_for(slot) else {
                continue;
            };
            let Some(coord) = crate::tile::TileCoord::from_flat(flat_tile_idx, cols) else {
                continue;
            };
            in_dirty_list.insert(flat_tile_idx);
            let encoded = match encoded {
                Ok(e) => e,
                Err(e) => {
                    first_refusal.get_or_insert(e);
                    refused_dirty.push((cdf53_dirty.len(), flat_tile_idx));
                    Cdf53Encoded {
                        present_passes: 0,
                        passes: Vec::new(),
                    }
                }
            };
            cdf53_dirty.push(Cdf53Tile {
                tile_x: coord.x,
                tile_y: coord.y,
                encoded,
                // The GPU writes i32-wide values; the coefficients are i16
                // (high bits are sign extension).
                #[cfg(feature = "cdf53-diag")]
                coeffs_i16: coeffs_i32
                    .iter()
                    .map(|&v| {
                        #[allow(
                            clippy::cast_possible_truncation,
                            reason = "the GPU writes i32-wide values; the coefficients are i16 (the high bits are sign extension)"
                        )]
                        let v = v as i16;
                        v
                    })
                    .collect(),
            });
        }

        // Escalation slots: stranded ones always; H.264 escalations unless the
        // tile is (or just became) CDF 5/3 this frame, since re-firing would
        // bump again, supersede the passes just enqueued and encode the same
        // tile twice. A tile in the dirty list becomes CDF 5/3 when the
        // loop commits it, which is why membership counts as "already".
        let mut cdf53_escalation = Vec::with_capacity(req.escalation.len());
        // The loop asks for exactly the candidates it handed to `analyse`, and
        // the GPU dispatched each of them. A slot it did not dispatch holds a
        // previous frame's record; the view does not decode it (`None`), so
        // that is skipped like a slot not encoded, and loud in a debug build.
        debug_assert!(
            req.escalation.len() <= out.escalation_dispatched(),
            "{} escalation slots asked for, {} dispatched",
            req.escalation.len(),
            out.escalation_dispatched()
        );
        if !req.escalation.is_empty() {
            for (slot, s) in req.escalation.iter().enumerate() {
                if !s.stranded && (s.tile_is_cdf53 || in_dirty_list.contains(&s.tile_idx)) {
                    cdf53_escalation.push(None);
                    continue;
                }
                match out.escalation_encoded_for(slot) {
                    Some(Ok(e)) => cdf53_escalation.push(Some(e)),
                    Some(Err(e)) => {
                        first_refusal.get_or_insert_with(|| e.to_string());
                        refused_escalation.push((slot, s.tile_idx));
                        cdf53_escalation.push(None);
                    }
                    None => cdf53_escalation.push(None),
                }
            }
        }
        timings.payload_copy_ns += lap.lap_ns();
        // The view is dead from here: the re-encode and the fallback encode
        // below take `&mut self.processor`.

        // A dma-buf frame the processor kept whole stays on the GPU: its
        // fallback tiles are encoded from that image, and the loop takes a
        // solid tile's colour from the analysis. Only the tiles of a refused
        // record are read back, when there is one.
        let on_gpu = self.stays_on_gpu(frame);
        self.frame_on_gpu = on_gpu;
        // Otherwise, the pixels the tile path reads: the dirty and escalation
        // re-encodes of a refused record and the fallback tiles here, then
        // the loop's own (a solid tile's colour, a fallback tile it encodes
        // at commit), all from the same source and all of dirty tiles, but
        // for the escalation tiles encoded again. Those are all such a
        // dma-buf frame is read back for.
        let pixels = if on_gpu {
            Ok(PixelSource::Gpu)
        } else {
            let read_tiles: Vec<u32> = analysis
                .dirty_tiles
                .iter()
                .copied()
                .chain(in_dirty_list.iter().copied())
                .chain(refused_escalation.iter().map(|&(_, flat)| flat))
                .chain(req.fallback.iter().map(|&(x, y)| y * cols + x))
                .collect();
            self.pixel_source(frame, Some(&read_tiles))
        };
        if pixels.is_err() {
            return empty(pixels);
        }
        let source_pixels: &[u8] = match &pixels {
            Ok(PixelSource::Frame) => &frame.pixels,
            Ok(PixelSource::Readback(rb)) => rb,
            Ok(PixelSource::Owned(v)) => v,
            Ok(PixelSource::Gpu) | Err(_) => &[],
        };

        // The grid is the frame's own (`process_frame` refuses a picture the
        // wire cannot address before it reaches the worker); a frame that has
        // none has no valid tile coordinates to extract or to encode.
        let grid = crate::tile::TileGrid::try_new(frame.width, frame.height);

        // A refused record: the tile is encoded again, as a new tile, from this
        // frame's pixels, by the CPU encoder (not the shader that was just
        // refused), and takes the place the record had. Without pixels (an
        // unchanged tick: idle escalation happens on exactly those) the
        // baseline is invalidated so the next frame repaints the tile.
        if !refused_dirty.is_empty() || !refused_escalation.is_empty() {
            self.refused_record_frames = self.refused_record_frames.saturating_add(1);
            if super::frame::log_gpu_failure(self.refused_record_frames) {
                tracing::warn!(target: LOG_TARGET,
                    refused = refused_dirty.len() + refused_escalation.len(),
                    first_reason = first_refusal.as_deref().unwrap_or(""),
                    frames_in_a_row = self.refused_record_frames,
                    "cdf53 GPU record refused");
            }
            lap.lap_ns();
            // A frame left on the GPU has no pixels here: the refused tiles,
            // and only they, are read back from the image the processor keeps.
            let redone = if on_gpu {
                let refused: Vec<u32> = refused_dirty
                    .iter()
                    .chain(&refused_escalation)
                    .map(|&(_, flat)| flat)
                    .collect();
                match self.processor.read_screen_tiles(&refused) {
                    Ok(tiles) => {
                        self.dmabuf_readback.copied_bytes +=
                            tiles.iter().map(|t| t.len() as u64).sum::<u64>();
                        Some(tiles.iter().map(|t| Cdf53Encoded::of_tile(t)).collect())
                    }
                    Err(e) => {
                        tracing::warn!(target: LOG_TARGET, error = %e,
                            "cdf53 refused records: the tiles could not be read back");
                        None
                    }
                }
            } else {
                Self::reencode_refused(
                    grid.as_ref().ok(),
                    source_pixels,
                    frame.stride,
                    cols,
                    &cdf53_dirty,
                    &refused_dirty,
                    &refused_escalation,
                )
            };
            match redone {
                Some(encodings) => {
                    let (dirty_enc, esc_enc) = encodings.split_at(refused_dirty.len());
                    for (&(pos, _), e) in refused_dirty.iter().zip(dirty_enc) {
                        cdf53_dirty[pos].encoded = e.clone();
                    }
                    for (&(slot, _), e) in refused_escalation.iter().zip(esc_enc) {
                        cdf53_escalation[slot] = Some(e.clone());
                    }
                }
                None => {
                    // Keep the dirty list's order, minus the tiles that have no
                    // encoding; the escalation `None`s stay.
                    let gone: std::collections::HashSet<usize> =
                        refused_dirty.iter().map(|&(pos, _)| pos).collect();
                    let mut i = 0;
                    cdf53_dirty.retain(|_| {
                        let keep = !gone.contains(&i);
                        i += 1;
                        keep
                    });
                    tracing::warn!(target: LOG_TARGET,
                        tiles = refused_dirty.len() + refused_escalation.len(),
                        "cdf53 refused records have no pixels to be encoded again from; \
                         the baseline is invalidated so the next frame repaints them");
                    self.processor.invalidate_baseline(1);
                }
            }
            timings.fallback_encode_ns += lap.lap_ns();
        } else {
            self.refused_record_frames = 0;
        }

        // Tiles no tile encoder will carry: encode them on the GPU in one
        // round trip, here, off the loop.
        let mut cdf53_fallback = Vec::new();
        // Tiles already in the GPU's compact list are encoded above and become
        // CDF 5/3 when the loop commits them; encoding them again would be
        // a wasted full-screen GPU round trip after an H.264 exit.
        let fallback = fallback_not_in_compact_list(req.fallback, req.cols, &in_dirty_list);
        if let (Err(e), false) = (&grid, fallback.is_empty()) {
            tracing::error!(target: LOG_TARGET, error = %e, tiles = fallback.len(),
                "cdf53 fallback skipped: the frame has no valid tile grid");
        }
        if let Some(grid) = grid.as_ref().ok().filter(|_| !fallback.is_empty()) {
            lap.lap_ns();
            let encoded = if on_gpu {
                self.encode_screen_tiles(&fallback)
            } else {
                let tiles: Vec<Vec<u8>> = fallback
                    .iter()
                    .map(|&(x, y)| grid.extract_tile(source_pixels, frame.stride, x, y))
                    .collect();
                let refs: Vec<&[u8]> = tiles.iter().map(|t| t.as_slice()).collect();
                self.processor
                    .encode_cdf53_tiles(&refs)
                    .map_err(|e| e.to_string())
            };
            match encoded {
                // One encoding per tile; a short result would leave tiles out
                // of the output without a word.
                Ok(encodings) if encodings.len() == fallback.len() => {
                    cdf53_fallback.extend(fallback.iter().copied().zip(encodings));
                }
                Ok(encodings) => {
                    tracing::warn!(target: LOG_TARGET, tiles = fallback.len(), got = encodings.len(),
                        "cdf53 fallback encode returned the wrong number of tiles in the frame's finish; the commit retries");
                }
                Err(e) => {
                    tracing::warn!(target: LOG_TARGET, error = %e, tiles = fallback.len(),
                        "cdf53 fallback encode failed in the frame's finish; the commit retries");
                }
            }
            timings.fallback_encode_ns += lap.lap_ns();
        }

        if on_gpu {
            self.count_dmabuf_frame(frame);
        }
        TileOut {
            pixels,
            palrle,
            cdf53_dirty,
            cdf53_escalation,
            cdf53_fallback,
            timings,
        }
    }

    fn finish_discard(&mut self) {
        self.held = None;
    }
}

#[cfg(test)]
mod backend_choice_tests {
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::encoder::h264::backend::AuMeta;
    use crate::encoder::h264::refs::{FramePlan, IdrCause, Intent};

    /// Records the calls a backend gets, in order.
    struct Recorder {
        log: Arc<Mutex<Vec<String>>>,
    }

    impl H264Backend for Recorder {
        fn name(&self) -> &'static str {
            "recorder"
        }
        fn open(&mut self, _cfg: &StreamConfig) -> Result<(), BackendError> {
            Ok(())
        }
        fn encode(
            &mut self,
            _nv12: &Nv12View<'_>,
            plan: &FramePlan,
            _refs: &[ResidentRef],
        ) -> Result<EncodedAu, BackendError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("encode {}", plan.frame_seq));
            // Long enough for the stamp around the call to read non-zero.
            std::thread::sleep(std::time::Duration::from_millis(2));
            Ok(EncodedAu {
                payload: vec![0, 0, 0, 1],
                meta: AuMeta {
                    idr: false,
                    header: None,
                    ref_seq: None,
                    params: None,
                    encode_us: 0,
                },
            })
        }
        fn set_rate(&mut self, rate: RateTarget) {
            self.log
                .lock()
                .unwrap()
                .push(format!("set_rate {}", rate.bps));
        }
        fn feedback(&mut self, fb: BackendFeedback) {
            self.log.lock().unwrap().push(format!("feedback {fb:?}"));
        }
    }

    fn cfg() -> StreamConfig {
        StreamConfig::new(128, 128, 30, 1_000_000)
    }

    fn rec(tag: &'static str, calls: &RefCell<Vec<&'static str>>) -> Box<dyn H264Backend> {
        calls.borrow_mut().push(tag);
        Box::new(Recorder {
            log: Arc::default(),
        })
    }

    fn unavailable(tag: &'static str, calls: &RefCell<Vec<&'static str>>) -> BackendError {
        calls.borrow_mut().push(tag);
        BackendError::Unavailable(format!("{tag} is not here"))
    }

    /// Which openers each choice reaches, and in what order.
    #[test]
    fn the_choice_decides_which_backends_are_tried() {
        use H264BackendChoice::*;
        // (choice, direct opens, openh264 opens) -> openers called, success
        let cases: [(H264BackendChoice, bool, bool, &[&str], bool); 7] = [
            (Auto, true, true, &["direct"], true),
            (Auto, false, true, &["direct", "openh264"], true),
            (Auto, false, false, &["direct", "openh264"], false),
            (Vaapi, true, true, &["direct"], true),
            (Vaapi, false, true, &["direct"], false),
            (Openh264, true, true, &["openh264"], true),
            (Openh264, true, false, &["openh264"], false),
        ];
        for (choice, direct_ok, oh_ok, want_calls, want_ok) in cases {
            let calls = RefCell::new(Vec::new());
            let got = open_backend(
                choice,
                &cfg(),
                |_| {
                    if direct_ok {
                        Ok(rec("direct", &calls))
                    } else {
                        Err(unavailable("direct", &calls))
                    }
                },
                |_| {
                    if oh_ok {
                        Ok(rec("openh264", &calls))
                    } else {
                        Err(unavailable("openh264", &calls))
                    }
                },
                &std::sync::OnceLock::new(),
            );
            assert_eq!(
                *calls.borrow(),
                want_calls,
                "{choice:?} direct={direct_ok} openh264={oh_ok}"
            );
            assert_eq!(got.is_ok(), want_ok, "{choice:?} {direct_ok} {oh_ok}");
        }
    }

    /// `auto` is libva-direct, then openh264, and only then "H.264
    /// unavailable".
    #[test]
    fn openh264_is_routed_into_the_planned_path_when_libva_direct_is_not_there() {
        let calls = RefCell::new(Vec::new());
        let r = open_backend(
            H264BackendChoice::Auto,
            &cfg(),
            |_| Err(unavailable("direct", &calls)),
            |_| Ok(rec("openh264", &calls)),
            &std::sync::OnceLock::new(),
        );
        assert!(r.is_ok(), "{:?}", r.err());
        assert_eq!(*calls.borrow(), ["direct", "openh264"]);
        // With neither, the caller gets an Err naming both.
        let calls = RefCell::new(Vec::new());
        let r = open_backend(
            H264BackendChoice::Auto,
            &cfg(),
            |_| Err(unavailable("direct", &calls)),
            |_| Err(unavailable("openh264", &calls)),
            &std::sync::OnceLock::new(),
        );
        let Err(BackendError::Unavailable(why)) = r else {
            panic!("neither opens: {r:?}", r = r.is_ok());
        };
        assert!(why.contains("direct") && why.contains("openh264"), "{why}");
    }

    /// The scope of "unavailable": process-wide only when every backend tried
    /// said it is not here (no library, no device). A backend that refused
    /// this configuration or failed at open makes it a per-size answer, so a
    /// later, smaller stream can still open.
    #[test]
    fn the_scope_of_unavailable_is_the_machine_only_when_every_backend_is_absent() {
        let scope = |choice, direct: BackendError, oh: BackendError| {
            let r = open_backend(
                choice,
                &cfg(),
                |_| Err(direct),
                |_| Err(oh),
                &std::sync::OnceLock::new(),
            );
            unavailable_scope(&r.err().expect("neither opens"))
        };
        let gone = || BackendError::Unavailable("not here".into());
        let big = || BackendError::Incapable("above 1920x1080".into());
        let driver = || BackendError::Driver {
            call: "vaCreateContext",
            detail: "refused".into(),
        };
        use H264BackendChoice::*;
        assert!(scope(Auto, gone(), gone()), "no library: the machine");
        assert!(!scope(Auto, gone(), big()), "the ceiling: this size only");
        assert!(!scope(Auto, big(), big()));
        assert!(
            !scope(Auto, big(), gone()),
            "VA-API refused this size, no libopenh264: this size only"
        );
        assert!(
            !scope(Auto, driver(), gone()),
            "a driver failure at open is not the machine"
        );
        assert!(!scope(Auto, gone(), driver()));
        assert!(scope(Openh264, gone(), gone()));
        assert!(!scope(Openh264, gone(), big()));
        assert!(
            scope(Vaapi, gone(), big()),
            "libva-direct alone is not there"
        );
        assert!(!scope(Vaapi, big(), gone()));
        assert!(!scope(Vaapi, driver(), gone()));
    }

    /// VA-API present, no libopenh264: libva-direct refuses a dual-4K stream,
    /// which is that stream's answer, and the 1080p stream after it opens.
    #[test]
    fn a_refused_4k_stream_without_openh264_does_not_shut_1080p_out() {
        let probe = std::sync::OnceLock::new();
        let uhd = StreamConfig::new(7680, 2160, 30, 8_000_000);
        let r = open_backend(
            H264BackendChoice::Auto,
            &uhd,
            |_| Err(BackendError::Incapable("above level 5.2".into())),
            |_| Err(BackendError::Unavailable("no libopenh264".into())),
            &probe,
        );
        let e = r.err().expect("4K is refused");
        assert!(!unavailable_scope(&e), "{e}");
        assert!(probe.get().is_none(), "Incapable is not remembered");
        let calls = RefCell::new(Vec::new());
        let hd = StreamConfig::new(1920, 1080, 30, 4_000_000);
        let r = open_backend(
            H264BackendChoice::Auto,
            &hd,
            |_| Ok(rec("direct", &calls)),
            |_| Err(BackendError::Unavailable("no libopenh264".into())),
            &probe,
        );
        assert!(r.is_ok());
        assert_eq!(*calls.borrow(), ["direct"]);
    }

    /// `GpuBackend` turns an open failure into its reply through
    /// `open_failure_reply`: nothing but "not here" is a latch.
    #[test]
    fn only_an_absent_backend_is_a_process_wide_open_failure() {
        let process_wide = |e: BackendError| match open_failure_reply(&e) {
            H264Reply::Unavailable { process_wide, .. } => process_wide,
            _ => panic!("an open failure is an Unavailable reply"),
        };
        assert!(process_wide(BackendError::Unavailable("x".into())));
        assert!(!process_wide(BackendError::Incapable("x".into())));
        assert!(!process_wide(BackendError::Driver {
            call: "x",
            detail: "y".into()
        }));
    }

    /// A libva-direct probe that failed is not run again on the next IDR (the
    /// cached result is per process); a fault at run time is not a probe
    /// result; openh264 alone never probes it.
    #[test]
    fn a_failed_libva_direct_probe_is_not_repeated() {
        let probe = std::sync::OnceLock::new();
        let calls = RefCell::new(Vec::new());
        for round in 0..3 {
            let r = open_backend(
                H264BackendChoice::Auto,
                &cfg(),
                |_| Err(unavailable("direct", &calls)),
                |_| Ok(rec("openh264", &calls)),
                &probe,
            );
            assert!(r.is_ok(), "round {round}");
        }
        assert_eq!(
            *calls.borrow(),
            ["direct", "openh264", "openh264", "openh264"],
            "the probe ran once; openh264 served every IDR"
        );
        assert!(
            probe
                .get()
                .is_some_and(|w| w.contains("direct is not here"))
        );
        // `vaapi` alone also reads the cache.
        let calls2 = RefCell::new(Vec::new());
        let r = open_backend(
            H264BackendChoice::Vaapi,
            &cfg(),
            |_| Ok(rec("direct", &calls2)),
            |_| Ok(rec("openh264", &calls2)),
            &probe,
        );
        assert!(r.is_err() && calls2.borrow().is_empty());
        // A driver fault is not the machine's answer.
        let fresh = std::sync::OnceLock::new();
        let _ = open_backend(
            H264BackendChoice::Vaapi,
            &cfg(),
            |_| {
                Err(BackendError::Driver {
                    call: "x",
                    detail: "y".into(),
                })
            },
            |_| unreachable!(),
            &fresh,
        );
        assert!(fresh.get().is_none());
    }

    /// `Incapable` is a statement about one configuration: a small first
    /// stream must not turn libva-direct off for the process.
    #[test]
    fn an_incapable_libva_direct_open_does_not_disable_it_for_later_streams() {
        let probe = std::sync::OnceLock::new();
        let calls = RefCell::new(Vec::new());
        let small = StreamConfig::new(64, 64, 30, 1_000_000);
        let r = open_backend(
            H264BackendChoice::Auto,
            &small,
            |c| {
                assert_eq!((c.width, c.height), (64, 64));
                calls.borrow_mut().push("direct");
                Err(BackendError::Incapable("frame smaller than 128x128".into()))
            },
            |_| Ok(rec("openh264", &calls)),
            &probe,
        );
        assert!(r.is_ok());
        assert!(probe.get().is_none(), "{:?}", probe.get());
        // The next stream is 720p and libva-direct takes it.
        let big = StreamConfig::new(1280, 720, 30, 1_000_000);
        let r = open_backend(
            H264BackendChoice::Auto,
            &big,
            |_| Ok(rec("direct", &calls)),
            |_| unreachable!("libva-direct opens"),
            &probe,
        );
        assert!(r.is_ok());
        assert_eq!(*calls.borrow(), ["direct", "openh264", "direct"]);
    }

    /// The rate, then the receiver's feedback in order, then the picture.
    #[test]
    fn feedback_reaches_the_backend_before_the_frame_is_encoded() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut b = Recorder { log: log.clone() };
        let plan = FramePlan {
            epoch: 0,
            frame_seq: 7,
            kind: PicKind::Healthy,
            idr_cause: None::<IdrCause>,
            nal_ref_idc: 3,
            frame_num: 1,
            poc: 2,
            target: None,
            intent: Intent::Executed,
            mark: None,
            mark_target: false,
            mmco: Vec::new(),
            rplm: Vec::new(),
        };
        let marked = BackendFeedback::LtrMarked {
            idr_pic_id: 1,
            frame_num: 4,
        };
        let recover = BackendFeedback::LtrRecover {
            idr_pic_id: 1,
            last_correct_frame_num: 5,
            current_frame_num: 9,
        };
        let req = H264Request {
            plan,
            refs: Vec::new(),
            fps: 30,
            rate: RateTarget::steady(1_000_000, 30),
            feedback: vec![marked, recover],
            backend: H264BackendChoice::Auto,
            openh264_lib: None,
            vaapi_device: None,
        };
        let data = vec![0u8; 128 * 128 * 3 / 2];
        let view = Nv12View {
            data: &data,
            width: 128,
            height: 128,
            y_stride: 128,
            uv_stride: 128,
            uv_offset: 128 * 128,
        };
        let au = encode_planned(&mut b, &view, &req).unwrap();
        assert!(
            au.meta.encode_us >= 1_000,
            "the encode time was not stamped: {}",
            au.meta.encode_us
        );
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                "set_rate 1000000".to_string(),
                format!("feedback {marked:?}"),
                format!("feedback {recover:?}"),
                "encode 7".to_string(),
            ]
        );
    }

    /// The VA-API device is a property of the request, not of the process: two
    /// requests with different devices open different streams in one process
    /// (it was a `OnceLock` read from the environment).
    #[test]
    fn a_request_carries_its_vaapi_device_into_the_stream_config() {
        let plan = FramePlan {
            epoch: 0,
            frame_seq: 1,
            kind: PicKind::Idr,
            idr_cause: None::<IdrCause>,
            nal_ref_idc: 3,
            frame_num: 0,
            poc: 0,
            target: None,
            intent: Intent::Executed,
            mark: None,
            mark_target: false,
            mmco: Vec::new(),
            rplm: Vec::new(),
        };
        let req = |device: Option<&str>| H264Request {
            plan: plan.clone(),
            refs: Vec::new(),
            fps: 30,
            rate: RateTarget::steady(1_000_000, 30),
            feedback: Vec::new(),
            backend: H264BackendChoice::Auto,
            openh264_lib: None,
            vaapi_device: device.map(Arc::from),
        };
        let a = stream_config_for(&req(Some("/dev/dri/renderD129")), (128, 128));
        let b = stream_config_for(&req(Some("/dev/dri/renderD130")), (128, 128));
        let none = stream_config_for(&req(None), (128, 128));
        assert_eq!(a.device.as_deref(), Some("/dev/dri/renderD129"));
        assert_eq!(b.device.as_deref(), Some("/dev/dri/renderD130"));
        assert_ne!(a, b);
        assert_eq!(none.device, None);
    }
}

#[cfg(test)]
mod tile_rects_tests {
    use super::tile_rects;

    /// One rectangle per run of neighbours in a tile row, clipped to a frame
    /// whose last column and last row of tiles are partial; an index off the
    /// grid is ignored.
    #[test]
    fn tile_rects_merge_neighbours_and_clip_to_the_frame() {
        // 4 x 3 tiles, the last column 4 pixels wide, the last row 6 high.
        let grid = crate::tile::TileGrid::new(100, 70);
        let rects = tile_rects(&grid, [11, 0, 1, 3, 5, 1, 99].into_iter());
        assert_eq!(
            rects,
            vec![
                (0..64, 0..32),
                (96..100, 0..32),
                (32..64, 32..64),
                (96..100, 64..70),
            ]
        );
        assert!(tile_rects(&grid, std::iter::empty()).is_empty());
        // Every tile: one full-width rectangle per tile row.
        assert_eq!(
            tile_rects(&grid, 0..12),
            vec![(0..100, 0..32), (0..100, 32..64), (0..100, 64..70)]
        );
    }
}
