// SPDX-License-Identifier: AGPL-3.0-or-later
//! GPU-accelerated dirty tile detection via Vulkan compute (SAD shader),
//! plus BGRA→NV12 conversion via a second compute shader with HOST_VISIBLE output.
//!
//! [`GpuFrameProcessor`] imports each frame (a dma-buf imported as a `VkBuffer` and copied into the
//! pipeline image on the GPU, or host pixels), then runs:
//! 1. `tile_sad` compute: per-tile Sum of Absolute Differences for dirty detection.
//! 2. `bgra_to_nv12` compute: convert the frame to NV12 into a HOST_VISIBLE buffer.
//!
//! After [`process_frame`][GpuFrameProcessor::process_frame] returns, the
//! frame's outputs (the NV12 image, the per-tile analysis, the PalRle inputs,
//! the CDF 5/3 coefficients) sit in GPU-managed system RAM (HOST_VISIBLE |
//! HOST_COHERENT memory, no DMA-BUF export needed). A [`FrameAnalysis`] is
//! plain data and holds no pointer into it; [`GpuFrameProcessor::outputs`]
//! turns one into a [`FrameOutputs`] view that borrows the processor, so no
//! later frame can run while the view is alive (the borrow checker, not a
//! convention), and refuses an analysis the processor has since superseded.
//!
//! [`diff`][GpuFrameProcessor::diff] is a thin wrapper that calls `process_frame`
//! and returns only the dirty tile indices.

use crate::frame_damage::FrameDamage;
use ash::vk;

pub(crate) use error::GpuError;

// ---------------------------------------------------------------------------
// Pipeline-wide constants
// ---------------------------------------------------------------------------
//
// These values are coupled to the SPIR-V/WGSL shaders under `shaders/`. Any
// change here requires the matching shader update and a re-build of the
// `.spv` artefacts.

/// Slots in the per-frame palette set (and the same-sized `folded_into`
/// array). The shaders address palettes by `slot ∈ [0, PALETTE_HASH_SLOTS)`.
const PALETTE_HASH_SLOTS: usize = 256;

/// Bytes per tile in the nibble-packed index buffer:
/// 32×32 pixels × 4 bits/pixel = 512 bytes per tile.
const PER_TILE_INDEX_BYTES: vk::DeviceSize = 512;

/// Byte size of a buffer that holds one `u32` per palette slot.
/// Used for `hash_table_buffer` (open-addressed slot pointers) and
/// `folded_into_buffer` (resolved fold-into IDs).
const PALETTE_SLOT_U32_BYTES: vk::DeviceSize = (PALETTE_HASH_SLOTS as vk::DeviceSize) * 4;

/// Byte size of the frame palette set buffer: one 80-byte
/// [`FramePaletteEntryRaw`] per palette hash slot.
pub(crate) const FRAME_PALETTE_SET_BYTES: vk::DeviceSize =
    (PALETTE_HASH_SLOTS * size_of::<FramePaletteEntryRaw>()) as vk::DeviceSize;
const _: () = assert!(FRAME_PALETTE_SET_BYTES == 20480);

/// Pixels-per-tile dimension (matches shader local_size_x/y).
const TILE_SIZE: u32 = 32;

/// A tile is dirty (sent, and its reference replaced) when its integer SAD exceeds this: 0, so
/// any difference in any R, G or B byte of the tile. Capture is exact (X11 `ShmGetImage`, dmabuf,
/// software frames), so there is no noise to ignore, and a still screen must end exact (#469).
/// The old gate was 64 on a score that also truncated one-level differences to 0.
const DIRTY_ABOVE: u32 = 0;

/// A dirty tile whose SAD is at most this is *faint*: a handful of pixels, at most 64 levels
/// summed over the tile (about 21 pixels one level off in all of R, G and B, or one pixel off by
/// 64; one level on R over a whole 32x32 tile is 1024, not faint). It is sent like any other and
/// its bytes are demand, but on its own it is not live motion for entering H.264 (see
/// `Classifier::decide_inner_faint`): a pointer-shadow tail or the last steps of a fade must not
/// switch the session's codec.
pub(crate) const MOTION_SAD: u32 = 64;

/// The sentinel value stored in `TileAnalysis::count` when the GPU analysis
/// pass could not count unique colors (e.g., early-exit due to complexity).
/// Matches `tile::UNIQUE_COLORS_UNKNOWN` (u16::MAX = 65535) cast to u32.
const UNIQUE_COLORS_UNKNOWN_SENTINEL: u32 = u16::MAX as u32;

/// Idle-escalation cap: maximum number of idle-escalation candidates the
/// io_bridge will dispatch in a single frame. Bounds GPU memory for the
/// escalation and fallback `Cdf53Out` payload buffers (K × `MAX_TILE_PASSES_PAYLOAD`).
pub(crate) const MAX_ESCALATION_PER_FRAME: usize = 512;

/// The most tiles one frame may have, which sizes the processor's buffers
/// (about 13 KB of host memory per tile, 200 MB at this value). It must cover
/// the largest screen the server is asked to serve: one 4K screen is 8160
/// tiles and two side by side 16320. A frame above it fails every time, and
/// with no software path a failing frame is a frozen screen, so this is a
/// ceiling to raise deliberately, not a default to forget.
pub(crate) const MAX_FRAME_TILES: u32 = 16_384;

// The encode shader's `cap_bytes` is a `u32`: the dirty payload buffer must fit it.
const _: () = assert!(MAX_FRAME_TILES as usize * MAX_TILE_PASSES_PAYLOAD <= u32::MAX as usize);

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Per-tile analysis output from the `tile_analysis.comp` shader.
///
/// Layout matches the std430 struct in `shaders/tile_analysis.comp`:
/// 80 bytes per tile, 4-byte aligned. `_pad` exists to push `colors`
/// to offset 16 in std430.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TileAnalysis {
    /// Distinct color count. 1..=16 means `colors` holds that many valid
    /// entries. `17` is the overflow sentinel — PalRLE-infeasible; the
    /// `colors` array is undefined.
    pub count: u32,
    /// Per-mille (0..=1000) fraction of pixels above the gradient threshold.
    pub edge_density_thou: u32,
    pub _pad: [u32; 2],
    /// Packed BGRA values: byte 0 = B, byte 1 = G, byte 2 = R, byte 3 = A.
    /// Order is slot-traversal order (not insertion order). Valid up to `count`.
    pub colors: [u32; 16],
}

/// std430 mirror of `palette_fold.comp` `PaletteEntry`: 80 bytes,
/// 16-byte aligned (count + 3 pad + 16 packed BGRA colors).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FramePaletteEntryRaw {
    pub count: u32,
    pub _pad: [u32; 3],
    pub colors: [u32; 16],
}

/// Result of [`GpuFrameProcessor::process_frame`]: the dirty tiles and the
/// geometry and counts of the frame's GPU outputs, as plain data.
///
/// It holds no pointer into the processor's buffers. The buffers themselves
/// are read through [`GpuFrameProcessor::outputs`], which refuses an analysis
/// that is not the processor's latest (see [`StaleAnalysis`]). The counts here
/// are untrusted (the GPU wrote some of them): `outputs` clamps every one to
/// the processor's own allocations.
///
/// The private token makes a struct literal impossible outside this module, so
/// an analysis can only come from a processor.
///
/// ```compile_fail,E0451
/// use ghostframe_lib::harness_api::FrameAnalysis;
/// let _ = FrameAnalysis {
///     dirty_tiles: Vec::new(),
///     dirty_faint: Vec::new(),
///     nv12_width: 0,
///     nv12_height: 0,
///     nv12_y_stride: 0,
///     nv12_uv_stride: 0,
///     nv12_uv_offset: 0,
///     tile_analysis_len: 0,
///     palrle_compact_count: 0,
///     frame_palette_set_count: 0,
///     token: todo!(),
/// };
/// ```
///
/// Its twin, which compiles: the same import and the same public fields, so the
/// failure above is the private `token` and nothing else.
///
/// ```no_run
/// use ghostframe_lib::harness_api::FrameAnalysis;
/// fn f(a: &FrameAnalysis) -> usize {
///     (a.nv12_width + a.nv12_height + a.nv12_y_stride + a.nv12_uv_stride + a.nv12_uv_offset
///         + a.tile_analysis_len + a.palrle_compact_count + a.frame_palette_set_count) as usize
///         + a.dirty_tiles.len()
/// }
/// ```
#[derive(Debug)]
pub struct FrameAnalysis {
    /// Flat tile indices of tiles that changed since the previous frame.
    pub dirty_tiles: Vec<u32>,
    /// For each tile of `dirty_tiles` (same order): its SAD is at most [`MOTION_SAD`], so it is sent
    /// and is demand, but is not live motion for the frame-mode classifier on its own.
    pub dirty_faint: Vec<bool>,
    pub nv12_width: u32,
    pub nv12_height: u32,
    pub nv12_y_stride: u32,
    pub nv12_uv_stride: u32,
    /// Byte offset of the UV plane inside the NV12 buffer.
    pub nv12_uv_offset: u32,
    /// Number of tiles the frame has (= cols × rows): the length of the
    /// per-tile analysis.
    pub tile_analysis_len: u32,
    /// Number of valid entries in the PalRle compact list (clamped to the tile
    /// count when the frame was processed, and again by `outputs`).
    pub palrle_compact_count: u32,
    /// High-water mark of claimed hash slots (highest claimed slot id + 1),
    /// NOT a count of unique palettes: slots are hash-indexed, so it is
    /// usually larger than the number of distinct palettes. Observability only;
    /// resolve palettes through [`FrameOutputs::per_tile_frame_palette_id_slice`].
    pub frame_palette_set_count: u32,
    token: FrameToken,
}

