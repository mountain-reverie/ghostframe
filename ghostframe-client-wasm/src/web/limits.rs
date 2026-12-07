// SPDX-License-Identifier: MIT OR Apache-2.0
//! Replaces the TypeScript frame_limits.ts, deleted with the TypeScript renderer.
//!
//! A `FrameDimensions` event drives a framebuffer allocation proportional to
//! width x height. The authoritative per-axis bound is the core's
//! `MAX_FRAME_DIMENSION` (read from there, not retyped); this adds a tile
//! count bound: the upper bound the owner set for the web client, 8K
//! (7680x4320) and so also dual 4K (7680x2160). The old bound (16383 tiles)
//! came from a one-dispatch-per-frame design (4 workgroups a tile against a
//! 65535 dispatch limit); the RGBA and PalRLE pipelines now split a batch into
//! chunks (`ghostframe_render::pipelines::dispatch`) and the CDF 5/3 grid
//! flushes at most `MAX_TILES_PER_FLUSH` tiles, so nothing there bounds the
//! frame any more and this is a policy limit.
//!
//! The TypeScript also rejected non-integers, negatives and NaN; a `u32`
//! cannot hold those, so those vitest cases have no Rust twin by construction.

use ghostframe_client_core::MAX_FRAME_DIMENSION;
use ghostframe_protocol::tile::TILE_SIZE;

/// The widest and tallest picture the web client is built for (8K UHD).
pub const MAX_WIDTH: u32 = 7680;
pub const MAX_HEIGHT: u32 = 4320;

/// Tiles of a `MAX_WIDTH` x `MAX_HEIGHT` picture (240 x 135 = 32400): the most
/// a frame may need. Any shape that needs no more is accepted, so dual 4K
/// (7680x2160, 16320 tiles) is covered with room to spare.
pub const MAX_TILES: u32 = MAX_WIDTH.div_ceil(TILE_SIZE) * MAX_HEIGHT.div_ceil(TILE_SIZE);

/// `Ok` when a server-announced size is safe to allocate; otherwise why not.
pub fn check_frame_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!("empty size {width}x{height}"));
    }
    if width > MAX_FRAME_DIMENSION || height > MAX_FRAME_DIMENSION {
        return Err(format!(
            "size {width}x{height} exceeds the {MAX_FRAME_DIMENSION}px limit"
        ));
    }
    let tiles = width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE);
    if tiles > MAX_TILES {
        return Err(format!(
            "size {width}x{height} needs more than {MAX_TILES} tiles"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ordinary_and_boundary_sizes() {
        for (w, h) in [
            (640, 480),
            (1920, 1080),
            (3840, 2160),
            (MAX_WIDTH, MAX_HEIGHT),
            (MAX_WIDTH, 2160),
            (MAX_FRAME_DIMENSION, 1),
            (1, MAX_FRAME_DIMENSION),
        ] {
            assert!(check_frame_dimensions(w, h).is_ok(), "{w}x{h}");
        }
    }

    #[test]
    fn rejects_oversize_and_empty_sizes_and_too_many_tiles() {
        for (w, h) in [
            (MAX_FRAME_DIMENSION + 1, 480),
            (640, MAX_FRAME_DIMENSION + 1),
            (u32::MAX, u32::MAX),
            (0, 480),
            (640, 0),
            // fits per axis, needs more than MAX_TILES tiles
            (MAX_FRAME_DIMENSION, MAX_HEIGHT),
            (MAX_FRAME_DIMENSION, MAX_FRAME_DIMENSION),
            // exactly one tile column / row past the 8K grid
            (MAX_WIDTH + TILE_SIZE, MAX_HEIGHT),
            (MAX_WIDTH, MAX_HEIGHT + TILE_SIZE),
            // a pixel past the last tile edge opens a new column
            (MAX_WIDTH + 1, MAX_HEIGHT),
        ] {
            assert!(check_frame_dimensions(w, h).is_err(), "{w}x{h}");
        }
    }

    #[test]
    fn the_tile_limit_is_exactly_the_8k_grid() {
        assert_eq!(MAX_TILES, 240 * 135);
        let tiles = |w: u32, h: u32| w.div_ceil(TILE_SIZE) * h.div_ceil(TILE_SIZE);
        assert_eq!(tiles(MAX_WIDTH, MAX_HEIGHT), MAX_TILES);
        assert_eq!(tiles(7680, 2160), 240 * 68, "dual 4K is under the limit");
        // The last frame that fits and the first that does not, by one tile.
        assert!(check_frame_dimensions(MAX_WIDTH, MAX_HEIGHT).is_ok());
        let err = check_frame_dimensions(MAX_WIDTH + 1, MAX_HEIGHT).unwrap_err();
        assert!(err.contains("32400"), "{err}");
        // Other shapes of the same area are judged by tiles, not by axis.
        assert!(check_frame_dimensions(MAX_FRAME_DIMENSION, 126 * TILE_SIZE).is_ok()); // 256 x 126 = 32256
        assert!(check_frame_dimensions(MAX_FRAME_DIMENSION, 127 * TILE_SIZE).is_err()); // 256 x 127 = 32512
    }

    #[test]
    fn the_limit_covers_what_the_u8_tile_grid_can_address_and_not_much_more() {
        // Tile coordinates are u8 with two values reserved as sentinels.
        let addressable = (254 + 1) * TILE_SIZE;
        assert!(MAX_FRAME_DIMENSION >= addressable - TILE_SIZE);
        assert!(MAX_FRAME_DIMENSION <= addressable + TILE_SIZE * 8);
    }
}
