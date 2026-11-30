// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GpuBackend::finish_tile` reads the escalation coefficients through the
//! processor's `FrameOutputs` view (UF-4): a slot the GPU did not dispatch
//! this frame is never read, because its buffer still holds the previous
//! frame's coefficients.
//!
//! GPU tests: they fail rather than skip without a Vulkan device, and carry
//! the `gpu_backend_pre_encodes_` prefix CI skips by name.

use super::frame_backend::{EscalationSlot, FrameBackend, GpuBackend, TileRequest};
use crate::capture::gpu_pipeline::GpuFrameProcessor;
use crate::encoder::cdf53;
use crate::frame_damage::{Content, FrameDamage};
use crate::server::FrameSubmission;

const W: u32 = 128;
const H: u32 = 96;
const COLS: u32 = 4;
const ROWS: u32 = 3;

/// A frame whose every tile differs from every other and from the same tile in
/// another `seed`, so a coefficient read from the wrong slot or the wrong frame
/// cannot match by accident.
fn pixels(seed: u32) -> Vec<u8> {
    (0..W * H)
        .flat_map(|i| {
            let (x, y) = (i % W, i / W);
            [
                (x * 3 + y + seed * 41) as u8,
                (y * 5 + x / 2 + seed * 17) as u8,
                (((x ^ y) * 7) + seed * 29) as u8,
                255,
            ]
        })
        .collect()
}

fn submission(pixels: &[u8]) -> FrameSubmission {
    FrameSubmission {
        width: W,
        height: H,
        stride: W * 4,
        pixels: pixels.to_vec().into(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: Content::Pixels,
        damage: FrameDamage::Unknown,
        capture_done_ns: 0,
    }
}

fn stranded(tile_idx: u32) -> EscalationSlot {
    EscalationSlot {
        tile_idx,
        stranded: true,
        tile_is_cdf53: false,
    }
}

fn backend() -> GpuBackend {
    GpuBackend::new(
        GpuFrameProcessor::new(256).expect(
            "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip",
        ),
    )
}

/// The CPU transform of tile `idx` of `px`: what the GPU's escalation forward
/// must have produced for a slot dispatched for it.
fn expected(px: &[u8], idx: u32) -> (u16, Vec<(u8, Vec<u8>)>) {
    let grid = crate::tile::TileGrid::new(W, H);
    let tile = grid.extract_tile(px, W * 4, idx % COLS, idx / COLS);
    cdf53::encode_passes_sparse(&cdf53::forward(&tile))
}

/// Frame 1 dispatches three candidates, frame 2 two others: the two slots of
/// frame 2 carry frame 2's tiles, not frame 1's, and a read of the buffer as
/// frame 1 left it would hand back its third slot's data.
#[test]
fn gpu_backend_pre_encodes_the_escalation_slots_of_this_frame_only() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let (px1, px2) = (pixels(1), pixels(2));

    let f1 = submission(&px1);
    b.analyse(&f1, &[0, 1, 2], false).expect("analyse 1");
    let slots1 = [stranded(0), stranded(1), stranded(2)];
    let out1 = b.finish_tile(
        &f1,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &slots1,
            fallback: &[],
        },
    );
    assert_eq!(out1.cdf53_escalation.len(), 3);
    for (slot, idx) in [0u32, 1, 2].into_iter().enumerate() {
        let got = out1.cdf53_escalation[slot].as_ref().expect("dispatched");
        let (present, passes) = expected(&px1, idx);
        assert_eq!(
            (got.present_passes, &got.passes),
            (present, &passes),
            "frame 1 slot {slot}"
        );
    }

    let f2 = submission(&px2);
    b.analyse(&f2, &[5, 7], false).expect("analyse 2");
    let slots2 = [stranded(5), stranded(7)];
    let out2 = b.finish_tile(
        &f2,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &slots2,
            fallback: &[],
        },
    );
    assert_eq!(out2.cdf53_escalation.len(), 2);
    for (slot, idx) in [5u32, 7].into_iter().enumerate() {
        let got = out2.cdf53_escalation[slot].as_ref().expect("dispatched");
        let (present, passes) = expected(&px2, idx);
        assert_eq!(
            (got.present_passes, &got.passes),
            (present, &passes),
            "frame 2 slot {slot}"
        );
        // Not what the previous frame left in the same slot.
        assert_ne!(
            expected(&px1, [0u32, 1][slot]),
            (present, passes),
            "the two frames' tiles must differ for this test to tell them apart"
        );
    }
}

/// Asking for more escalation slots than the frame dispatched is a caller bug
/// (the slots are the candidates handed to `analyse`): loud in a debug build.
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "escalation slots asked for")]
fn gpu_backend_pre_encodes_only_what_was_dispatched_and_a_debug_build_says_so() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let f = submission(&pixels(3));
    b.analyse(&f, &[0, 1], false).expect("analyse");
    let slots = [stranded(0), stranded(1), stranded(2)];
    let _ = b.finish_tile(
        &f,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &slots,
            fallback: &[],
        },
    );
}