/// Which processor made an analysis, in which of its frames, and how many
/// idle-escalation candidates that frame dispatched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameToken {
    processor_id: u64,
    generation: u64,
    escalation_count: u32,
}

/// `true` when `got` was issued by the processor identified by `expected`
/// (`(id, generation)`) in its current frame.
fn token_matches(expected: (u64, u64), got: &FrameToken) -> bool {
    (got.processor_id, got.generation) == expected
}

/// An analysis was handed to a processor other than the one that made it, or
/// to one that has processed a frame since: the buffers it described have been
/// rewritten (or freed), so [`GpuFrameProcessor::outputs`] refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleAnalysis;

impl std::fmt::Display for StaleAnalysis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the frame analysis belongs to another processor or to a frame it has since superseded",
        )
    }
}

impl std::error::Error for StaleAnalysis {}

/// Process-wide source of [`GpuFrameProcessor::id`]s.
static NEXT_PROCESSOR_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// How many elements each GPU output buffer holds. One source of truth:
/// `setup.rs` sizes the allocations from these numbers and `outputs` bounds
/// every slice by them, so a slice can never be longer than its allocation
/// whatever a count read back from the GPU says.
#[derive(Debug, Clone, Copy)]
pub(super) struct OutputCaps {
    /// `TileAnalysis` entries.
    pub(super) tile_analysis: usize,
    /// `u32` entries of the PalRle compact list.
    pub(super) palrle_compact_list: usize,
    /// Bytes of the per-compact-tile palette id buffer (a whole number of words).
    pub(super) per_tile_frame_palette_id: usize,
    /// `FramePaletteEntryRaw` entries (the hash table).
    pub(super) frame_palette_set: usize,
    /// `u32` entries of the Stage 2b folded-into array.
    pub(super) folded_into: usize,
    /// Bytes of the PalRle index buffer (512 per compact slot).
    pub(super) index_bytes: usize,
    /// `u32` entries of the CDF 5/3 compact list.
    pub(super) cdf53_compact_list: usize,
    /// Bytes of the dirty list's CDF 5/3 payload buffer.
    pub(super) cdf53_payload: usize,
    /// `u32` words of the dirty list's record buffer.
    pub(super) cdf53_records: usize,
    /// Bytes of the idle-escalation payload buffer.
    pub(super) escalation_payload: usize,
    /// `u32` words of the idle-escalation record buffer.
    pub(super) escalation_records: usize,
    /// `i32` entries of the diagnostic forward's coefficient buffer.
    #[cfg(feature = "cdf53-diag")]
    pub(super) cdf53_coefficients: usize,
}

impl OutputCaps {
    pub(super) fn for_max_tiles(max_tiles: u32) -> Self {
        let tiles = max_tiles as usize;
        // `Cdf53Out::alloc` is given at least one slot.
        let dirty_slots = tiles.max(1);
        Self {
            tile_analysis: tiles,
            palrle_compact_list: tiles,
            per_tile_frame_palette_id: (tiles.div_ceil(4) * 4).max(4),
            frame_palette_set: PALETTE_HASH_SLOTS,
            folded_into: PALETTE_HASH_SLOTS,
            index_bytes: (tiles * PER_TILE_INDEX_BYTES as usize).max(PER_TILE_INDEX_BYTES as usize),
            cdf53_compact_list: tiles,
            cdf53_payload: dirty_slots * MAX_TILE_PASSES_PAYLOAD,
            cdf53_records: dirty_slots * RECORD_WORDS,
            escalation_payload: MAX_ESCALATION_PER_FRAME * MAX_TILE_PASSES_PAYLOAD,
            escalation_records: MAX_ESCALATION_PER_FRAME * RECORD_WORDS,
            #[cfg(feature = "cdf53-diag")]
            cdf53_coefficients: dirty_slots * crate::encoder::cdf53::CDF53_TOTAL_COEFFS,
        }
    }
}

/// The whole of each GPU output buffer, as the processor allocated it, before
/// any count is applied. Safe to build from any slices; [`FrameOutputs::from_backing`]
/// clamps every count against them, which is what the clamp tests exercise
/// without a GPU.
#[derive(Default)]
pub(crate) struct OutputBacking<'p> {
    pub(crate) tile_analysis: &'p [TileAnalysis],
    pub(crate) palrle_compact_list: &'p [u32],
    pub(crate) per_tile_frame_palette_id: &'p [u8],
    pub(crate) frame_palette_set: &'p [FramePaletteEntryRaw],
    pub(crate) folded_into: &'p [u32],
    pub(crate) index_buffer: &'p [u8],
    /// The NV12 image: Y plane, then UV plane, exactly the bytes the frame's
    /// geometry spans. Empty when the processor has no such buffer.
    pub(crate) nv12: &'p [u8],
    pub(crate) cdf53_compact_list: &'p [u32],
    /// The count word the GPU wrote next to the compact list.
    pub(crate) cdf53_compact_count: u32,
    /// The dirty list's payload buffer, its record buffer (a [`RECORD_WORDS`]-word
    /// record per slot) and the byte counter the shader wrote beside them.
    pub(crate) cdf53_payload: &'p [u8],
    pub(crate) cdf53_records: &'p [u32],
    pub(crate) cdf53_used: u32,
    /// The same three for the idle-escalation list.
    pub(crate) escalation_payload: &'p [u8],
    pub(crate) escalation_records: &'p [u32],
    pub(crate) escalation_used: u32,
    /// The tile indices the escalation dispatch was given (the host's own
    /// candidate list), which each escalation record must name.
    pub(crate) escalation_list: &'p [u32],
    #[cfg(feature = "cdf53-diag")]
    pub(crate) cdf53_coefficients: &'p [i32],
}

/// A frame's GPU outputs, borrowed from the processor that holds them.
///
/// Obtained from [`GpuFrameProcessor::outputs`]. It borrows the processor
/// shared, so while it is alive no `&mut self` method of the processor (a new
/// frame, a control, a forward) can run: a view held across a new frame does
/// not compile.
///
/// ```compile_fail,E0502
/// use ghostframe_lib::harness_api::GpuFrameProcessor;
/// fn f(p: &mut GpuFrameProcessor, px: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
///     let a = p.process_frame_from_pixels(px, 32, 32, 128)?;
///     let o = p.outputs(&a)?;
///     p.process_frame_from_pixels(px, 32, 32, 128)?;
///     let _ = o.tile_analysis_slice();
///     Ok(())
/// }
/// ```
///
/// The same code with the view's last use moved before the new frame compiles,
/// which is what makes the `compile_fail` above fail for the borrow and for
/// nothing else:
///
/// ```no_run
/// use ghostframe_lib::harness_api::GpuFrameProcessor;
/// fn f(p: &mut GpuFrameProcessor, px: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
///     let a = p.process_frame_from_pixels(px, 32, 32, 128)?;
///     let o = p.outputs(&a)?;
///     let _ = o.tile_analysis_slice();
///     p.process_frame_from_pixels(px, 32, 32, 128)?;
///     Ok(())
/// }
/// ```
///
/// Every element type it hands out (`u8`, `u32`, `i32`, [`TileAnalysis`],
/// [`FramePaletteEntryRaw`]) is a `#[repr(C)]` aggregate of integers, so any
/// bit pattern the GPU writes is a valid value.
pub struct FrameOutputs<'p> {
    tile_analysis: &'p [TileAnalysis],
    palrle_compact_list: &'p [u32],
    per_tile_frame_palette_id: &'p [u8],
    frame_palette_set: &'p [FramePaletteEntryRaw],
    folded_into: &'p [u32],
    index_buffer: &'p [u8],
    nv12: &'p [u8],
    cdf53_compact_list: &'p [u32],
    cdf53_payload: &'p [u8],
    cdf53_records: &'p [u32],
    cdf53_used: u32,
    escalation_payload: &'p [u8],
    escalation_records: &'p [u32],
    escalation_used: u32,
    /// The candidate buffer the escalation dispatch read: slot `k`'s record must
    /// name `escalation_list[k]`. Entries past the dispatched count are stale.
    escalation_list: &'p [u32],
    /// How many escalation candidates the GPU dispatched this frame: the only
    /// slots whose record is this frame's.
    escalation_dispatched: usize,
    #[cfg(feature = "cdf53-diag")]
    cdf53_coefficients: &'p [i32],
}

/// `len` elements at `ptr`, or an empty slice for a null pointer or a zero
/// length.
///
/// # Safety
/// A non-null `ptr` must be aligned and point at `len` values of `T` inside one
/// live allocation, `T` must be a type for which every bit pattern is valid (the
/// bytes may be anything the GPU, or nothing yet, wrote there), nothing may write
/// them for `'a`, and the allocation must outlive `'a`.
unsafe fn mapped<'a, T>(ptr: *const T, len: usize) -> &'a [T] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: the caller's contract, for a non-null pointer and a length it
        // vouches for.
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

/// `data` cut to `len` elements, or all of it when it is shorter.
fn upto<T>(data: &[T], len: usize) -> &[T] {
    &data[..len.min(data.len())]
}

