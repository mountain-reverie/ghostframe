// SPDX-License-Identifier: MIT OR Apache-2.0
//! How many tiles one compute dispatch of a tile pipeline may carry.
//!
//! A tile pipeline dispatches `(tiles, 2, 2)`: one workgroup column per tile.
//! A dimension holds at most the device's `max_compute_workgroups_per_dimension`
//! (65535 on every portable device), so a frame of 8192x8192 (65536 tiles) is
//! one tile too many; and the per-tile buffers a dispatch binds (RGBA pixels
//! are 4 KiB a tile) must each fit `max_storage_buffer_binding_size` and
//! `max_buffer_size`, which is often 128 / 256 MiB and so 32768 tiles of RGBA.
//! wgpu validates both as errors that, unhandled, are a panic or a dropped draw.
//!
//! A pipeline splits a longer list into chunks of [`max_tiles_per_dispatch`]
//! and gives each chunk buffers of its own, so every chunk's writes can be
//! queued ahead of the single submit without overwriting another's.

use std::ops::Range;

/// The most tiles one dispatch may carry on `limits`, given the bytes each tile
/// takes in every per-tile buffer the dispatch binds (`per_tile_bytes`). Never
/// zero.
pub fn max_tiles_per_dispatch(limits: &wgpu::Limits, per_tile_bytes: &[u64]) -> usize {
    let mut n = u64::from(limits.max_compute_workgroups_per_dimension);
    for &bytes in per_tile_bytes {
        n = n
            .min(limits.max_storage_buffer_binding_size / bytes)
            .min(limits.max_buffer_size / bytes);
    }
    n.max(1) as usize
}

/// `0..n` in pieces of at most `per` (at least 1).
pub fn chunks(n: usize, per: usize) -> impl Iterator<Item = Range<usize>> {
    let per = per.max(1);
    (0..n.div_ceil(per)).map(move |i| i * per..((i + 1) * per).min(n))
}

#[cfg(test)]
mod tests {
    use super::{chunks, max_tiles_per_dispatch};

    #[test]
    fn the_workgroup_limit_and_every_buffer_bound_the_chunk() {
        let mut l = wgpu::Limits::downlevel_defaults();
        l.max_compute_workgroups_per_dimension = 65535;
        l.max_storage_buffer_binding_size = 128 << 20;
        l.max_buffer_size = 256 << 20;
        // 8-byte work entries alone: the workgroup limit binds.
        assert_eq!(max_tiles_per_dispatch(&l, &[8]), 65535);
        // 4 KiB of pixels a tile: the 128 MiB binding binds, 32768 tiles.
        assert_eq!(max_tiles_per_dispatch(&l, &[8, 4096]), 32768);
        // A device that allows less than one tile still gets one.
        l.max_storage_buffer_binding_size = 16;
        assert_eq!(max_tiles_per_dispatch(&l, &[4096]), 1);
    }

    #[test]
    fn chunks_cover_the_list_once_and_none_is_over_the_cap() {
        for (n, per) in [(0, 4), (1, 4), (4, 4), (5, 4), (65536, 65535), (9, 1)] {
            let got: Vec<_> = chunks(n, per).collect();
            assert!(
                got.iter().all(|r| r.len() <= per && !r.is_empty()),
                "{got:?}"
            );
            assert_eq!(got.iter().map(|r| r.len()).sum::<usize>(), n);
            let mut next = 0;
            for r in got {
                assert_eq!(r.start, next, "contiguous");
                next = r.end;
            }
        }
        assert_eq!(chunks(65536, 65535).count(), 2, "one tile over takes two");
    }
}
