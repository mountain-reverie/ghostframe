// SPDX-License-Identifier: MIT OR Apache-2.0
//! What the GPU context does with errors, and the export-path limits that used
//! to end in a wgpu validation panic. A lost device cannot be provoked here
//! (`Device::destroy` neither fails a later poll nor a later submit on this
//! stack), so that path is covered by `wgpu_ctx::tests` (a poll that panics, as
//! wgpu's does for a lost device, is `DeviceLost`) and by the render thread's
//! `a_lost_device_ends_the_render_thread_with_a_gpu_failure`.
//!
//! Needs a real GPU, so not named in any CI workflow (same rule as the other
//! `gpu_*.rs` files). Review 2026-11-25, NC-2 steps 4-6 and the NC-C extras.

use ghostframe_client_gpu::framebuffer::Framebuffer;
use ghostframe_client_gpu::ring::{CopyPath, ExportRing};
use ghostframe_client_gpu::wgpu_ctx::WgpuContext;

/// wgpu's default uncaptured-error handler panics. Ours records.
#[test]
fn a_validation_error_is_recorded_not_a_panic() {
    let ctx = WgpuContext::new().expect("wgpu context");
    assert_eq!(
        ctx.health().uncaptured_count(),
        0,
        "premise: a clean device"
    );

    let too_wide = ctx.device.limits().max_texture_dimension_2d + 1;
    let _texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("too-wide"),
        size: wgpu::Extent3d {
            width: too_wide,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let _ = ctx.device.poll(wgpu::PollType::Poll);

    assert!(
        ctx.health().uncaptured_count() >= 1,
        "the validation error never reached the handler"
    );
    let first = ctx.health().first_uncaptured().expect("a message");
    assert!(!first.is_empty());
    // A validation error does not lose the device.
    assert_eq!(ctx.lost(), None);
}

/// 8192x8192 is 65536 tiles, one more than a compute dispatch dimension holds.
/// The kernel is not launched for it: the blit copies, and wgpu is not asked to
/// validate a dispatch it would reject.
#[test]
fn a_tile_list_too_long_for_one_dispatch_is_blitted() {
    let ctx = WgpuContext::new().expect("wgpu context");
    if ctx.device.limits().max_texture_dimension_2d < 8192 {
        eprintln!("skipped: the device holds no 8192x8192 texture");
        return;
    }
    let (w, h) = (8192, 8192);
    let fb = Framebuffer::new(&ctx.device, w, h);
    let mut ring = ExportRing::new(&ctx, w, h, 1, &[], false, &Default::default()).expect("ring");
    if !ring.uses_compute_copy() {
        eprintln!("skipped: this device exports with the blit only");
        return;
    }
    ring.force_compute_export();
    ring.mark_dirty_all();
    let errors_before = ctx.health().uncaptured_count();

    let frame = ring.publish(&ctx, &fb).expect("publish").expect("a buffer");
    assert_eq!(frame.width, w);
    assert_eq!(ctx.health().uncaptured_count(), errors_before);
    assert_eq!(ring.last_copy_path(), Some(CopyPath::Blit));
}

/// Companion to the test above: the same device, a list that does fit, takes
/// the kernel when forced. Without it the blit assertion above could be true
/// for every size.
#[test]
fn a_tile_list_that_fits_still_takes_the_kernel_when_forced() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let fb = Framebuffer::new(&ctx.device, 256, 256);
    let mut ring =
        ExportRing::new(&ctx, 256, 256, 1, &[], false, &Default::default()).expect("ring");
    if !ring.uses_compute_copy() {
        eprintln!("skipped: this device exports with the blit only");
        return;
    }
    ring.force_compute_export();
    ring.mark_dirty_all();
    ring.publish(&ctx, &fb).expect("publish").expect("a buffer");
    assert_eq!(ring.last_copy_path(), Some(CopyPath::Kernel));
}

/// An export image that outlives the context it was made from must still be
/// able to free its memory: it keeps the wgpu device alive. `ash::Device` owns
/// nothing, so only that reference stands between `vkDestroyImage` and a
/// destroyed `VkDevice`. The device holds the lost callback until it is
/// dropped, so a guard moved into the callback tells when the device is gone.
#[cfg(feature = "vulkan")]
#[test]
fn an_export_image_keeps_its_device_alive() {
    use ghostframe_client_gpu::export::ExportedImage;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SetOnDrop(Arc<AtomicBool>);
    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let ctx = WgpuContext::new().expect("wgpu context");
    let gone = Arc::new(AtomicBool::new(false));
    {
        let guard = SetOnDrop(Arc::clone(&gone));
        ctx.device.set_device_lost_callback(move |_reason, _msg| {
            let _ = &guard;
        });
    }
    let image = ExportedImage::new(&ctx, 64, 64, &[], false).expect("export image");

    drop(ctx);
    assert!(
        !gone.load(Ordering::SeqCst),
        "the device was destroyed while an export image still needed it"
    );
    drop(image);
    assert!(
        gone.load(Ordering::SeqCst),
        "premise: dropping the last holder drops the device and its callback"
    );
}