impl<'p> FrameOutputs<'p> {
    /// Apply the (untrusted) counts to the processor's buffers: every slice is
    /// at most as long as its backing, so no count can reach past an
    /// allocation. Pure and safe; `outputs` is the only caller that builds the
    /// backing from mapped memory.
    pub(crate) fn from_backing(
        b: OutputBacking<'p>,
        tile_analysis_len: u32,
        palrle_compact_count: u32,
        escalation_count: u32,
    ) -> Self {
        let tile_analysis = upto(b.tile_analysis, tile_analysis_len as usize);
        // One compact entry per tile at most; a larger count is a corrupt one.
        let compact = clamp_gpu_count(palrle_compact_count, tile_analysis.len() as u32) as usize;
        let slot_bytes = PER_TILE_INDEX_BYTES as usize;
        let index_slots = b.index_buffer.len() / slot_bytes;
        let cdf53_count = clamp_gpu_count(b.cdf53_compact_count, tile_analysis.len() as u32);
        let escalation = (escalation_count as usize).min(MAX_ESCALATION_PER_FRAME);
        Self {
            tile_analysis,
            palrle_compact_list: upto(b.palrle_compact_list, compact),
            per_tile_frame_palette_id: upto(b.per_tile_frame_palette_id, compact),
            frame_palette_set: b.frame_palette_set,
            folded_into: b.folded_into,
            index_buffer: upto(b.index_buffer, compact.min(index_slots) * slot_bytes),
            nv12: b.nv12,
            cdf53_compact_list: upto(b.cdf53_compact_list, cdf53_count as usize),
            // The records and payload are whole allocations; `decode_slot` bounds every
            // read by the slice and by `used.min(payload.len())`, so a hostile word
            // cannot reach past them.
            cdf53_payload: b.cdf53_payload,
            cdf53_records: b.cdf53_records,
            cdf53_used: b.cdf53_used,
            escalation_payload: b.escalation_payload,
            escalation_records: b.escalation_records,
            escalation_used: b.escalation_used,
            // Not cut to the count: a slot past it still holds a previous frame's
            // candidate, which matches its stale record, so only
            // `escalation_dispatched` keeps such a slot from being decoded.
            escalation_list: b.escalation_list,
            escalation_dispatched: escalation,
            #[cfg(feature = "cdf53-diag")]
            cdf53_coefficients: b.cdf53_coefficients,
        }
    }

    /// The per-tile analysis, one entry per tile, row-major (`tile_y * cols +
    /// tile_x`).
    pub fn tile_analysis_slice(&self) -> &'p [TileAnalysis] {
        self.tile_analysis
    }

    /// The compact list of (dirty AND PalRLE-feasible) tile indices.
    pub fn palrle_compact_list_slice(&self) -> &'p [u32] {
        self.palrle_compact_list
    }

    /// Returns the full 256-entry frame palette set buffer (the entire hash
    /// table). Entries are HASH-INDEXED, not dense — the shader writes a
    /// palette into `slot = (hash + probe) & 0xFFu`, so slot positions
    /// reachable by `per_tile_frame_palette_id` are valid; other positions
    /// contain stale bytes from previous frames.
    ///
    /// Callers must NEVER iterate this slice linearly. Index into it using
    /// values obtained from `per_tile_frame_palette_id_slice()`.
    /// `FrameAnalysis::frame_palette_set_count`
    /// is the high-water mark of claimed slot IDs and is informational
    /// only (useful for stats / observability).
    pub fn frame_palette_set_slice(&self) -> &'p [FramePaletteEntryRaw] {
        self.frame_palette_set
    }

    /// One byte per compact slot: the frame palette slot of that tile.
    pub fn per_tile_frame_palette_id_slice(&self) -> &'p [u8] {
        self.per_tile_frame_palette_id
    }

    /// Returns the full `PALETTE_HASH_SLOTS`-entry folded_into array. Each entry is
    /// `((255 - count_B) << 8) | id_B` for a slot that found a strict
    /// superset, or `(255 << 8) | self_id` (default-self) otherwise.
    /// Callers extract the resolved palette id via `entry & 0xFF`.
    pub fn folded_into_slice(&self) -> &'p [u32] {
        self.folded_into
    }

    /// Returns the `PER_TILE_INDEX_BYTES` (512) nibble-packed index bytes for compact slot `c`.
    /// Only c values in `0..palrle_compact_count` have meaningful data;
    /// other slots may contain stale bytes from prior frames.
    ///
    /// Returns an empty slice (rather than panicking) if `c` is at or past
    /// the compact count. Callers should iterate `0..palrle_compact_count`
    /// to get meaningful data.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn index_buffer_slice_for(&self, c: usize) -> &'p [u8] {
        let stride = PER_TILE_INDEX_BYTES as usize;
        c.checked_mul(stride)
            .and_then(|from| self.index_buffer.get(from..from + stride))
            .unwrap_or(&[])
    }

    /// The PalRle index buffer's valid bytes: 512 per compact slot, at most one
    /// slot per tile. The compact count is written by the GPU, so it was
    /// clamped to the frame's tile count before it sized this slice, and
    /// `tiles` clamps it again to the caller's own grid.
    pub fn palrle_index(&self, tiles: usize) -> &'p [u8] {
        upto(
            self.index_buffer,
            tiles.saturating_mul(PER_TILE_INDEX_BYTES as usize),
        )
    }

    /// The frame's NV12 image: the Y plane followed by the UV plane, exactly
    /// the span `nv12_uv_offset + nv12_uv_stride * ceil(height / 2)` of the
    /// frame's geometry. `None` when the processor holds no NV12 buffer of
    /// that geometry.
    pub fn nv12(&self) -> Option<&'p [u8]> {
        (!self.nv12.is_empty()).then_some(self.nv12)
    }

    /// Flat indices of the tiles the GPU classified CDF 5/3 this frame. The
    /// count word the GPU wrote is clamped to the frame's tile count.
    pub fn cdf53_compact_list(&self) -> &'p [u32] {
        self.cdf53_compact_list
    }

    /// The GPU-encoded CDF 5/3 tile of compact slot `slot` (a position in
    /// [`cdf53_compact_list`](Self::cdf53_compact_list)): its record checked
    /// against the payload and cut into passes. `None` for a slot the GPU did
    /// not list; `Some(Err(_))` when the record was refused (the caller encodes
    /// that tile again).
    pub(crate) fn cdf53_encoded_for(
        &self,
        slot: usize,
    ) -> Option<Result<Cdf53Encoded, RecordError>> {
        // The record must name the tile the compact list has at this slot.
        let tile = *self.cdf53_compact_list.get(slot)?;
        decode_slot(
            self.cdf53_records,
            self.cdf53_payload,
            self.cdf53_used,
            slot,
            tile,
        )
    }

    /// The idle-escalation encoding of candidate `slot`. `None` for a slot the
    /// GPU did not dispatch this frame: the buffers still hold a previous
    /// frame's record there.
    pub(crate) fn escalation_encoded_for(
        &self,
        slot: usize,
    ) -> Option<Result<Cdf53Encoded, RecordError>> {
        if slot >= self.escalation_dispatched {
            return None;
        }
        // The record must name the candidate the dispatch was given.
        let tile = *self.escalation_list.get(slot)?;
        decode_slot(
            self.escalation_records,
            self.escalation_payload,
            self.escalation_used,
            slot,
            tile,
        )
    }

    /// The diagnostic forward's coefficients of compact slot `slot`:
    /// `CDF53_TOTAL_COEFFS` values. `None` for a slot the GPU did not list.
    #[cfg(feature = "cdf53-diag")]
    pub fn cdf53_coefficients_for(&self, slot: usize) -> Option<&'p [i32]> {
        if slot >= self.cdf53_compact_list.len() {
            return None;
        }
        let n = crate::encoder::cdf53::CDF53_TOTAL_COEFFS;
        let from = slot.checked_mul(n)?;
        self.cdf53_coefficients.get(from..from.checked_add(n)?)
    }

    /// How many idle-escalation candidates the GPU dispatched this frame (the
    /// slots [`escalation_encoded_for`](Self::escalation_encoded_for) decodes).
    pub fn escalation_dispatched(&self) -> usize {
        self.escalation_dispatched
    }
}

/// A GPU-written compact count is untrusted: the compact lists hold at most
/// one entry per tile, so anything above the tile count is a corrupt value.
pub(crate) fn clamp_gpu_count(raw: u32, tile_count: u32) -> u32 {
    raw.min(tile_count)
}

/// Vulkan compute-based dirty tile tracker with integrated NV12 conversion.
///
/// Call [`process_frame`][GpuFrameProcessor::process_frame] each frame with
/// the DMA-BUF fd, resolution, and stride.  Returns a [`FrameAnalysis`] with
/// the dirty tile list; [`outputs`][GpuFrameProcessor::outputs] then lends the
/// frame's other results (the NV12-converted frame, the per-tile analysis, the
/// coefficients) from HOST_VISIBLE memory.
///
/// Call [`diff`][GpuFrameProcessor::diff] if you only need the dirty tiles.
pub struct GpuFrameProcessor {
    /// Identifies this processor in the [`FrameToken`]s it issues.
    id: u64,
    /// Bumped by every entry that can rewrite or free the output buffers
    /// (`begin_frame`); an analysis issued under an older value is stale.
    generation: u64,
    /// How many elements each output buffer holds (`setup.rs` sized them from
    /// it).
    caps: OutputCaps,
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    queue_family_index: u32,
    command_pool: vk::CommandPool,
    /// Persistent per-frame command buffer (allocated once from `command_pool`,
    /// which has RESET_COMMAND_BUFFER) and its fence; see `begin_frame_cmd`.
    frame_cmd: vk::CommandBuffer,
    frame_fence: vk::Fence,
    /// True between a successful `queue_submit` and the matching successful
    /// `wait_for_fences`.
    frame_fence_pending: std::cell::Cell<bool>,

    // SAD pipeline
    sad: ComputeStage,

    // NV12 pipeline
    nv12: ComputeStage,

    // Tile-analysis pipeline (new)
    analysis: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, persistently mapped. Layout matches
    // `TileAnalysis` (80 bytes per tile).
    analysis_buf: HostBuffer<TileAnalysis>,

