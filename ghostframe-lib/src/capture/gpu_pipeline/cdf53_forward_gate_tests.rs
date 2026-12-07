// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server GPU's CDF 5/3 forward against the CPU oracle, `cdf53::forward`,
//! exactly. Two entry points: `forward_cdf53_tiles` (the escalation/fallback
//! dispatch) on adversarial tiles, and a full noise frame through
//! `process_frame_from_pixels` (the frame's own compact list, indirect
//! dispatch). Needs a Vulkan GPU; CI skips this module by name.

use super::cdf53_encode::fixture_tile;
use super::*;
use crate::encoder::cdf53;

const NEEDS_GPU: &str =
    "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip";

#[test]
fn adversarial_tiles_match_the_cpu_forward_exactly() {
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let tiles: Vec<Vec<u8>> = (0..8u32)
        .flat_map(|k| (0..4u64).map(move |s| fixture_tile(k, s)))
        .collect();
    let refs: Vec<&[u8]> = tiles.iter().map(|t| t.as_slice()).collect();
    let got = gpu.forward_cdf53_tiles(&refs).expect("forward_cdf53_tiles");
    let n = cdf53::CDF53_TOTAL_COEFFS;
    assert_eq!(got.len(), tiles.len() * n);
    let bad: Vec<usize> = (0..tiles.len())
        .filter(|&i| got[i * n..(i + 1) * n] != cdf53::forward(&tiles[i])[..])
        .collect();
    assert!(
        bad.is_empty(),
        "tiles differing from the CPU forward: {bad:?}"
    );
}

#[test]
fn a_full_noise_frame_matches_the_cpu_forward_on_every_listed_tile() {
    let (w, h) = (1920u32, 1088u32);
    let (cols, rows) = (w / 32, h / 32);
    let mut gpu = GpuFrameProcessor::new(cols * rows + 8).expect(NEEDS_GPU);
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    let px: Vec<u8> = (0..w * h)
        .flat_map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            [s as u8, (s >> 8) as u8, (s >> 16) as u8, 255]
        })
        .collect();
    let analysis = gpu
        .process_frame_from_pixels(&px, w, h, w * 4)
        .expect("process_frame_from_pixels");
    let out = gpu.outputs(&analysis).expect("the frame just processed");
    let list = out.cdf53_compact_list();
    let count = list.len();
    // Noise has far more than 16 colours per tile, so nearly every tile is
    // listed. The exact count is the classifier's business; the gate is
    // that every listed tile is exact, and that the list is not tiny.
    assert!(
        count >= (cols * rows) as usize * 9 / 10 && count <= (cols * rows) as usize,
        "compact list holds {count} of {} tiles",
        cols * rows
    );
    let mut bad = 0usize;
    for (slot, &t) in list.iter().enumerate() {
        let (tx, ty) = (t % cols, t / cols);
        let mut tile = vec![0u8; 4096];
        for r in 0..32u32 {
            let src = (((ty * 32 + r) * w + tx * 32) * 4) as usize;
            tile[(r * 128) as usize..(r * 128 + 128) as usize].copy_from_slice(&px[src..src + 128]);
        }
        let have = out
            .cdf53_coefficients_for(slot)
            .expect("a listed slot has coefficients");
        let want = cdf53::forward(&tile);
        if have.iter().zip(&want).any(|(&g, &c)| g as i16 != c) {
            bad += 1;
        }
    }
    assert_eq!(
        bad, 0,
        "{bad}/{count} listed tiles differ from the CPU forward"
    );
}
