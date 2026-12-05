// SPDX-License-Identifier: AGPL-3.0-or-later
#![cfg_attr(not(test), warn(clippy::cast_possible_truncation))]
pub(crate) use ghostframe_protocol::tile::{
    BPP, MAX_GRID_TILES_PER_AXIS, MAX_SERVED_DIMENSION, TILE_BYTES, TILE_SIZE,
};

/// Sentinel value for `TileMetrics::unique_colors` indicating the GPU compute
/// estimator has not run yet (M3.0 always uses this — backing lands in M3.3).
/// Classifier rules consulting `unique_colors` treat the sentinel as "unknown".
pub(crate) const UNIQUE_COLORS_UNKNOWN: u16 = u16::MAX;

/// Sentinel value for `TileMetrics::edge_density` indicating the GPU compute
/// estimator has not run yet (M3.0 always uses this — backing lands in M3.3).
/// Classifier rules consulting `edge_density` treat NaN as "unknown".
pub(crate) const EDGE_DENSITY_UNKNOWN: f32 = f32::NAN;

/// Per-tile metrics consumed by the classifier. See
/// `docs/specs/ghostframe-initial-spec.md` §4.2.
///
/// Note: `PartialEq` is intentionally partial — two default-initialized
/// `TileMetrics` values compare unequal because `edge_density` is NaN.
/// Callers testing equality must check `edge_density` with `.is_nan()`
/// separately when the sentinel may be in effect.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TileMetrics {
    /// Exponential moving average of change frequency (Hz). Alpha = 0.1.
    /// Updated each frame: `freq = freq * 0.9 + (changed ? 60.0 : 0.0) * 0.1`.
    pub change_freq_hz: f32,

    /// SAD of the most recent change normalized to [0.0, 1.0] per pixel.
    /// 0.0 means identical, 1.0 means every pixel maximally different.
    /// In M3.0 this field is always 0.0 — `MetricsTracker::record_frame` only
    /// updates `change_freq_hz` and `idle_frames` from the dirty bitmap.
    /// Populated in M3.1+ from GPU SAD output.
    pub change_magnitude: f32,

    /// Approximate distinct color count from a hash-based GPU estimator.
    /// On the CPU path stays at `UNIQUE_COLORS_UNKNOWN`; populated on the GPU
    /// path by `tile_analysis.comp` (pre-M3.2 phase onwards).
    pub unique_colors: u16,

    /// Fraction of pixels with high gradient. On the CPU path stays at
    /// `EDGE_DENSITY_UNKNOWN`; populated on the GPU path by `tile_analysis.comp`
    /// (pre-M3.2 phase onwards).
    pub edge_density: f32,

    /// Consecutive frames this tile has been clean (not in the dirty set).
    /// Reset to 0 when the tile becomes dirty.
    pub idle_frames: u32,

    /// Last-decided per-tile codec state. Acts as hysteresis input on the
    /// next call to `classify_tile()` — the classifier reads it before
    /// overwriting it.
    pub codec_state: CodecState,

    /// Has this tile been escalated to CDF 5/3 refinement during its current
    /// generation? Set by `IoBridge`'s per-frame escalation sweep when it
    /// enqueues refinement passes. Reset by `Scheduler::bump_generation`'s
    /// callback (or equivalent path in io_bridge) whenever the generation
    /// changes. Prevents the sweep from re-enqueueing the same tile every
    /// frame after escalation while it's still idle.
    pub already_escalated_this_gen: bool,
}

impl Default for TileMetrics {
    fn default() -> Self {
        Self {
            change_freq_hz: 0.0,
            change_magnitude: 0.0,
            unique_colors: UNIQUE_COLORS_UNKNOWN,
            edge_density: EDGE_DENSITY_UNKNOWN,
            idle_frames: 0,
            codec_state: CodecState::Skip,
            already_escalated_this_gen: false,
        }
    }
}