    // PalRLE compact pipeline (Stage 1.5)
    palrle_compact: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, persistently mapped. One u32 per tile.
    // `outputs` reads this pointer to retrieve the compact tile index list.
    palrle_compact_list: HostBuffer<u32>,
    // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, persistently mapped. 4 bytes.
    // `outputs` reads this pointer to retrieve the compact tile count.
    palrle_compact_count: HostBuffer<u32>,

    // Cdf53 compact pipeline (Stage 4a)
    cdf53_compact: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, persistently mapped. One u32 per tile.
    cdf53_compact_list_buffer: vk::Buffer,
    cdf53_compact_list_memory: vk::DeviceMemory,
    // `outputs` reads this to iterate over Cdf53-classified tiles.
    pub(super) cdf53_compact_list_ptr: *const u32,
    // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, persistently mapped. 4 bytes.
    cdf53_compact_count_buffer: vk::Buffer,
    cdf53_compact_count_memory: vk::DeviceMemory,
    // `outputs` reads this to know how many Cdf53 tiles to process.
    pub(super) cdf53_compact_count_ptr: *const u32,

    // Cdf53 indirect-args pipeline (Stage 4b)
    cdf53_dispatch_args: HostBuffer<u32>,
    // No CPU pointer — HOST_VISIBLE only for simple alloc; read by GPU via
    // vkCmdDispatchIndirect. Written once per frame by cdf53_indirect_args shader.
    cdf53_indirect_args: ComputeStage,

    // Cdf53 coefficient buffer: the diagnostic forward's output (cdf53-diag only).
    // max_tiles * 3 channels * 1024 i32 = max_tiles * 12 KiB.
    // HOST_VISIBLE | HOST_COHERENT, persistently mapped for the post-fence CPU readback.
    #[cfg(feature = "cdf53-diag")]
    cdf53_coefficients_buffer: vk::Buffer,
    #[cfg(feature = "cdf53-diag")]
    cdf53_coefficients_memory: vk::DeviceMemory,
    // Persistent CPU mapping of the coefficient buffer.
    // Each compact slot `c` occupies `3 * 1024` i32 entries at
    // offset `c * 3 * 1024`. `FrameOutputs` lends it; the reader casts each
    // i32 to i16.
    #[cfg(feature = "cdf53-diag")]
    pub(super) cdf53_coefficients_ptr: *const i32,

    // Idle-escalation second-dispatch resources. CPU writes the
    // escalation list + count via host-coherent buffer; second invocation of
    // the cdf53_forward shader reads them and writes coefficients
    // into the dedicated escalation_coefficients_buffer. K = MAX_ESCALATION_PER_FRAME
    // bounds the dispatch + the buffer sizes.
    /// CPU writes tile-idx values via this pointer (host-coherent).
    cdf53_escalation_list: HostBuffer<u32>,

    // CDF 5/3 fallback list (`encode_cdf53_tiles`): tiles the CPU rejected for PalRle
    // after the palette-table pass. Its outputs are `cdf53_fallback_out`, separate from
    // the escalation's so the call never aliases a frame's escalation output.
    cdf53_fallback_list: HostBuffer<u32>,

    // Cdf53 forward-only pipeline: `cdf53_encode.comp` built with CDF53_FORWARD_ONLY=1. Frames
    // no longer run it; the cdf53-diag comparison and the forward gate do.
    cdf53_forward: ComputeStage,

    // CDF 5/3 GPU encode: the frame's dirty list, escalation and the fallback
    // chunk each get a payload, a record per slot and a byte counter.
    cdf53_dirty_out: Cdf53Out,
    cdf53_escalation_out: Cdf53Out,
    cdf53_fallback_out: Cdf53Out,
    /// `cdf53_encode.comp`'s workgroup-memory variant: always built.
    cdf53_encode_wg: ComputeStage,
    /// Its subgroup variant, when the device supports it and the pipeline built.
    cdf53_encode_sg: Option<ComputeStage>,
    /// How the subgroup variant can run on this device (`None`: it cannot, or
    /// the operator chose `wg`). Tells "the device cannot" from "it could and
    /// the build failed".
    cdf53_subgroup_plan: Option<cdf53_encode::SubgroupPlan>,
    /// The variant frames use, chosen by the start-up self-test.
    cdf53_encoder: Cdf53Encoder,

    // PalRLE indirect-args pipeline (Stage 1.5b)
    palrle_indirect_args: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, size = 12 bytes. Written by shader; used as
    // INDIRECT_BUFFER for vkCmdDispatchIndirect.
    palrle_indirect_args_buf: HostBuffer<u32>,

    // palette_fold pipeline (Stage 2a)
    palette_fold: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, FRAME_PALETTE_SET_BYTES. Persistently mapped.
    // Persistent CPU mapping of the frame palette set buffer; pointed to by
    // FrameAnalysis::frame_palette_set.
    frame_palette_set: HostBuffer<FramePaletteEntryRaw>,
    // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, 4 bytes. Persistently mapped.
    // Persistent CPU mapping of the frame palette count buffer; pointed to by
    // FrameAnalysis::frame_palette_set_count (high-water mark of claimed slot IDs).
    frame_palette_count: HostBuffer<u32>,
    // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, 256 * 4 = 1024 bytes.
    // No persistent CPU mapping needed (Stage 2a is the only consumer).
    hash_table: HostBuffer<u32>,
    // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, (max_tiles+3)/4*4 bytes. Persistently mapped.
    // Persistent CPU mapping of the per-tile frame palette ID buffer; pointed
    // to by FrameAnalysis::per_tile_frame_palette_id.
    per_tile_frame_palette_id: HostBuffer<u8>,

    // palette_subset_fold_init pipeline (Stage 2b init)
    palette_subset_fold_init: ComputeStage,

    // palette_subset_fold pipeline (Stage 2b)
    palette_subset_fold: ComputeStage,

    // Stage 2b output: folded_into[i] encodes the best superset for slot i.
    // 256 × 4 = 1024 bytes. HOST_VISIBLE | HOST_COHERENT | STORAGE_BUFFER | TRANSFER_DST.
    // Persistently mapped; read after the Stage 2b dispatch.
    // Persistent CPU mapping of the folded_into buffer; pointed to by
    // FrameAnalysis::folded_into after Stage 2b dispatch.
    folded_into: HostBuffer<u32>,

    // pal_rle_index pipeline (Stage 3)
    pal_rle_index: ComputeStage,
    // HOST_VISIBLE | HOST_COHERENT, size = max_tiles * 512 bytes.
    // Each tile occupies 128 u32 entries (512 bytes) of packed 4-bit indices.
    // Persistently mapped for CPU readback after Stage 3 dispatch.
    // Persistent CPU mapping of the index buffer; pointed to by
    // FrameAnalysis::index_buffer after Stage 3 dispatch.
    index: HostBuffer<u8>,

    descriptor_pool: vk::DescriptorPool,
    prev_image: Option<PrevFrame>,
    /// The persistent upload image of the from-pixels path (damage-driven
    /// encoding): one HOST_VISIBLE linear image per resolution, written by row
    /// band instead of allocated and filled whole every tick.
    upload: Option<UploadImage>,
    /// The upload image, the NV12 buffer and the analysis buffer all describe
    /// the last frame fully, so a frame that names only some tile rows can
    /// leave the rest alone. Cleared at the start of every from-pixels frame
    /// and set again when it completes, so a failure leaves it clear; also
    /// cleared by a resolution change, a dma-buf frame and `forget_damage`.
    damage_baseline: bool,
    /// What is left of the last dma-buf frame for the unchanged ticks (see
    /// [`DmabufScreen`]). Back to `None` where `damage_baseline` is cleared:
    /// by the next frame of either kind, a refused or failed unchanged tick
    /// and `forget_damage`. Never anything else while `damage_baseline` is
    /// set.
    dmabuf_screen: DmabufScreen,
    /// What the last from-pixels frame did, for the damage tests.
    #[cfg(test)]
    probe: DamageProbe,

    // SAD output buffer (HOST_VISIBLE, persistently mapped)
    sad_buf: HostBuffer<u32>,
    max_tiles: u32,

    // NV12 output buffer (HOST_VISIBLE | HOST_COHERENT, persistently mapped)
    nv12_buffer: Option<NV12Buffer>,

    last_width: u32,
    last_height: u32,

    /// Counter for the post-session-reset cushion. While > 0, the first-frame
    /// branch in `process_frame_with_imported` skips the snapshot copy and
    /// leaves `prev_image = None`, so every frame is reported fully dirty
    /// without committing a new baseline. Mirrors the CPU path's
    /// `force_dirty_frames` no-commit semantics.
    force_all_dirty_remaining: u32,

    /// Which ingest path the last `process_frame` took (`None` before the first).
    last_ingest: Option<IngestTier>,

    /// Staged count from the most recent `set_escalation_candidates` call.
    /// Copied from the HOST_COHERENT pointer into a plain field so the
    /// command-buffer recording paths can read it without a raw-pointer
    /// deref mid-build. Reset to 0 at the start of each `process_frame_inner`
    /// so a frame that skips `set_escalation_candidates` doesn't replay the
    /// previous frame's list.
    staged_escalation_count: u32,
}

/// The four Vulkan objects that make up one compute stage. Plain data: it has
/// no `Drop`, because `GpuFrameProcessor::drop` interleaves stage and buffer
/// teardown in a specific order and calls [`ComputeStage::destroy`] in place.
pub(super) struct ComputeStage {
    pub(super) module: vk::ShaderModule,
    pub(super) dsl: vk::DescriptorSetLayout,
    pub(super) layout: vk::PipelineLayout,
    pub(super) pipeline: vk::Pipeline,
}

