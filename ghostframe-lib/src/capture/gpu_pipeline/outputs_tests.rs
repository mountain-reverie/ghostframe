// SPDX-License-Identifier: AGPL-3.0-or-later
//! The view over a frame's GPU outputs (UF-1, UF-4): which analyses a
//! processor still honours, and how far the escalation coefficients reach.
//!
//! The first two tests need no GPU. The `dmabuf_real_` ones create a processor
//! and fail rather than skip without a Vulkan device; CI skips that prefix.

use super::*;

const NEEDS_GPU: &str =
    "GpuFrameProcessor::new failed: this test needs a Vulkan GPU and must not skip";

fn token(processor_id: u64, generation: u64) -> FrameToken {
    FrameToken {
        processor_id,
        generation,
        escalation_count: 0,
    }
}

/// An analysis is honoured by the processor that made it in the frame it was
/// made, and by nothing else: a different processor, a different generation,
/// or both, is stale.
#[test]
fn a_token_from_another_processor_or_generation_is_stale() {
    let issued = (7u64, 3u64);
    assert!(token_matches(issued, &token(7, 3)), "the issuing frame");
    assert!(!token_matches(issued, &token(7, 4)), "a later generation");
    assert!(
        !token_matches(issued, &token(7, 2)),
        "an earlier generation"
    );
    assert!(!token_matches(issued, &token(8, 3)), "another processor");
    assert!(
        !token_matches(issued, &token(3, 7)),
        "id and generation are not interchangeable"
    );
}

/// A slot the GPU did not dispatch holds a previous frame's coefficients, so
/// the view lends only the slots up to the dispatched count, and never more
/// than the buffer's 512.
#[test]
fn escalation_coefficients_stop_at_the_dispatched_count() {
    let n = crate::encoder::cdf53::CDF53_TOTAL_COEFFS;
    // Every slot holds its own index, so a slice from the wrong slot shows.
    let backing: Vec<i32> = (0..MAX_ESCALATION_PER_FRAME)
        .flat_map(|slot| std::iter::repeat_n(slot as i32, n))
        .collect();
    let view = |dispatched: u32| {
        FrameOutputs::from_backing(
            OutputBacking {
                escalation_coefficients: &backing,
                ..OutputBacking::default()
            },
            0,
            0,
            dispatched,
        )
    };

    let out = view(2);
    assert_eq!(out.escalation_dispatched(), 2);
    for slot in 0..2 {
        let c = out
            .escalation_coefficients_for(slot)
            .unwrap_or_else(|| panic!("slot {slot} was dispatched"));
        assert_eq!(c.len(), n);
        assert!(
            c.iter().all(|&v| v == slot as i32),
            "slot {slot}'s own data"
        );
    }
    for slot in [2, 3, 511, 512, 513, usize::MAX] {
        assert!(
            out.escalation_coefficients_for(slot).is_none(),
            "slot {slot} was not dispatched"
        );
    }

    // A count past what the buffer can hold is capped at the buffer.
    let out = view(u32::MAX);
    assert_eq!(out.escalation_dispatched(), MAX_ESCALATION_PER_FRAME);
    assert!(out.escalation_coefficients_for(511).is_some());
    assert!(out.escalation_coefficients_for(512).is_none());

    // Nothing dispatched, nothing lent.
    let out = view(0);
    assert_eq!(out.escalation_dispatched(), 0);
    assert!(out.escalation_coefficients_for(0).is_none());
}

fn flat(w: u32, h: u32, v: u8) -> Vec<u8> {
    vec![v; (w * h * 4) as usize]
}

/// A frame processed after an analysis was issued supersedes it: the buffers
/// the analysis described have been rewritten.
#[test]
fn dmabuf_real_outputs_of_a_superseded_frame_are_refused() {
    let mut p = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let px = flat(64, 64, 0x40);
    let first = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("first frame");
    assert!(p.outputs(&first).is_ok(), "the latest frame is honoured");
    let second = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("second frame");
    assert_eq!(p.outputs(&first).err(), Some(StaleAnalysis));
    assert!(p.outputs(&second).is_ok());
}

/// A frame that fails still invalidates the previous analysis: the failure may
/// come after `ensure_nv12_buffer` freed the buffer that analysis pointed into.
#[test]
fn dmabuf_real_outputs_after_a_failed_frame_are_refused() {
    let mut p = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let px = flat(64, 64, 0x40);
    let good = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("good frame");
    assert!(p.outputs(&good).is_ok());
    // Stride shorter than a row: refused before any buffer is touched.
    assert!(p.process_frame_from_pixels(&px, 64, 64, 128).is_err());
    assert_eq!(
        p.outputs(&good).err(),
        Some(StaleAnalysis),
        "a failed frame leaves the previous analysis stale"
    );
}

#[test]
fn dmabuf_real_outputs_of_another_processor_are_refused() {
    let mut a = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let b = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let analysis = a
        .process_frame_from_pixels(&flat(64, 64, 0x40), 64, 64, 256)
        .expect("frame");
    assert!(a.outputs(&analysis).is_ok());
    assert_eq!(b.outputs(&analysis).err(), Some(StaleAnalysis));
}

/// The token records what the frame dispatched, not what was merely staged
/// before it: no candidates, no escalation slots.
#[test]
fn dmabuf_real_outputs_report_the_escalation_candidates_the_gpu_dispatched() {
    let mut p = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let px = flat(64, 64, 0x40);
    p.set_escalation_candidates(&[0, 3]);
    let a = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("frame");
    let out = p.outputs(&a).unwrap();
    assert_eq!(out.escalation_dispatched(), 2);
    assert!(out.escalation_coefficients_for(1).is_some());
    assert!(out.escalation_coefficients_for(2).is_none());
    // The staged list is consumed by the frame; the next one has none.
    let a = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("frame");
    let out = p.outputs(&a).unwrap();
    assert_eq!(out.escalation_dispatched(), 0);
    assert!(out.escalation_coefficients_for(0).is_none());
}