/// Per-tile codec assignment chosen by the classifier. Variant set is fixed
/// by the source spec. In M3.0 the classifier may return any of these values,
/// and the emission layer sends each as its codec: Solid, PalRle or CDF 5/3.
/// A state with no tile encoder of its own (Skip, H264, PixelPerfect on a
/// dirty tile) goes out as CDF 5/3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecState {
    Skip,
    H264 {
        frames_in_h264: u32,
    },
    /// PalRLE-classified tile.
    ///
    /// `palette_id` semantics depend on lifecycle position (design D8):
    /// - **Pre-Phase-A** (immediately after `classify_tile`): `palette_id == 0`
    ///   is a *feasibility placeholder* meaning "this tile is PalRLE-feasible,
    ///   no persistent slot allocated yet".
    /// - **Post-Phase-A** (overwritten by `IoBridge::phase_a_palette_allocation`):
    ///   `palette_id` is the real persistent slot id 0..=255, used by Phase B
    ///   to encode the wire payload and by the client to look up the palette.
    ///
    /// The boundary is clear in code: Phase A is the only thing that
    /// overwrites this field. Other code paths that read `CodecState::PalRle`
    /// outside the Phase-A boundary should treat `palette_id` as the real id.
    PalRle {
        palette_id: u8,
    },
    Solid,
    Cdf53 {
        passes_sent: u8,
        /// Bitmap of passes actually sent for this tile's current
        /// generation (bit *i* set ⇒ pass *i* was transmitted). Sparse
        /// encoding skips empty bit-planes, so this is not necessarily a
        /// contiguous `0..N` prefix and cannot be represented as a count.
        /// Set from `encode_passes_sparse`'s return value at the point of
        /// actual encoding; classification sites that haven't encoded yet
        /// use the full `0x3FFF` (all 14 passes) as a placeholder that gets
        /// overwritten once Phase B runs.
        present_passes: u16,
    },
    PixelPerfect,
}

/// Whole-frame emission mode chosen by the classifier per frame_seq.
/// `H264` means the full-frame VA-API encoder runs; `TileCodec` means each
/// dirty tile is emitted as its own tile datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    H264,
    TileCodec,
}

pub(crate) mod metrics_tracker;
pub(crate) use metrics_tracker::MetricsTracker;

pub(crate) mod classifier;
pub(crate) mod first_pass;
pub(crate) use classifier::Classifier;

pub(crate) mod escalation;
pub(crate) use escalation::detect_escalation_candidates;

#[derive(Debug, Clone)]
pub(crate) struct TileGrid {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
}

/// A tile's column and row as the wire carries them.
///
/// Built only from a position inside a [`TileGrid`] (so below
/// [`MAX_GRID_TILES_PER_AXIS`] on both axes, and below the `0xFE` sentinels),
/// by [`TileGrid::coord`], or checked by [`TileCoord::new`] and
/// [`TileCoord::from_flat`] for an index that came from outside the grid
/// (the GPU writes some of them). There is no unchecked narrowing to `u8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TileCoord {
    pub x: u8,
    pub y: u8,
}

impl TileCoord {
    /// `(x, y)` as a wire coordinate, or `None` when either does not fit
    /// below [`MAX_GRID_TILES_PER_AXIS`].
    pub(crate) fn new(x: u32, y: u32) -> Option<Self> {
        if x >= MAX_GRID_TILES_PER_AXIS || y >= MAX_GRID_TILES_PER_AXIS {
            return None;
        }
        Some(Self {
            x: u8::try_from(x).ok()?,
            y: u8::try_from(y).ok()?,
        })
    }

    /// The coordinate of row-major tile index `flat` in a grid `cols` wide,
    /// or `None` for a zero width or an index that lands off the wire's range.
    pub(crate) fn from_flat(flat: u32, cols: u32) -> Option<Self> {
        if cols == 0 {
            return None;
        }
        Self::new(flat % cols, flat / cols)
    }

    /// The same position as grid indices.
    #[cfg(test)]
    pub(crate) fn as_u32(self) -> (u32, u32) {
        (u32::from(self.x), u32::from(self.y))
    }
}

/// A picture too wide or too tall for the wire's one-byte tile coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "{width}x{height} needs more than 254 tiles on an axis (at most 8128 px); \
     the wire's tile coordinates are one byte"
)]
pub(crate) struct GridTooLarge {
    pub width: u32,
    pub height: u32,
}