impl ComputeStage {
    /// Destroy pipeline, layout, descriptor-set layout, then shader module.
    ///
    /// # Safety
    /// `d` must be the device that created these objects, none may still
    /// be in use by the GPU, and this must be called at most once for them.
    pub(super) unsafe fn destroy(&self, d: &ash::Device) {
        // SAFETY: the caller's contract (`# Safety`): `d` created these objects and the GPU is
        // done with them. The caller must also call it at most once per object (`&self` does
        // not prevent a second call); the handles go in the order the doc lists.
        unsafe {
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.dsl, None);
            d.destroy_shader_module(self.module, None);
        }
    }
}

/// A HOST_VISIBLE buffer, its memory and its persistent CPU mapping. Plain
/// data with no `Drop`: `GpuFrameProcessor::drop` interleaves buffer and
/// stage teardown in a fixed order and calls [`HostBuffer::destroy`] in place.
///
/// `ptr` is null for buffers that are not mapped at drop time (mapped only
/// transiently in setup, or never); `destroy` then skips the unmap.
pub(super) struct HostBuffer<T> {
    pub(super) buffer: vk::Buffer,
    pub(super) memory: vk::DeviceMemory,
    pub(super) ptr: *mut T,
}

impl<T> HostBuffer<T> {
    /// Unmap (only if `ptr` is non-null), destroy the buffer, free the memory.
    ///
    /// # Safety
    /// `d` must be the device that created these objects, the memory must be
    /// mapped iff `ptr` is non-null, the GPU must be done with the buffer, and
    /// this must be called at most once for them.
    pub(super) unsafe fn destroy(&self, d: &ash::Device) {
        // SAFETY: the caller's contract (`# Safety`): `d` created these objects, the memory is
        // mapped exactly when `ptr` is non-null (so the unmap is legal and the free is not of
        // mapped memory), and the GPU is done with the buffer. The caller must also call it at
        // most once per object (`&self` does not prevent a second call).
        unsafe {
            if !self.ptr.is_null() {
                d.unmap_memory(self.memory);
            }
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}

/// One list's CDF 5/3 encode outputs: the payload bytes, a
/// [`RECORD_WORDS`]-word record per slot, and the byte counter the shader hands
/// payload space out with. See `cdf53_encode.rs` for the layout.
pub(super) struct Cdf53Out {
    pub(super) payload: HostBuffer<u8>,
    pub(super) records: HostBuffer<u32>,
    pub(super) used: HostBuffer<u32>,
    /// List slots the records buffer holds; the payload buffer holds
    /// `slots * MAX_TILE_PASSES_PAYLOAD` bytes.
    pub(super) slots: usize,
    /// Test builds: a smaller payload capacity to hand the shader (a capacity
    /// overflow on demand). `None` after `alloc`.
    #[cfg(test)]
    pub(super) cap_limit: Option<u32>,
}

impl Cdf53Out {
    /// The payload capacity the shader is told, in bytes.
    pub(super) fn cap_bytes(&self) -> u32 {
        let cap = u32::try_from(self.slots * MAX_TILE_PASSES_PAYLOAD).unwrap_or(u32::MAX);
        #[cfg(test)]
        let cap = self.cap_limit.map_or(cap, |l| l.min(cap));
        cap
    }

    /// Unmap, destroy and free the three buffers.
    ///
    /// # Safety
    /// `d` must be the device that created these objects, the GPU must be done
    /// with them, and this must be called at most once for them.
    pub(super) unsafe fn destroy(&self, d: &ash::Device) {
        // SAFETY: the caller's contract (`# Safety`), for each of the three buffers, all
        // persistently mapped by `Cdf53Out::alloc`.
        unsafe {
            self.payload.destroy(d);
            self.records.destroy(d);
            self.used.destroy(d);
        }
    }

    /// Slots `0..n` of the last encode into this set, each checked and decoded;
    /// `tile_of(slot)` is the tile the slot was listed for.
    ///
    /// # Safety
    /// The GPU work that wrote these buffers has completed (the caller waited the
    /// fence), the mappings are live, and nothing writes them while the result is built.
    pub(super) unsafe fn decode(
        &self,
        n: usize,
        tile_of: impl Fn(usize) -> u32,
    ) -> Vec<Result<Cdf53Encoded, RecordError>> {
        // SAFETY: the caller's contract: the writes are finished and the mappings live. The
        // lengths are the allocations' own (`alloc` sized them from `slots`), the types are
        // integers (every bit pattern is valid), and `decode_slot` never reads past what the
        // shader reports as used.
        unsafe {
            let payload = mapped(
                self.payload.ptr as *const u8,
                self.slots * MAX_TILE_PASSES_PAYLOAD,
            );
            let records = mapped(self.records.ptr as *const u32, self.slots * RECORD_WORDS);
            let used = *self.used.ptr;
            (0..n.min(self.slots))
                .filter_map(|slot| decode_slot(records, payload, used, slot, tile_of(slot)))
                .collect()
        }
    }
}

struct NV12Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    /// Total byte size of the allocation.
    size: usize,
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    /// Byte offset of the UV plane inside the buffer.
    uv_offset: u32,
}

/// The four NV12 destination-buffer fields needed by the per-frame compute
/// passes. Trivially `Copy` so the value can be threaded by value into helper
/// functions without holding a borrow on the parent `NV12Buffer`.
#[derive(Clone, Copy)]
struct Nv12OutputLayout {
    buffer: vk::Buffer,
    y_stride: u32,
    uv_offset: u32,
    uv_stride: u32,
}

impl Nv12OutputLayout {
    fn from_buffer(b: &NV12Buffer) -> Self {
        Self {
            buffer: b.buffer,
            y_stride: b.y_stride,
            uv_offset: b.uv_offset,
            uv_stride: b.uv_stride,
        }
    }
}

/// Frame pixel dimensions together with the derived tile-grid dimensions.
/// `cols` / `rows` are `width.div_ceil(TILE_SIZE)` / `height.div_ceil(TILE_SIZE)`.
#[derive(Clone, Copy)]
struct FrameGeometry {
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
}

impl FrameGeometry {
    fn from_dims(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            cols: width.div_ceil(TILE_SIZE),
            rows: height.div_ceil(TILE_SIZE),
        }
    }

    fn tile_count(&self) -> u32 {
        self.cols * self.rows
    }
}

/// What the last from-pixels frame uploaded and dispatched (test builds).
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DamageProbe {
    /// Microseconds copying pixels into the upload image.
    pub(super) upload_us: u64,
    /// Microseconds from the end of the copy to the end of the frame.
    pub(super) gpu_us: u64,
    /// Pixel rows written into the upload image.
    pub(super) uploaded_rows: u32,
    /// Tile rows the SAD stage dispatched; the whole grid for a full compare.
    pub(super) dispatched_tile_rows: u32,
}

/// What the processor holds of the last dma-buf frame, for the unchanged
/// ticks that follow it.
///
/// A tick with nothing to encode reads no pixel: it needs the frame to be
/// what the NV12 buffer, the analysis buffer and the SAD reference describe,
/// not its image. Only the tiles a tick is asked to encode (the escalation
/// list) are read from the image, so the owner of the tile states says when
/// none can be asked for any more ([`GpuFrameProcessor::release_dmabuf_screen`])
/// and the image, the memory of one frame on the GPU, is freed.
enum DmabufScreen {
    /// The last frame was not a dma-buf imported on the GPU, or what it left
    /// can no longer be trusted to be the screen.
    None,
    /// The pipeline image the frame was copied into: this processor's own,
    /// the import of the producer's buffer ended with the frame.
    Kept(PrevFrame),
    /// The frame is still the screen, and its image has been freed. A tick
    /// that encodes nothing is applied; one that has tiles to encode is
    /// refused, so that the producer sends the frame again.
    Released,
}

/// The image an unchanged tick runs against, taken out of the processor for
/// the tick.
enum Screen {
    Upload(UploadImage),
    Dmabuf(PrevFrame),
    /// No image of the screen (`DmabufScreen::Released`): the handles of the
    /// SAD reference, bound where the screen would be and read by no
    /// dispatch of the tick. Not owned, never destroyed through this.
    Unread(PrevFrame),
}

impl Screen {
    fn frame(&self) -> &PrevFrame {
        match self {
            Self::Upload(up) => &up.frame,
            Self::Dmabuf(frame) | Self::Unread(frame) => frame,
        }
    }
}

/// The persistent from-pixels upload image and its host mapping.
struct UploadImage {
    frame: PrevFrame,
    /// Base of the persistent mapping of the image's whole allocation.
    map: *mut u8,
    /// Byte offset of row 0 and the row pitch the driver chose.
    offset: usize,
    row_pitch: usize,
}

struct PrevFrame {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    /// Current Vulkan image layout — tracks transitions across frames.
    layout: vk::ImageLayout,
    width: u32,
    height: u32,
    /// Set when `image` was filled from an imported dma-buf `VkBuffer`
    /// (see `import_dmabuf`). The copy into `image` is recorded in the frame's
    /// command buffer by `record_acquire_current`; `None` for images the host
    /// wrote directly (`import_pixels`) and for owned snapshots.
    ingest: Option<BufferIngest>,
}

/// The imported dma-buf, as a `VkBuffer` (buffers have no row pitch), plus the
/// row length the copy into the pipeline image must use.
struct BufferIngest {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    /// `bufferRowLength` for `vkCmdCopyBufferToImage`, in texels (`stride / 4`).
    row_length_texels: u32,
}

