// SPDX-License-Identifier: AGPL-3.0-or-later
//! `TileGrid::try_new` and `TileCoord`: the wire's one-byte tile coordinates
//! cannot alias, because no grid larger than the wire can hold is ever built.
//!
//! Review 2026-11-25, LD-5 (owner decision D11: cap the grid at 254 tiles).

use super::*;

#[test]
fn the_limit_is_254_tiles_of_32_px() {
    assert_eq!(MAX_GRID_TILES_PER_AXIS, 254);
    assert_eq!(MAX_SERVED_DIMENSION, 8128);
    // The text names the same numbers.
    let text = GridTooLarge {
        width: 1,
        height: 1,
    }
    .to_string();
    assert!(text.contains("254") && text.contains("8128"), "{text}");
}

#[test]
fn a_grid_at_the_limit_is_built_and_one_pixel_more_is_refused() {
    let g = TileGrid::try_new(8128, 1080).expect("8128 px is 254 tiles");
    assert_eq!(g.cols, 254);
    assert!(TileGrid::try_new(8129, 1080).is_err(), "255 columns");
    let g = TileGrid::try_new(1920, 8128).expect("8128 px tall");
    assert_eq!(g.rows, 254);
    assert_eq!(
        TileGrid::try_new(1920, 8129).unwrap_err(),
        GridTooLarge {
            width: 1920,
            height: 8129
        }
    );
    // The case the review found: 8224 px is 257 columns, and column 256 used
    // to wrap to column 0.
    assert!(TileGrid::try_new(8224, 64).is_err());
    assert!(
        TileGrid::try_new(0, 0).is_ok(),
        "an empty picture has no tiles"
    );
}

/// Every tile of the largest grid has a distinct coordinate below both
/// sentinels: nothing aliases and nothing reads as "not a tile".
#[test]
fn the_largest_grid_has_distinct_coordinates_below_the_sentinels() {
    let g = TileGrid::try_new(8128, 8128).unwrap();
    let mut seen = std::collections::HashSet::new();
    for c in g.coords() {
        assert!(c.x < 0xFE && c.y < 0xFE, "{c:?} reaches a sentinel");
        assert!(seen.insert(c), "{c:?} appears twice");
    }
    assert_eq!(seen.len(), 254 * 254);
    assert_eq!(g.coords().count() as u32, g.tile_count());
}

#[test]
fn coord_is_row_major_and_refuses_an_index_past_the_grid() {
    let g = TileGrid::try_new(96, 64).unwrap(); // 3 x 2
    assert_eq!(g.coord(0), TileCoord::new(0, 0));
    assert_eq!(g.coord(4), TileCoord::new(1, 1));
    assert_eq!(g.coord(5), TileCoord::new(2, 1));
    assert_eq!(g.coord(6), None);
    assert_eq!(g.coord(u32::MAX), None);
}

/// A flat index that the GPU wrote, or any other that does not fit the wire,
/// is `None`, never a wrapped coordinate.
#[test]
fn from_flat_never_wraps() {
    assert_eq!(TileCoord::from_flat(257, 1), None, "column 0, row 257");
    assert_eq!(TileCoord::from_flat(256, 257), TileCoord::new(256, 0));
    assert_eq!(TileCoord::new(256, 0), None);
    assert_eq!(TileCoord::new(0, 256), None);
    assert_eq!(
        TileCoord::new(254, 0),
        None,
        "254 is outside a 254-tile grid"
    );
    assert_eq!(
        TileCoord::new(253, 253).map(TileCoord::as_u32),
        Some((253, 253))
    );
    assert_eq!(TileCoord::from_flat(5, 0), None, "no columns");
}
