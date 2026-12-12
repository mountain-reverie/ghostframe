// SPDX-License-Identifier: MIT OR Apache-2.0
pub const TILE_SIZE: u32 = 32;
pub const BPP: u32 = 4;

/// Most tiles per axis a server serves. A server-side limit, not a wire one:
/// a tile's column and row are u16 on the wire (the client's own limit is its
/// `MAX_FRAME_DIMENSION`); the server keeps them in a byte, so a grid of 254
/// tiles is as far as its tile bookkeeping goes.
pub const MAX_GRID_TILES_PER_AXIS: u32 = 254;

/// The widest or tallest picture, in pixels, a server serves:
/// `MAX_GRID_TILES_PER_AXIS` tiles of `TILE_SIZE`. Display negotiation, the
/// display ceiling and attach mode all stop here, so no mode is granted that
/// the server's tile grid cannot address.
pub const MAX_SERVED_DIMENSION: u32 = MAX_GRID_TILES_PER_AXIS * TILE_SIZE;
pub const TILE_BYTES: usize = (TILE_SIZE * TILE_SIZE * BPP) as usize;