/// How the most recent `process_frame` obtained its pixels. Exposed so tests
/// can prove which path ran instead of trusting that "it worked".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IngestTier {
    /// dma-buf imported as a `VkBuffer`, copied to the pipeline image on the GPU.
    DmabufBuffer,
    /// dma-buf could not be imported; pixels were read with mmap +
    /// `DMA_BUF_IOCTL_SYNC` and uploaded like `process_frame_from_pixels`.
    CpuMmap,
}

// SAFETY: a `GpuFrameProcessor` owns every Vulkan object and every mapped
// allocation it points into, and frees them in `Drop`; nothing else holds a
// copy of a handle or pointer that it could use after the processor moved.
// Vulkan handles may be used from any thread provided the use is externally
// synchronised, and it is: every method that records, submits or frees takes
// `&mut self`, and the `&self` methods only read mapped memory the GPU has
// finished with (`outputs`) or are only reached with the frame fence waited
// on. The type stays `!Sync` (`frame_fence_pending` is a `Cell`, and the
// mapped pointers are raw), so no two threads can hold a `&GpuFrameProcessor`
// at once, which is what rules out concurrent access. In production it moves
// once, into the frame worker's dedicated OS thread, and stays there.
unsafe impl Send for GpuFrameProcessor {}

// ---------------------------------------------------------------------------
// Constructor
// ---------------------------------------------------------------------------

