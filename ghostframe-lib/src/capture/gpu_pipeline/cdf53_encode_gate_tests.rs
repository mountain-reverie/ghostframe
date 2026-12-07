// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server GPU's CDF 5/3 encode against the CPU oracle
//! (`cdf53::encode_passes_sparse` of `cdf53::forward`), byte for byte, through
//! the fallback entry point `encode_cdf53_tiles_with`, for each variant. Also
//! the start-up self-test's wiring. Needs a Vulkan GPU; CI skips this module
//! by name.

use super::cdf53_encode::{Cdf53Encoder, self_test_tiles};
use super::*;
use crate::config::Cdf53RleChoice;

const NEEDS_GPU: &str =
    "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip";

/// Encode `tiles` with `encoder` and compare each with the CPU encoder; the
/// message names every tile that differs.
fn assert_matches_the_cpu(gpu: &mut GpuFrameProcessor, encoder: Cdf53Encoder, tiles: &[Vec<u8>]) {
    let refs: Vec<&[u8]> = tiles.iter().map(Vec::as_slice).collect();
    let got = gpu
        .encode_cdf53_tiles_with(encoder, &refs)
        .expect("encode_cdf53_tiles_with");
    assert_eq!(got.len(), tiles.len());
    let bad: Vec<usize> = (0..tiles.len())
        .filter(|&i| got[i] != Cdf53Encoded::of_tile(&tiles[i]))
        .collect();
    assert!(
        bad.is_empty(),
        "{encoder:?}: tiles differing from the CPU encoder: {bad:?}"
    );
}

#[test]
fn the_workgroup_variant_matches_the_cpu_encoder() {
    let mut gpu = GpuFrameProcessor::unchecked(256, Cdf53Encoder::Workgroup).expect(NEEDS_GPU);
    assert_matches_the_cpu(&mut gpu, Cdf53Encoder::Workgroup, &self_test_tiles());
}

#[test]
fn the_subgroup_variant_matches_the_cpu_encoder() {
    let mut gpu = GpuFrameProcessor::unchecked(256, Cdf53Encoder::Subgroup).expect(NEEDS_GPU);
    if gpu.cdf53_encode_sg.is_none() {
        // Setup downgrades a failed subgroup build to a warning, so a gate that
        // printed a note and returned would pass silently: only a device that
        // genuinely cannot run the variant is excused.
        assert!(
            gpu.cdf53_subgroup_plan.is_none(),
            "the device could run the subgroup variant ({:?}) but its pipeline did not build",
            gpu.cdf53_subgroup_plan
        );
        eprintln!("NOTE: this device has no subgroup CDF 5/3 encode");
        return;
    }
    assert_matches_the_cpu(&mut gpu, Cdf53Encoder::Subgroup, &self_test_tiles());
}

#[test]
fn a_batch_over_one_chunk_matches() {
    // 513 tiles: two chunks (the second holds one tile). The fixtures repeated,
    // then noise with a seed per tile.
    let base = self_test_tiles();
    let tiles: Vec<Vec<u8>> = (0..MAX_ESCALATION_PER_FRAME + 1)
        .map(|i| {
            if i < 4 * base.len() {
                base[i % base.len()].clone()
            } else {
                cdf53_encode::fixture_tile(6, i as u64)
            }
        })
        .collect();
    assert_eq!(tiles.len(), 513);
    let mut gpu = GpuFrameProcessor::unchecked(256, Cdf53Encoder::Workgroup).expect(NEEDS_GPU);
    assert_matches_the_cpu(&mut gpu, Cdf53Encoder::Workgroup, &tiles);
    if gpu.cdf53_encode_sg.is_some() {
        assert_matches_the_cpu(&mut gpu, Cdf53Encoder::Subgroup, &tiles);
    }
}

#[test]
fn the_self_test_passes_on_this_device() {
    let gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    // The subgroup variant wins exactly when it was built.
    assert_eq!(
        gpu.cdf53_encoder,
        if gpu.cdf53_encode_sg.is_some() {
            Cdf53Encoder::Subgroup
        } else {
            Cdf53Encoder::Workgroup
        }
    );
    // A device whose plan says it can run the subgroup variant must have built it.
    assert!(gpu.cdf53_subgroup_plan.is_none() || gpu.cdf53_encode_sg.is_some());
    // `wg` goes through the self-test and the knob's plumbing, and builds no
    // subgroup pipeline at all.
    let wg = GpuFrameProcessor::with_cdf53_rle(256, Cdf53RleChoice::Workgroup).expect(NEEDS_GPU);
    assert_eq!(wg.cdf53_encoder, Cdf53Encoder::Workgroup);
    assert!(wg.cdf53_encode_sg.is_none());
}

/// Encoders listed in `FAIL_SELF_TEST` fail their self-test on purpose; the
/// list is per thread, and the construction runs the self-test on this one.
struct FailSelfTest;

impl FailSelfTest {
    fn of(encoders: &[Cdf53Encoder]) -> Self {
        FAIL_SELF_TEST.with(|f| *f.borrow_mut() = encoders.to_vec());
        Self
    }
}

impl Drop for FailSelfTest {
    fn drop(&mut self) {
        FAIL_SELF_TEST.with(|f| f.borrow_mut().clear());
    }
}

#[test]
fn a_failed_subgroup_self_test_falls_back_to_the_workgroup_variant() {
    let probe = GpuFrameProcessor::unchecked(256, Cdf53Encoder::Workgroup).expect(NEEDS_GPU);
    if probe.cdf53_encode_sg.is_none() {
        eprintln!("NOTE: this device has no subgroup CDF 5/3 encode; the fallback is untested");
        return;
    }
    drop(probe);
    let _fail = FailSelfTest::of(&[Cdf53Encoder::Subgroup]);
    let gpu = GpuFrameProcessor::with_cdf53_rle(256, Cdf53RleChoice::Auto)
        .expect("the workgroup variant passes");
    assert_eq!(gpu.cdf53_encoder, Cdf53Encoder::Workgroup);
}

#[test]
fn when_no_variant_passes_the_construction_refuses_and_says_why() {
    let _fail = FailSelfTest::of(&[Cdf53Encoder::Subgroup, Cdf53Encoder::Workgroup]);
    let err = match GpuFrameProcessor::with_cdf53_rle(256, Cdf53RleChoice::Auto) {
        Err(e) => e,
        Ok(_) => panic!("a processor that passed no self-test was handed out"),
    };
    let GpuError::Cdf53Encode(msg) = &err else {
        panic!("expected Cdf53Encode, got {err:?} (no GPU? this test needs one)");
    };
    assert!(msg.contains("refusing to start"), "{msg}");
    assert!(
        msg.contains("Workgroup") || msg.contains("workgroup"),
        "{msg}"
    );
    assert!(msg.contains("injected"), "{msg}");
}

#[test]
fn more_tiles_than_the_ceiling_is_refused_before_anything_is_allocated() {
    let err = match GpuFrameProcessor::with_cdf53_rle(MAX_FRAME_TILES + 1, Cdf53RleChoice::Auto) {
        Err(e) => e,
        Ok(_) => panic!("max_tiles above MAX_FRAME_TILES was accepted"),
    };
    assert!(matches!(err, GpuError::Geometry(_)), "{err:?}");
}
