// SPDX-License-Identifier: MIT OR Apache-2.0
//! The export copy's start-up self-test fills a framebuffer. When that fails the
//! ring must not panic; it uses the blit. (The test shows "no panic", and that
//! the ring still builds without the kernel. A fill that is ignored rather than
//! checked would also end in the blit, since the unfilled framebuffer fails the
//! self-test's pixel check.) Skips on a device that never takes the kernel,
//! which includes the RX 480 this was written on.
//! In a binary of its own because the fault switch is process-wide. Needs a real
//! GPU, so not named in any CI workflow. Review 2026-11-25, NC-7.

use ghostframe_client_gpu::framebuffer::inject::FAIL_FILL;
use ghostframe_client_gpu::ring::ExportRing;
use ghostframe_client_gpu::wgpu_ctx::WgpuContext;
use std::sync::atomic::Ordering;

#[test]
fn a_failed_self_test_fill_means_no_compute_export_not_a_panic() {
    let ctx = WgpuContext::new().expect("wgpu context");

    // Premise: with the fill working, this device takes the compute copy.
    let ring = ExportRing::new(&ctx, 64, 64, 2, &[], false, &Default::default()).expect("ring");
    if !ring.uses_compute_copy() {
        eprintln!("skipped: this device exports with the blit only");
        return;
    }
    drop(ring);

    FAIL_FILL.store(true, Ordering::Relaxed);
    let ring = ExportRing::new(&ctx, 64, 64, 2, &[], false, &Default::default());
    FAIL_FILL.store(false, Ordering::Relaxed);

    let ring = ring.expect("a failed fill does not fail the ring");
    assert!(
        !ring.uses_compute_copy(),
        "the kernel was trusted although the check that vouches for it failed"
    );
}