impl GpuFrameProcessor {
    /// Create a new `GpuFrameProcessor` capable of tracking up to `max_tiles` tiles.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "the daemon names the CDF 5/3 choice (`with_cdf53_rle`); this is for the tests and `harness_api`"
        )
    )]
    pub fn new(max_tiles: u32) -> Result<Self, GpuError> {
        Self::with_cdf53_rle(max_tiles, crate::config::Cdf53RleChoice::Auto)
    }

    /// As [`Self::new`], with the operator's `GHOSTFRAME_CDF53_RLE` choice.
    /// Fails with [`GpuError::Cdf53Encode`] when no CDF 5/3 encode variant
    /// reproduces the CPU encoder on this device (the start-up self-test).
    pub fn with_cdf53_rle(
        max_tiles: u32,
        choice: crate::config::Cdf53RleChoice,
    ) -> Result<Self, GpuError> {
        // Test builds: GPU use is mutually exclusive with the VA-API encoder
        // tests, per call (never for the processor's lifetime: tests move
        // processors between threads and tasks).
        #[cfg(test)]
        let _gpu = crate::gpu_test_lock::lock();
        Self::check_max_tiles(max_tiles)?;
        // SAFETY: `new_inner` is `unsafe` for its Vulkan calls only; it takes no
        // handle or pointer from here, just the tile count and the choice (plain
        // data), and creates and owns everything it uses (a failure releases it
        // all and returns `Err`).
        let mut p = unsafe { Self::new_inner(max_tiles, choice)? };
        p.select_cdf53_encoder()?;
        Ok(p)
    }

    /// A processor that has not run the self-test and encodes with `encoder`:
    /// the gate tests use it so a broken shader fails them directly.
    #[cfg(test)]
    pub(crate) fn unchecked(max_tiles: u32, encoder: Cdf53Encoder) -> Result<Self, GpuError> {
        let _gpu = crate::gpu_test_lock::lock();
        Self::check_max_tiles(max_tiles)?;
        // SAFETY: as in `with_cdf53_rle`.
        let mut p = unsafe { Self::new_inner(max_tiles, crate::config::Cdf53RleChoice::Auto)? };
        p.cdf53_encoder = encoder;
        Ok(p)
    }

    /// The processor's buffers are sized for at most [`MAX_FRAME_TILES`] tiles.
    fn check_max_tiles(max_tiles: u32) -> Result<(), GpuError> {
        if max_tiles > MAX_FRAME_TILES {
            return Err(GpuError::Geometry(format!(
                "max_tiles {max_tiles} exceeds MAX_FRAME_TILES {MAX_FRAME_TILES}"
            )));
        }
        Ok(())
    }

    /// Run the start-up self-test and keep the winning encode variant, or
    /// refuse: no variant reproduces the CPU encoder on this device.
    fn select_cdf53_encoder(&mut self) -> Result<(), GpuError> {
        let have_subgroup = self.cdf53_encode_sg.is_some();
        match cdf53_encode::choose_encoder(have_subgroup, |e| self.cdf53_self_test(e)) {
            Ok((encoder, reason)) => {
                if have_subgroup && encoder == Cdf53Encoder::Workgroup {
                    tracing::warn!(reason, "CDF 5/3 GPU encode: using the workgroup variant");
                }
                tracing::info!(
                    encoder = ?encoder,
                    subgroup_plan = ?self.cdf53_subgroup_plan,
                    reason,
                    "CDF 5/3 GPU encode"
                );
                self.cdf53_encoder = encoder;
                Ok(())
            }
            Err(msg) => {
                tracing::error!(%msg, "CDF 5/3 GPU encode failed its start-up self-test: refusing to start");
                Err(GpuError::Cdf53Encode(format!(
                    "failed its start-up self-test on this device ({msg}); refusing to start"
                )))
            }
        }
    }

    /// Encode the fixture tiles with `encoder` and compare each with the CPU
    /// encoder, byte for byte. Validation only: nothing here is ever sent.
    fn cdf53_self_test(&mut self, encoder: Cdf53Encoder) -> Result<(), String> {
        #[cfg(test)]
        if FAIL_SELF_TEST.with(|f| f.borrow().contains(&encoder)) {
            return Err("injected".to_string());
        }
        let tiles = self_test_tiles();
        let refs: Vec<&[u8]> = tiles.iter().map(Vec::as_slice).collect();
        let got = self
            .encode_cdf53_tiles_with(encoder, &refs)
            .map_err(|e| e.to_string())?;
        if got.len() != tiles.len() {
            return Err(format!(
                "{encoder:?} returned {} tiles for {}",
                got.len(),
                tiles.len()
            ));
        }
        match tiles
            .iter()
            .zip(&got)
            .position(|(t, g)| *g != Cdf53Encoded::of_tile(t))
        {
            None => Ok(()),
            Some(i) => Err(format!(
                "{encoder:?} differs from the CPU encoder on tile {i}"
            )),
        }
    }

    /// Mark compact slot `slot`'s record of the last frame as refused by the
    /// shader (status 1, "no room"), as a broken or overflowing encode would
    /// leave it. For the tests of `finish_tile`'s re-encode, between `analyse`
    /// and `finish_tile`.
    #[cfg(test)]
    pub(crate) fn refuse_cdf53_dirty_record(&mut self, slot: usize) {
        Self::refuse_record(&self.cdf53_dirty_out, slot);
    }

    /// As [`Self::refuse_cdf53_dirty_record`], for escalation slot `slot`.
    #[cfg(test)]
    pub(crate) fn refuse_cdf53_escalation_record(&mut self, slot: usize) {
        Self::refuse_record(&self.cdf53_escalation_out, slot);
    }

    #[cfg(test)]
    fn refuse_record(out: &Cdf53Out, slot: usize) {
        assert!(slot < out.slots, "slot {slot} is outside the record buffer");
        // SAFETY: the records buffer is a persistent coherent mapping of
        // `out.slots * RECORD_WORDS` words, so word 2 of an in-bounds slot (asserted just
        // above) is inside it; every frame waits on its fence before returning, so the GPU is
        // idle, and `&mut` on the processor (the callers') excludes a concurrent frame.
        unsafe {
            *out.records.ptr.add(slot * RECORD_WORDS + 2) |= 1 << 16;
        }
    }

    /// Start of every entry that can rewrite or free the output buffers: a new
    /// frame (`ensure_nv12_buffer` may free and reallocate the NV12 buffer
    /// before anything can fail) invalidates every analysis issued before it,
    /// whether or not the frame then succeeds.
    pub(super) fn begin_frame(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    /// The token an analysis of the frame being built now carries.
    pub(super) fn frame_token(&self, escalation_count: u32) -> FrameToken {
        FrameToken {
            processor_id: self.id,
            generation: self.generation,
            escalation_count: escalation_count.min(MAX_ESCALATION_PER_FRAME as u32),
        }
    }

    /// Lend the GPU outputs of the frame `analysis` describes.
    ///
    /// Fails with [`StaleAnalysis`] when `analysis` came from another
    /// processor, or from a frame this processor has since superseded (a later
    /// `process_frame*` call, successful or not): its buffers were rewritten
    /// or freed. The view borrows `self`, so no frame can run while it lives.
    pub fn outputs(&self, analysis: &FrameAnalysis) -> Result<FrameOutputs<'_>, StaleAnalysis> {
        if !token_matches((self.id, self.generation), &analysis.token) {
            return Err(StaleAnalysis);
        }
        let caps = &self.caps;
        // The NV12 span the frame's geometry covers, inside the allocation.
        let nv12 = self
            .nv12_buffer
            .as_ref()
            .filter(|b| b.width == analysis.nv12_width && b.height == analysis.nv12_height)
            .map(|b| {
                let span =
                    b.uv_offset as usize + b.uv_stride as usize * (b.height as usize).div_ceil(2);
                (b.ptr as *const u8, span.min(b.size))
            });
        // SAFETY: for every `mapped` below (each pointer is one of the persistent
        // mappings `setup.rs` made, or the NV12 buffer's, which `ensure_nv12_buffer`
        // allocates and the generation check above proves is the one this
        // frame used):
        // - allocation and capacity: the length is the buffer's own capacity
        //   in elements (`caps`, from which `setup.rs` sized the allocation;
        //   the NV12 length is cut to `NV12Buffer::size`), never a count read
        //   from the GPU or from `analysis`; `from_backing` only ever shortens;
        // - initialised and race-free: every `process_frame*` returns only after
        //   `submit_frame_cmd_and_wait` waited on the frame fence, so the GPU
        //   has finished writing, and `&self` excludes the next submit (they all
        //   take `&mut self`) for as long as the returned view lives;
        // - the three `used` words are one-element mappings of the byte counters,
        //   read as plain integers; the payload and record slices are the whole
        //   allocations and `decode_slot` bounds each read by them;
        // - the escalation list is the host-written candidate buffer of exactly
        //   `MAX_ESCALATION_PER_FRAME` entries; only `set_escalation_candidates`
        //   (`&mut self`) writes it, so nothing does while the view lives;
        // - validity of the values: each element type is a `#[repr(C)]`
        //   aggregate of integers, so every bit pattern is valid (bytes no pass
        //   has written yet are arbitrary, not uninitialised host memory: the
        //   mapping is device-allocated);
        // - lifetime: the mappings live until `Drop`, which needs `&mut`.
        let backing = unsafe {
            OutputBacking {
                tile_analysis: mapped(self.analysis_buf.ptr, caps.tile_analysis),
                palrle_compact_list: mapped(self.palrle_compact_list.ptr, caps.palrle_compact_list),
                per_tile_frame_palette_id: mapped(
                    self.per_tile_frame_palette_id.ptr,
                    caps.per_tile_frame_palette_id,
                ),
                frame_palette_set: mapped(self.frame_palette_set.ptr, caps.frame_palette_set),
                folded_into: mapped(self.folded_into.ptr, caps.folded_into),
                index_buffer: mapped(self.index.ptr, caps.index_bytes),
                nv12: match nv12 {
                    Some((ptr, len)) => mapped(ptr, len),
                    None => &[],
                },
                cdf53_compact_list: mapped(self.cdf53_compact_list_ptr, caps.cdf53_compact_list),
                cdf53_compact_count: mapped(self.cdf53_compact_count_ptr, 1)
                    .first()
                    .copied()
                    .unwrap_or(0),
                cdf53_payload: mapped(self.cdf53_dirty_out.payload.ptr, caps.cdf53_payload),
                cdf53_records: mapped(self.cdf53_dirty_out.records.ptr, caps.cdf53_records),
                cdf53_used: mapped(self.cdf53_dirty_out.used.ptr, 1)
                    .first()
                    .copied()
                    .unwrap_or(0),
                escalation_payload: mapped(
                    self.cdf53_escalation_out.payload.ptr,
                    caps.escalation_payload,
                ),
                escalation_records: mapped(
                    self.cdf53_escalation_out.records.ptr,
                    caps.escalation_records,
                ),
                escalation_used: mapped(self.cdf53_escalation_out.used.ptr, 1)
                    .first()
                    .copied()
                    .unwrap_or(0),
                escalation_list: mapped(
                    self.cdf53_escalation_list.ptr as *const u32,
                    MAX_ESCALATION_PER_FRAME,
                ),
                #[cfg(feature = "cdf53-diag")]
                cdf53_coefficients: mapped(self.cdf53_coefficients_ptr, caps.cdf53_coefficients),
            }
        };
        Ok(FrameOutputs::from_backing(
            backing,
            analysis.tile_analysis_len,
            analysis.palrle_compact_count,
            analysis.token.escalation_count,
        ))
    }

    /// Process a frame: run SAD dirty detection AND BGRA→NV12 conversion.
    ///
    /// Returns [`FrameAnalysis`] with the dirty tile indices; the NV12 image
    /// and the other outputs in HOST_VISIBLE GPU memory are lent by
    /// [`outputs`](Self::outputs) until the next frame.
    ///
    /// On the first call (no previous frame), all tiles are returned as dirty.
    /// The `fd` is borrowed for the call and dup'ed internally for the GPU
    /// import; the process-wide mapping cache of the CPU path (see
    /// [`readback_dmabuf`](crate::capture::dmabuf::readback_dmabuf)) is not used here.
    pub fn process_frame(
        &mut self,
        fd: std::os::fd::BorrowedFd<'_>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: `process_frame_inner` is `unsafe` for its Vulkan calls and
        // its private helpers take the fd as a number; the only fd it is
        // given is this borrowed one, open for the whole call.
        unsafe { self.process_frame_inner(fd, width, height, stride) }
    }

    /// CPU-pixels variant of [`Self::process_frame`]: same SAD + NV12 + classifier
    /// pipeline, but the current frame's BGRA pixels are uploaded from host
    /// memory instead of imported via DMA-BUF.
    ///
    /// `stride` is the source row stride in bytes (must be >= width*4).
    /// `pixels.len()` must be at least `stride * height`.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn process_frame_from_pixels(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: `process_frame_inner_from_pixels` is `unsafe` for its Vulkan
        // calls; its inputs are this `&mut self`, which owns every handle and
        // excludes concurrent use, and `pixels`, a slice it validates against
        // `stride * height` before copying from it.
        unsafe { self.process_frame_inner_from_pixels(pixels, width, height, stride) }
    }

    /// [`process_frame_from_pixels`](Self::process_frame_from_pixels) told what
    /// changed since the previous frame. With [`FrameDamage::Tiles`] only the
    /// tile rows it names are uploaded and compared (every tile in them is a
    /// SAD candidate); the result equals a full compare whenever those rows
    /// hold every changed tile. Falls back to the whole frame when the
    /// previous frame did not leave the processor consistent.
    pub fn process_frame_from_pixels_damaged(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        damage: &FrameDamage,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: as `process_frame_from_pixels`: `&mut self` owns every handle,
        // and `pixels` is validated against `stride * height` before it is copied;
        // `damage` is plain data that only chooses which rows to copy.
        unsafe {
            self.process_frame_inner_from_pixels_damaged(pixels, width, height, stride, damage)
        }
    }

    /// A tick on which nothing changed ([`crate::Content::Unchanged`]); see
    /// `process_frame_inner_unchanged`. Refuses with [`GpuError::UnchangedRefused`] when
    /// the last frame, from pixels or a dma-buf, left no consistent
    /// `width` x `height` screen, or there is no reference to compare against.
    pub fn process_frame_unchanged(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls;
        // its only input besides `&mut self`, which owns every handle and excludes
        // concurrent use, is the picture size, which it checks against the upload
        // image before it records anything.
        unsafe { self.process_frame_inner_unchanged(width, height) }
    }

    /// Stop trusting damage until a whole frame has been processed: a frame
    /// never reached the processor, so the upload image lacks the tile rows
    /// it named and no image is known to hold the screen any more.
    pub fn forget_damage(&mut self) {
        self.damage_baseline = false;
        // SAFETY: `&mut self` owns the image, and no frame is running: every frame waits on
        // its fence before it returns.
        unsafe { self.drop_dmabuf_screen() };
    }

    /// Free the image kept of the last dma-buf frame, if there is one. That
    /// frame stays the screen: an unchanged tick with nothing to encode is
    /// still applied, and one with escalation candidates is refused.
    ///
    /// For the owner of the tile states to call, between frames, once no tile
    /// can need the screen's pixels before the next frame.
    pub fn release_dmabuf_screen(&mut self) {
        if !self.dmabuf_screen_is_kept() {
            return;
        }
        if let DmabufScreen::Kept(frame) =
            std::mem::replace(&mut self.dmabuf_screen, DmabufScreen::Released)
        {
            // SAFETY: `&mut self` owns the image, which was created from `self.device`, and
            // no frame is running: every frame waits on its fence before it returns. It was
            // moved out of `self.dmabuf_screen` above, so this is its one destruction.
            unsafe { self.destroy_prev_frame(frame) };
        }
    }

    /// Whether an image of the last dma-buf frame is held, the memory of one
    /// frame on the GPU.
    pub fn dmabuf_screen_is_kept(&self) -> bool {
        matches!(self.dmabuf_screen, DmabufScreen::Kept(_))
    }

    /// Whether the last dma-buf frame is still the screen with its image
    /// freed ([`Self::release_dmabuf_screen`]).
    pub fn dmabuf_screen_is_released(&self) -> bool {
        matches!(self.dmabuf_screen, DmabufScreen::Released)
    }

    /// Compare the DMA-BUF frame at `fd` against the previous frame.
    ///
    /// Returns flat tile indices of dirty tiles.  On the first call (no
    /// previous frame), all tiles are returned as dirty.
    ///
    /// This is a thin wrapper around [`process_frame`][Self::process_frame]
    /// that discards the NV12 output.
    ///
    /// The `fd` is borrowed for the call (dup'ed for the GPU import, read
    /// directly on the CPU-mmap tier).
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn diff(
        &mut self,
        fd: std::os::fd::BorrowedFd<'_>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<Vec<u32>, GpuError> {
        let analysis = self.process_frame(fd, width, height, stride)?;
        Ok(analysis.dirty_tiles)
    }

    /// Which ingest path the most recent `process_frame` took.
    pub fn last_ingest_tier(&self) -> Option<IngestTier> {
        self.last_ingest
    }

    /// The size of the screen kept from the last dma-buf frame: this
    /// processor's own image of that whole frame, which
    /// [`Self::encode_cdf53_screen_tiles`] reads. `None` when that frame was
    /// not a dma-buf imported on the GPU, or its image has been given up or
    /// freed ([`Self::release_dmabuf_screen`]).
    pub fn dmabuf_screen_size(&self) -> Option<(u32, u32)> {
        self.kept_dmabuf_screen().map(|s| (s.width, s.height))
    }

    /// The image kept of the last dma-buf frame, while it is held.
    fn kept_dmabuf_screen(&self) -> Option<&PrevFrame> {
        match &self.dmabuf_screen {
            DmabufScreen::Kept(frame) => Some(frame),
            DmabufScreen::None | DmabufScreen::Released => None,
        }
    }

    /// Stage the per-frame idle-escalation candidate list. Must be called
    /// before `process_frame` to take effect on the *current* frame
    /// (`process_frame_inner` consumes `staged_escalation_count` at entry and
    /// resets it to 0; the count fires the Stage 4d forward dispatch recorded
    /// into that frame's command buffer).
    ///
    /// `candidates` is a slice of flat tile indices (row-major). The slice is
    /// truncated to `MAX_ESCALATION_PER_FRAME` if longer. Writes are to
    /// HOST_COHERENT buffers — visible to the GPU on the next submit without
    /// an explicit flush.
    pub fn set_escalation_candidates(&mut self, candidates: &[u32]) {
        let n = candidates.len().min(MAX_ESCALATION_PER_FRAME);
        // SAFETY: cdf53_escalation_list_ptr is a HOST_VISIBLE | HOST_COHERENT
        // persistently-mapped pointer into a buffer of MAX_ESCALATION_PER_FRAME
        // u32 entries, allocated in setup.rs. Writing `n` entries is within bounds.
        unsafe {
            std::ptr::copy_nonoverlapping(candidates.as_ptr(), self.cdf53_escalation_list.ptr, n);
        }
        self.staged_escalation_count = n as u32;
    }

    /// Invalidate the GPU SAD baseline by dropping `prev_image` and arming the
    /// no-snapshot cushion for the next `force_frames` frames.
    ///
    /// While the cushion is active, every frame is reported as fully dirty
    /// without snapshotting a new baseline — datagrams dropped during the
    /// cushion period (e.g. QUIC slow-start, or a lossy→lossless repaint
    /// burst) naturally re-surface as dirty until the cushion exhausts and
    /// the next frame becomes the first real snapshot.
    ///
    /// The cushion is the longer of what is already running and `force_frames`.
    ///
    /// Call sites:
    /// - `fire_session_reset` calls with `force_frames = 20` to cover QUIC
    ///   slow-start datagram loss after a new session connects.
    /// - The H264 → TileCodec handoff (`h264_exit_repaint`, `mark_next_repaint`)
    ///   queues `InvalidateBaseline(0)`: exactly one all-dirty frame, no
    ///   cushion, to overwrite the H.264 lossy render. It is not called when no
    ///   picture reached the screen.
    pub fn invalidate_baseline(&mut self, force_frames: u32) {
        // SAFETY: `&mut self` owns the device and `prev_image`. After a successful
        // `device_wait_idle` below no GPU work references the image (on an error, normally device
        // loss, where destroying the objects is allowed, the teardown proceeds anyway), and
        // `destroy_prev_frame` takes the image by value, so it is destroyed once.
        unsafe {
            // device_wait_idle ensures no in-flight GPU work still references
            // the prev_image we're about to destroy. The Drop impl uses the
            // same pattern.
            self.device.device_wait_idle().ok();
            if let Some(prev) = self.prev_image.take() {
                self.destroy_prev_frame(prev);
            }
        }
        // Never shorten a cushion already running: a session reset's 20 frames
        // must survive the 1- or 2-frame repaints the mode handoff and the
        // stuck-entry retire ask for right after it.
        self.force_all_dirty_remaining = self.force_all_dirty_remaining.max(force_frames);
    }
}