impl TileGrid {
    /// The grid of a `width` x `height` picture, or [`GridTooLarge`] when it
    /// has more than [`MAX_GRID_TILES_PER_AXIS`] tiles on an axis. An empty
    /// picture is a grid of no tiles.
    pub(crate) fn try_new(width: u32, height: u32) -> Result<Self, GridTooLarge> {
        let cols = width.div_ceil(TILE_SIZE);
        let rows = height.div_ceil(TILE_SIZE);
        if cols > MAX_GRID_TILES_PER_AXIS || rows > MAX_GRID_TILES_PER_AXIS {
            return Err(GridTooLarge { width, height });
        }
        Ok(Self {
            width,
            height,
            cols,
            rows,
        })
    }

    /// [`try_new`](Self::try_new) for a size a test knows is in range.
    #[cfg(test)]
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self::try_new(width, height).expect("a test grid within the wire's limit")
    }

    /// The wire coordinate of row-major tile `idx`, or `None` past the grid.
    #[cfg(test)]
    pub(crate) fn coord(&self, idx: u32) -> Option<TileCoord> {
        if idx >= self.tile_count() {
            return None;
        }
        TileCoord::from_flat(idx, self.cols)
    }

    /// Every tile's coordinate, row-major.
    #[cfg(test)]
    pub(crate) fn coords(&self) -> impl Iterator<Item = TileCoord> + '_ {
        (0..self.tile_count()).filter_map(|idx| self.coord(idx))
    }

    #[cfg(test)]
    pub(crate) fn tile_count(&self) -> u32 {
        self.cols * self.rows
    }

    /// Extract a 32x32 tile at grid position (tile_x, tile_y) from a packed pixel buffer.
    ///
    /// `stride` is the number of bytes per row in the source buffer.
    /// Edge tiles are zero-padded to the full `TILE_BYTES` size.
    pub(crate) fn extract_tile(
        &self,
        pixels: &[u8],
        stride: u32,
        tile_x: u32,
        tile_y: u32,
    ) -> Vec<u8> {
        let mut out = vec![0u8; TILE_BYTES];

        let origin_x = tile_x * TILE_SIZE;
        let origin_y = tile_y * TILE_SIZE;

        // How many pixels this tile actually covers (may be less at edges).
        let copy_w = (self.width.saturating_sub(origin_x)).min(TILE_SIZE);
        let copy_h = (self.height.saturating_sub(origin_y)).min(TILE_SIZE);

        for row in 0..copy_h {
            let src_row = origin_y + row;
            let src_offset = (src_row * stride + origin_x * BPP) as usize;
            let dst_offset = (row * TILE_SIZE * BPP) as usize;
            let row_bytes = (copy_w * BPP) as usize;
            // Only copy if source data is within bounds
            if src_offset + row_bytes <= pixels.len() {
                out[dst_offset..dst_offset + row_bytes]
                    .copy_from_slice(&pixels[src_offset..src_offset + row_bytes]);
            }
        }

        out
    }

    /// The tile's top-left pixel: what `encode_solid` sends for a uniform
    /// tile, read in place.
    ///
    /// Equal to `encode_solid(&self.extract_tile(..))` by construction,
    /// including the zero pixel `extract_tile` yields when the source
    /// buffer is too short to hold the tile's first row.
    pub(crate) fn first_pixel(
        &self,
        pixels: &[u8],
        stride: u32,
        tile_x: u32,
        tile_y: u32,
    ) -> [u8; 4] {
        let origin_x = tile_x * TILE_SIZE;
        let origin_y = tile_y * TILE_SIZE;
        let copy_w = (self.width.saturating_sub(origin_x)).min(TILE_SIZE);
        let copy_h = (self.height.saturating_sub(origin_y)).min(TILE_SIZE);
        let offset = (origin_y * stride + origin_x * BPP) as usize;
        let row_bytes = (copy_w * BPP) as usize;
        if copy_w == 0 || copy_h == 0 || offset + row_bytes > pixels.len() {
            return [0; 4];
        }
        [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ]
    }

    /// Iterate all tile coordinates (col, row) in row-major order.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub(crate) fn iter_coords(&self) -> impl Iterator<Item = (u32, u32)> {
        let cols = self.cols;
        let rows = self.rows;
        (0..rows).flat_map(move |row| (0..cols).map(move |col| (col, row)))
    }
}

