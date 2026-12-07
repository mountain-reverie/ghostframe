// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server GPU's forward-only CDF 5/3 variant against the CPU oracle,
//! `cdf53::forward`, exactly: a full noise frame through
//! `process_frame_from_pixels` (the frame's own compact list, indirect
//! dispatch). Built only with `cdf53-diag`, whose forward stage keeps this
//! shader variant gated (the encode variants are held to the oracle by
//! `cdf53_encode_gate_tests`). Needs a Vulkan GPU; CI skips this module by name.

use super::cdf53_encode::Cdf53Encoder;
use super::*;
use crate::encoder::cdf53;

const NEEDS_GPU: &str =
    "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip";

#[test]
fn a_full_noise_frame_matches_the_cpu_forward_on_every_listed_tile() {
    let (w, h) = (1920u32, 1088u32);
    let (cols, rows) = (w / 32, h / 32);
    let mut gpu =
        GpuFrameProcessor::unchecked(cols * rows + 8, Cdf53Encoder::Workgroup).expect(NEEDS_GPU);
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