// ---------------------------------------------------------------------------
// Drop
// ---------------------------------------------------------------------------

impl Drop for GpuFrameProcessor {
    fn drop(&mut self) {
        #[cfg(test)]
        let _gpu = crate::gpu_test_lock::lock();
        // SAFETY: `&mut self` is the last use of the processor. After a successful
        // `device_wait_idle` no GPU work is in flight (on an error, normally device loss, where
        // destroying the objects is allowed, the teardown proceeds anyway); every handle below is
        // owned by `self`, made from `self.device`, and destroyed exactly once, before the device
        // that made it; the mapped pointers are unmapped with their memory.
        unsafe {
            self.device.device_wait_idle().ok();

            if let Some(prev) = self.prev_image.take() {
                self.destroy_prev_frame(prev);
            }
            if let Some(up) = self.upload.take() {
                self.destroy_upload(up);
            }
            self.drop_dmabuf_screen();

            // NV12 buffer
            if let Some(nv12) = self.nv12_buffer.take() {
                self.device.unmap_memory(nv12.memory);
                self.device.destroy_buffer(nv12.buffer, None);
                self.device.free_memory(nv12.memory, None);
            }

            // SAD resources
            self.sad_buf.destroy(&self.device);

            // Analysis buffer
            self.analysis_buf.destroy(&self.device);

            // PalRLE compact list buffer
            self.palrle_compact_list.destroy(&self.device);

            // PalRLE compact count buffer
            self.palrle_compact_count.destroy(&self.device);

            // PalRLE indirect args buffer (no CPU mapping to unmap)
            self.palrle_indirect_args_buf.destroy(&self.device);

            // palette_fold buffers
            self.per_tile_frame_palette_id.destroy(&self.device);

            // hash_table buffer (no persistent CPU mapping)
            self.hash_table.destroy(&self.device);

            self.frame_palette_count.destroy(&self.device);

            self.frame_palette_set.destroy(&self.device);

            self.device
                .destroy_descriptor_pool(self.descriptor_pool, None);

            // NV12 pipeline
            self.nv12.destroy(&self.device);

            // SAD pipeline
            self.sad.destroy(&self.device);

            // Analysis pipeline
            self.analysis.destroy(&self.device);

            // PalRLE compact pipeline
            self.palrle_compact.destroy(&self.device);

            // Cdf53 compact buffers (Stage 4a)
            self.device.unmap_memory(self.cdf53_compact_list_memory);
            self.device
                .destroy_buffer(self.cdf53_compact_list_buffer, None);
            self.device
                .free_memory(self.cdf53_compact_list_memory, None);

            self.device.unmap_memory(self.cdf53_compact_count_memory);
            self.device
                .destroy_buffer(self.cdf53_compact_count_buffer, None);
            self.device
                .free_memory(self.cdf53_compact_count_memory, None);

            // Cdf53 compact pipeline (Stage 4a)
            self.cdf53_compact.destroy(&self.device);

            // Cdf53 indirect-args buffer (Stage 4b)
            self.cdf53_dispatch_args.destroy(&self.device);

            // Cdf53 indirect-args pipeline (Stage 4b)
            self.cdf53_indirect_args.destroy(&self.device);

            // Cdf53 coefficient buffer (the cdf53-diag forward comparison)
            #[cfg(feature = "cdf53-diag")]
            {
                self.device.unmap_memory(self.cdf53_coefficients_memory);
                self.device
                    .destroy_buffer(self.cdf53_coefficients_buffer, None);
                self.device
                    .free_memory(self.cdf53_coefficients_memory, None);
            }

            // Idle-escalation buffers
            self.cdf53_escalation_list.destroy(&self.device);
            self.cdf53_fallback_list.destroy(&self.device);

            // Cdf53 forward pipeline (Stage 4c)
            self.cdf53_forward.destroy(&self.device);

            // Cdf53 encode pipelines and outputs
            self.cdf53_encode_wg.destroy(&self.device);
            if let Some(sg) = &self.cdf53_encode_sg {
                sg.destroy(&self.device);
            }
            self.cdf53_dirty_out.destroy(&self.device);
            self.cdf53_escalation_out.destroy(&self.device);
            self.cdf53_fallback_out.destroy(&self.device);

            // PalRLE indirect-args pipeline
            self.palrle_indirect_args.destroy(&self.device);

            // palette_fold pipeline
            self.palette_fold.destroy(&self.device);

            // palette_subset_fold_init pipeline
            self.palette_subset_fold_init.destroy(&self.device);

            // palette_subset_fold pipeline
            self.palette_subset_fold.destroy(&self.device);

            // folded_into buffer
            self.folded_into.destroy(&self.device);

            // pal_rle_index pipeline (Stage 3)
            self.pal_rle_index.destroy(&self.device);

            // index_buffer (Stage 3 output)
            self.index.destroy(&self.device);

            // Persistent per-frame command buffer + fence: device_wait_idle
            // above means nothing is in flight. Fence before the device is
            // destroyed; command buffer before its pool.
            self.device.destroy_fence(self.frame_fence, None);
            self.device
                .free_command_buffers(self.command_pool, &[self.frame_cmd]);
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

mod cdf53_encode;
mod error;
mod frame;
mod setup;

// Test builds: encoders whose start-up self-test fails on purpose, per
// thread (the construction runs the self-test on the calling thread).
#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SELF_TEST: std::cell::RefCell<Vec<Cdf53Encoder>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub use cdf53_encode::Cdf53Encoded;
use cdf53_encode::{
    Cdf53Encoder, MAX_TILE_PASSES_PAYLOAD, RECORD_WORDS, RecordError, decode_slot, self_test_tiles,
};

#[cfg(test)]
pub(crate) mod dmabuf_fixture;

#[cfg(test)]
mod ingest_tests;

#[cfg(test)]
mod dmabuf_pipeline_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod outputs_tests;

#[cfg(test)]
mod readback_bench;

#[cfg(test)]
mod reference_tests;

#[cfg(test)]
mod damage_tests;
/// A real dma-buf for the tests of the frame backend (see its definition).
#[cfg(test)]
pub(crate) use damage_tests::ProducerBuffer;

#[cfg(test)]
mod fallback_tests;

#[cfg(test)]
mod cdf53_shader_gen;

#[cfg(all(test, feature = "cdf53-diag"))]
mod cdf53_forward_gate_tests;

#[cfg(test)]
mod cdf53_encode_gate_tests;
