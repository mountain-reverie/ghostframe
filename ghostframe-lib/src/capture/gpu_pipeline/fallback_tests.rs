// SPDX-License-Identifier: AGPL-3.0-or-later
//! `encode_cdf53_tiles`: the GPU encode for tiles the frame's own compact pass
//! did not list. The oracle is the CPU encoder (`cdf53::forward` then
//! `encode_passes_sparse`), which the lossless contract is defined against:
//! exact, never toleranced.

use super::*;

const NEEDS_GPU: &str =
    "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip";

/// Deterministic tile content with every channel exercised: a gradient
/// perturbed by an xorshift stream, so adjacent tiles differ.
fn tile(seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    (0..32u32 * 32)
        .flat_map(|i| {
            let (x, y) = (i % 32, i / 32);
            let n = (next() % 41) as u32;
            [
                ((x * 8 + n) % 256) as u8,
                ((y * 8 + n * 3) % 256) as u8,
                (((x + y) * 4 + n * 5) % 256) as u8,
                255,
            ]
        })
        .collect()
}

fn check(n: usize) {
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let tiles: Vec<Vec<u8>> = (0..n as u64).map(tile).collect();
    let refs: Vec<&[u8]> = tiles.iter().map(|t| t.as_slice()).collect();
    let got = gpu.encode_cdf53_tiles(&refs).expect("encode failed");
    assert_eq!(got.len(), n);
    let bad = tiles
        .iter()
        .zip(&got)
        .filter(|(t, have)| **have != Cdf53Encoded::of_tile(t))
        .count();
    assert_eq!(bad, 0, "{bad}/{n} tiles differ from the CPU encoder");
}

#[test]
fn one_tile_matches_the_cpu_encoder_exactly() {
    check(1);
}

/// More than one row of the staging layout (32 per row) and a partial last row.
#[test]
fn a_multi_row_batch_matches_the_cpu_encoder_exactly() {
    check(70);
}

/// Crosses the chunk boundary, so the second submit reuses the buffers.
#[test]
fn a_batch_over_one_chunk_matches_the_cpu_encoder_exactly() {
    check(MAX_ESCALATION_PER_FRAME + 40);
}

#[test]
fn a_wrongly_sized_tile_is_rejected() {
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let short = vec![0u8; 100];
    assert!(gpu.encode_cdf53_tiles(&[&short]).is_err());
}

