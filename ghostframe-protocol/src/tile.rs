// SPDX-License-Identifier: MIT OR Apache-2.0
pub const TILE_SIZE: u32 = 32;
pub const BPP: u32 = 4;

/// Most tiles per axis a server serves. The wire carries a tile's column and
/// row as one byte, and `0xFE`/`0xFF` mark messages that are not a tile
/// (`EVICTION_SENTINEL_*`, `FRAME_DIMENSIONS_SENTINEL_*`), so a grid of 254
/// keeps every real tile below both sentinels on both axes.
pub const MAX_GRID_TILES_PER_AXIS: u32 = 254;

/// The widest or tallest picture, in pixels, a server serves:
/// `MAX_GRID_TILES_PER_AXIS` tiles of `TILE_SIZE`. Display negotiation, the
/// display ceiling and attach mode all stop here, so no mode is granted that
/// the tile grid cannot address.
pub const MAX_SERVED_DIMENSION: u32 = MAX_GRID_TILES_PER_AXIS * TILE_SIZE;
pub const TILE_BYTES: usize = (TILE_SIZE * TILE_SIZE * BPP) as usize;