/// Tracks which tiles changed against their last-committed content.
///
/// `prev_tiles` is a per-tile last-committed reference: a tile is rewritten
/// only when it is reported dirty (and not in a no-commit update), the same
/// policy the GPU path implements in `tile_sad`. (The CPU compare is exact
/// equality with no SAD threshold, so it is not the same rule as the GPU path: any change commits the tile, and sub-threshold drift never arises. A PR 6 oracle comparing the two must not expect identical dirty sets for small changes.)
///
/// Uses a single flat `Vec<u8>` buffer to store all previous tile data,
/// avoiding one heap allocation per tile. On the first frame (when the
/// buffer is empty) every tile is reported as dirty.
pub struct DirtyTracker {
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    cols: u32,
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    rows: u32,
    prev_tiles: Vec<u8>,
    /// True once at least one committing update (`update` or `update_with_hints`)
    /// has been called. Used to detect the transition out of QUIC slow-start mode,
    /// where prev_tiles holds all-zeros rather than actual committed pixel data.
    committed: bool,
}

impl DirtyTracker {
    pub fn new(cols: u32, rows: u32) -> Self {
        Self {
            cols,
            rows,
            prev_tiles: Vec::new(),
            committed: false,
        }
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn resize(&mut self, cols: u32, rows: u32) {
        self.cols = cols;
        self.rows = rows;
        self.prev_tiles.clear();
        self.committed = false;
    }

    /// Clear all stored state so the next frame is treated as the first
    /// (all tiles reported dirty). Used when a new client connects.
    pub fn reset(&mut self) {
        self.prev_tiles.clear();
        self.committed = false;
    }

    /// Returns true if at least one committing update has been performed.
    /// False means prev_tiles holds all-zeros (QUIC slow-start baseline),
    /// not actual captured pixel data.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn has_been_committed(&self) -> bool {
        self.committed
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn update(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        height: u32,
    ) -> Vec<(u32, u32)> {
        self.update_inner(pixels, stride, width, height, true)
    }

    /// Like `update`, but don't store current tiles as prev — dirty tiles will
    /// remain dirty on the next call. Used during QUIC slow-start where
    /// datagrams may be silently dropped by congestion control.
    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn update_no_commit(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        height: u32,
    ) -> Vec<(u32, u32)> {
        self.update_inner(pixels, stride, width, height, false)
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    fn update_inner(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        height: u32,
        commit: bool,
    ) -> Vec<(u32, u32)> {
        // A picture the wire's tile coordinates cannot address has no tiles to
        // report. The server refuses one before it gets here
        // (`IoBridge::process_frame`); this tracker serves tests and benches.
        let Ok(grid) = TileGrid::try_new(width, height) else {
            return Vec::new();
        };
        if grid.cols != self.cols || grid.rows != self.rows {
            self.resize(grid.cols, grid.rows);
        }
        let first_frame = self.prev_tiles.is_empty();
        if first_frame {
            let count = (self.cols * self.rows) as usize;
            self.prev_tiles.resize(count * TILE_BYTES, 0);
        }
        let mut dirty = Vec::new();
        for (tile_x, tile_y) in grid.iter_coords() {
            let idx = (tile_y * self.cols + tile_x) as usize;
            let current = grid.extract_tile(pixels, stride, tile_x, tile_y);
            let prev = &self.prev_tiles[idx * TILE_BYTES..(idx + 1) * TILE_BYTES];
            if first_frame || prev != current.as_slice() {
                if commit {
                    self.prev_tiles[idx * TILE_BYTES..(idx + 1) * TILE_BYTES]
                        .copy_from_slice(&current);
                }
                dirty.push((tile_x, tile_y));
            }
        }
        if commit {
            self.committed = true;
        }
        dirty
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn update_with_hints(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        height: u32,
        hints: &[(u32, u32)],
    ) -> Vec<(u32, u32)> {
        self.update_with_hints_inner(pixels, stride, width, height, hints, true)
    }

    #[cfg_attr(
        not(any(test, feature = "bench-api")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    fn update_with_hints_inner(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        height: u32,
        hints: &[(u32, u32)],
        commit: bool,
    ) -> Vec<(u32, u32)> {
        // A picture the wire's tile coordinates cannot address has no tiles to
        // report. The server refuses one before it gets here
        // (`IoBridge::process_frame`); this tracker serves tests and benches.
        let Ok(grid) = TileGrid::try_new(width, height) else {
            return Vec::new();
        };
        if grid.cols != self.cols || grid.rows != self.rows {
            self.resize(grid.cols, grid.rows);
        }
        let first_frame = self.prev_tiles.is_empty();
        if first_frame {
            let count = (self.cols * self.rows) as usize;
            self.prev_tiles.resize(count * TILE_BYTES, 0);
        }
        let mut dirty = Vec::new();
        for &(tile_x, tile_y) in hints {
            if tile_x >= self.cols || tile_y >= self.rows {
                continue;
            }
            let idx = (tile_y * self.cols + tile_x) as usize;
            let current = grid.extract_tile(pixels, stride, tile_x, tile_y);
            let prev = &self.prev_tiles[idx * TILE_BYTES..(idx + 1) * TILE_BYTES];
            if first_frame || prev != current.as_slice() {
                if commit {
                    self.prev_tiles[idx * TILE_BYTES..(idx + 1) * TILE_BYTES]
                        .copy_from_slice(&current);
                }
                dirty.push((tile_x, tile_y));
            }
        }
        if commit {
            self.committed = true;
        }
        dirty
    }
}

#[cfg(test)]
mod proptest_strategies;

#[cfg(test)]
mod coord_tests;

#[cfg(test)]
mod tests_proptest;

#[cfg(test)]
mod dirty_tests {
    use super::*;

    #[test]
    fn first_frame_all_dirty() {
        let mut tracker = DirtyTracker::new(2, 2);
        let frame = vec![0u8; TILE_BYTES * 4]; // 2x2 grid, all zeros
        let dirty = tracker.update(&frame, 64 * 4, 64, 64);
        assert_eq!(dirty, vec![(0, 0), (1, 0), (0, 1), (1, 1)]);
    }

    #[test]
    fn unchanged_tiles_are_clean() {
        let mut tracker = DirtyTracker::new(2, 2);
        let frame = vec![42u8; TILE_BYTES * 4];
        let _ = tracker.update(&frame, 64 * 4, 64, 64);
        let dirty = tracker.update(&frame, 64 * 4, 64, 64);
        assert!(dirty.is_empty());
    }

    #[test]
    fn changed_tile_detected() {
        let mut tracker = DirtyTracker::new(2, 2);
        let frame = vec![0u8; 64 * 64 * 4];
        let _ = tracker.update(&frame, 64 * 4, 64, 64);

        let mut frame2 = frame.clone();
        frame2[33 * 4] = 255;
        let dirty = tracker.update(&frame2, 64 * 4, 64, 64);
        assert_eq!(dirty, vec![(1, 0)]);
    }

    #[test]
    fn damage_hints_narrow_check() {
        let mut tracker = DirtyTracker::new(2, 2);
        let frame = vec![0u8; 64 * 64 * 4];
        let _ = tracker.update(&frame, 64 * 4, 64, 64);

        let mut frame2 = frame.clone();
        for b in frame2.iter_mut() {
            *b = 99;
        }
        let dirty = tracker.update_with_hints(&frame2, 64 * 4, 64, 64, &[(0, 0)]);
        assert_eq!(dirty, vec![(0, 0)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_grid_dimensions() {
        let grid = TileGrid::new(1920, 1080);
        assert_eq!(grid.cols, 60);
        assert_eq!(grid.rows, 34);
        assert_eq!(grid.tile_count(), 2040);
    }

    #[test]
    fn tile_grid_exact_multiple() {
        let grid = TileGrid::new(640, 480);
        assert_eq!(grid.cols, 20);
        assert_eq!(grid.rows, 15);
    }

    #[test]
    fn tile_grid_small() {
        let grid = TileGrid::new(48, 48);
        assert_eq!(grid.cols, 2);
        assert_eq!(grid.rows, 2);
    }

    #[test]
    fn extract_tile_full_size() {
        // 64x64 frame; paint tile (1,0) — columns 32..64, rows 0..32 — red in BGRA.
        let stride = 64 * BPP;
        let mut pixels = vec![0u8; (64 * 64 * BPP) as usize];
        // Red in BGRA = [0, 0, 255, 255]
        for row in 0..32u32 {
            for col in 32..64u32 {
                let off = (row * stride + col * BPP) as usize;
                pixels[off] = 0; // B
                pixels[off + 1] = 0; // G
                pixels[off + 2] = 255; // R
                pixels[off + 3] = 255; // A
            }
        }

        let grid = TileGrid::new(64, 64);
        let tile = grid.extract_tile(&pixels, stride, 1, 0);

        assert_eq!(tile.len(), TILE_BYTES);
        // First pixel of extracted tile should be red BGRA.
        assert_eq!(&tile[0..4], &[0, 0, 255, 255]);
    }

    #[test]
    fn extract_tile_bad_stride_no_panic() {
        let pixels = vec![0u8; (64 * 64 * BPP) as usize];
        let grid = TileGrid::new(64, 64);
        // Stride is intentionally too small -- extract should not panic
        let tile = grid.extract_tile(&pixels, 64, 0, 1);
        assert_eq!(tile.len(), TILE_BYTES);
    }

    #[test]
    fn extract_tile_edge_partial() {
        // 48x48 frame → tile (1,1) covers columns 32..48 (16 px wide) and rows 32..48 (16 px
        // tall), but must be padded to a full 32x32 tile.
        let stride = 48 * BPP;
        let pixels = vec![1u8; (48 * 48 * BPP) as usize];

        let grid = TileGrid::new(48, 48);
        let tile = grid.extract_tile(&pixels, stride, 1, 1);

        assert_eq!(tile.len(), TILE_BYTES);
    }

    #[test]
    fn tile_metrics_default_uses_sentinels() {
        let m = TileMetrics::default();
        assert_eq!(m.unique_colors, UNIQUE_COLORS_UNKNOWN);
        assert!(m.edge_density.is_nan());
        assert_eq!(m.codec_state, CodecState::Skip);
        assert_eq!(m.idle_frames, 0);
        assert_eq!(m.change_freq_hz, 0.0);
        // Pin the NaN reflexivity trap: defaults compare unequal because of the
        // edge_density sentinel. Task 6 callers must avoid raw assert_eq! when
        // the sentinel may be in effect.
        assert_ne!(TileMetrics::default(), TileMetrics::default());
    }

    #[test]
    fn tile_metrics_default_has_already_escalated_false() {
        let m = TileMetrics::default();
        assert!(!m.already_escalated_this_gen);
    }

    /// `first_pixel` stands in for `encode_solid(extract_tile(..))` on the
    /// hot path, so it has to agree with it everywhere -- interior tiles,
    /// the partial tiles on the right and bottom edges, and a buffer too
    /// short to hold the tile.
    #[test]
    fn first_pixel_matches_the_solid_encoding_of_the_extracted_tile() {
        let (w, h) = (100u32, 70u32); // neither a multiple of 32
        let stride = w * BPP + 12; // padded rows
        let mut pixels = vec![0u8; (stride * h) as usize];
        for (i, b) in pixels.iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[3];
        }
        let grid = TileGrid::new(w, h);
        for (tx, ty) in grid.iter_coords() {
            // The second buffer ends 40 bytes into row 32: tile (0,1) has
            // its first pixel but not its first row, which `extract_tile`
            // leaves zeroed.
            let mid_row = (32 * stride + 40) as usize;
            for buf in [&pixels[..], &pixels[..mid_row], &pixels[..0]] {
                let tile = grid.extract_tile(buf, stride, tx, ty);
                assert_eq!(
                    grid.first_pixel(buf, stride, tx, ty),
                    crate::encoder::solid::encode_solid(&tile),
                    "tile ({tx},{ty}), buffer of {} bytes",
                    buf.len()
                );
            }
        }
    }
}