/// `encode_cdf53_screen_tiles` encodes tiles of the image kept from the last
/// dma-buf frame, where `encode_cdf53_tiles` is handed their pixels: both
/// must be the CPU encoding of the tile, so a fallback tile is the same bytes
/// whether its pixels crossed to the CPU or not. The frame is 200 x 100 at a
/// stride that is not tight: its last column of tiles is 8 pixels wide and
/// its last row 4 high, which the CPU path pads with zeroes. The producer
/// draws over its buffer once the frame has returned: the image is the
/// processor's own.
#[test]
fn dmabuf_real_screen_tiles_match_the_cpu_encoder_and_the_pixel_path_exactly() {
    use super::damage_tests::ProducerBuffer;
    use std::os::fd::AsFd;
    let (w, h, stride) = (200u32, 100u32, 200 * 4 + 24);
    let (cols, rows) = (7u32, 4u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    assert!(
        gpu.encode_cdf53_screen_tiles(&[0]).is_err(),
        "no frame yet: there is no screen to encode from"
    );
    let buffer = ProducerBuffer::new(&gpu, (stride * h) as usize);
    let grid = crate::tile::TileGrid::new(w, h);
    // Tiles 3 and 11 are uniform, the others noise; the fourth byte varies.
    let frame = |seed: u64| -> Vec<u8> {
        let mut bytes = vec![0xEE; (stride * h) as usize];
        for ty in 0..rows {
            for tx in 0..cols {
                let idx = ty * cols + tx;
                let t = tile(seed * 100 + u64::from(idx));
                for y in ty * 32..((ty + 1) * 32).min(h) {
                    for x in tx * 32..((tx + 1) * 32).min(w) {
                        let from = (((y % 32) * 32 + x % 32) * 4) as usize;
                        let at = (y * stride + x * 4) as usize;
                        if idx == 3 || idx == 11 {
                            bytes[at..at + 4].copy_from_slice(&[7, idx as u8, 200, 0]);
                        } else {
                            bytes[at..at + 3].copy_from_slice(&t[from..from + 3]);
                            bytes[at + 3] = (x ^ y) as u8;
                        }
                    }
                }
            }
        }
        bytes
    };
    let all: Vec<u32> = (0..cols * rows).collect();
    for seed in [1u64, 2] {
        let bytes = frame(seed);
        buffer.draw(&bytes);
        gpu.process_frame(buffer.fd.as_fd(), w, h, stride)
            .expect("process_frame");
        assert_eq!(
            gpu.last_ingest_tier(),
            Some(IngestTier::DmabufBuffer),
            "premise: the frame went through the GPU import"
        );
        assert_eq!(gpu.dmabuf_screen_size(), Some((w, h)));
        // The library has let go of the buffer; its producer draws again.
        buffer.draw(&vec![0x5A; bytes.len()]);

        let cpu_tiles: Vec<Vec<u8>> = all
            .iter()
            .map(|&idx| grid.extract_tile(&bytes, stride, idx % cols, idx / cols))
            .collect();
        let want: Vec<Cdf53Encoded> = cpu_tiles.iter().map(|t| Cdf53Encoded::of_tile(t)).collect();
        // Out of order and with a repeat: each slot is the tile it names.
        let asked: Vec<u32> = all.iter().rev().copied().chain([5, 5, 27]).collect();
        let got = gpu.encode_cdf53_screen_tiles(&asked).expect("screen tiles");
        assert_eq!(got.len(), asked.len());
        for (&idx, have) in asked.iter().zip(&got) {
            assert_eq!(
                have, &want[idx as usize],
                "seed {seed} tile {idx}: the screen encode against the CPU encoder"
            );
        }
        assert_eq!(
            gpu.read_screen_tiles(&asked).expect("read screen tiles"),
            asked
                .iter()
                .map(|&idx| cpu_tiles[idx as usize].clone())
                .collect::<Vec<_>>(),
            "seed {seed}: the tiles read back are the frame's, edges zero-padded"
        );
        let refs: Vec<&[u8]> = cpu_tiles.iter().map(|t| t.as_slice()).collect();
        assert_eq!(
            gpu.encode_cdf53_tiles(&refs).expect("pixel tiles"),
            want,
            "seed {seed}: the pixel path gives the same bytes"
        );
        assert!(
            want.iter().any(|e| e.passes.len() > 1),
            "premise: some tile has a pass above pass 0"
        );
        assert!(
            gpu.encode_cdf53_screen_tiles(&[cols * rows]).is_err(),
            "a tile off the grid is refused"
        );
    }
    // More than one chunk, so the second submit reuses the list and outputs.
    let many: Vec<u32> = (0..MAX_ESCALATION_PER_FRAME as u32 + 9)
        .map(|i| i % (cols * rows))
        .collect();
    let bytes = frame(2);
    let got = gpu.encode_cdf53_screen_tiles(&many).expect("two chunks");
    for (&idx, have) in many.iter().zip(&got) {
        let t = grid.extract_tile(&bytes, stride, idx % cols, idx / cols);
        assert_eq!(
            have,
            &Cdf53Encoded::of_tile(&t),
            "tile {idx} over two chunks"
        );
    }
    // The screen goes with the frame that made it.
    gpu.forget_damage();
    assert!(gpu.encode_cdf53_screen_tiles(&[0]).is_err());
    buffer.destroy(&gpu);
}

/// Round-trip cost of `encode_cdf53_tiles`, for the PR description. Prints
/// median and spread over 15 runs per size. `#[ignore]`d: a measurement, not
/// a gate. Run:
/// `gf-gpu-run cargo test -p ghostframe-lib --lib fallback_round_trip -- --ignored --nocapture`
#[test]
#[ignore]
fn fallback_round_trip_cost() {
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let tiles: Vec<Vec<u8>> = (0..8160u64).map(tile).collect();
    for (label, n) in [
        ("few (8 tiles)", 8usize),
        ("64 tiles", 64),
        ("512 tiles (one chunk)", 512),
        ("1080p full screen (2040 tiles)", 2040),
        ("4K full screen (8160 tiles)", 8160),
    ] {
        let refs: Vec<&[u8]> = tiles[..n].iter().map(|t| t.as_slice()).collect();
        let mut ms: Vec<f64> = (0..15)
            .map(|_| {
                let t0 = std::time::Instant::now();
                let out = gpu.encode_cdf53_tiles(&refs).unwrap();
                assert_eq!(out.len(), n);
                #[allow(
                    clippy::disallowed_methods,
                    reason = "deliberate wall-clock measurement of real GPU round-trip time; no tokio clock in this test"
                )]
                let e = t0.elapsed();
                e.as_secs_f64() * 1e3
            })
            .collect();
        ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "FALLBACK {label}: median {:.2} ms  min {:.2}  max {:.2}  ({:.1} us/tile)",
            ms[7],
            ms[0],
            ms[14],
            ms[7] * 1e3 / n as f64
        );
    }
}

/// The production tile ceiling must actually allocate on the host GPU: it sets
/// ~200 MB of host-visible buffers, and a failure here is a startup failure.
#[test]
fn the_production_tile_ceiling_allocates() {
    let p = GpuFrameProcessor::new(MAX_FRAME_TILES).expect(NEEDS_GPU);
    assert!(p.max_tiles >= 8160 * 2, "must hold two 4K screens");
}
