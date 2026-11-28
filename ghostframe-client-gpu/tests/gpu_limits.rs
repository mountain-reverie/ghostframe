// SPDX-License-Identifier: MIT OR Apache-2.0
//! Frame sizes above the portable 2048 texture limit. Needs a real GPU, so not
//! named in any CI workflow (same rule as the other `gpu_*.rs` files).
//!
//! The device used to be opened with `Limits::downlevel_defaults()`, whose
//! `max_texture_dimension_2d` is 2048. Any remote picture wider or taller than
//! that (2560x1440, 4K) then failed texture validation, and wgpu's default
//! uncaptured-error handler turned that into a panic on the render thread.
//! Review 2026-11-25, NC-2.

use ghostframe_client_core::Event;
use ghostframe_client_gpu::renderer::Renderer;
use ghostframe_client_gpu::wgpu_ctx::WgpuContext;
use ghostframe_protocol::tile::TILE_SIZE;

fn solid_tile(rgba: [u8; 4]) -> Vec<u8> {
    rgba.iter()
        .copied()
        .cycle()
        .take((TILE_SIZE * TILE_SIZE * 4) as usize)
        .collect()
}

/// Build a renderer at `w x h`, paint the bottom-right tile (beyond 2048 on
/// both axes) and publish it. The pixel read back proves the framebuffer
/// really is that large, not clamped.
fn builds_paints_and_publishes(w: u32, h: u32) {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut r = Renderer::new(&ctx, w, h, 3, &[], false, false)
        .unwrap_or_else(|e| panic!("{w}x{h} renderer must build: {e}"));

    let (tx, ty) = ((w - 1) / TILE_SIZE, (h - 1) / TILE_SIZE);
    let red = [0xFF, 0x00, 0x00, 0xFF];
    r.apply_event(
        &ctx,
        Event::TileReady {
            tile_x: tx as u8,
            tile_y: ty as u8,
            rgba: solid_tile(red),
            frame_seq: 0,
        },
    )
    .expect("gpu ok");

    let published = r
        .flush_and_publish(&ctx)
        .unwrap_or_else(|e| panic!("{w}x{h} flush_and_publish: {e}"));
    assert!(published.is_some(), "{w}x{h}: a free export buffer exists");

    let fb = r.debug_read_framebuffer(&ctx);
    assert_eq!(fb.len(), (w * h * 4) as usize, "{w}x{h} framebuffer size");
    let (x, y) = (tx * TILE_SIZE, ty * TILE_SIZE);
    let i = ((y * w + x) * 4) as usize;
    assert_eq!(
        &fb[i..i + 4],
        &red,
        "{w}x{h}: the tile at ({tx},{ty}) was painted"
    );
}

#[test]
fn a_2560x1440_renderer_builds_paints_and_publishes() {
    builds_paints_and_publishes(2560, 1440);
}

#[test]
fn a_3840x2160_renderer_builds_paints_and_publishes() {
    builds_paints_and_publishes(3840, 2160);
}

#[test]
fn device_limit_is_at_least_4096_on_this_adapter() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let adapter = ctx.adapter.limits().max_texture_dimension_2d;
    if adapter < 4096 {
        eprintln!("skipped: the adapter reports max_texture_dimension_2d = {adapter}");
        return;
    }
    // The device must ask for what the adapter has, not the portable 2048.
    assert_eq!(ctx.device.limits().max_texture_dimension_2d, adapter);
}

/// A size the wire allows but the device cannot hold is an error, never a
/// panic. Needs an adapter whose limit is below the wire bound; on a larger
/// one `frame_fits`' unit sweep is the coverage.
#[test]
fn a_frame_beyond_the_device_is_frame_too_large_not_a_panic() {
    use ghostframe_client_core::MAX_FRAME_DIMENSION;
    use ghostframe_client_gpu::GpuError;

    let ctx = WgpuContext::new().expect("wgpu context");
    let max = ctx.max_frame_dimension();
    assert_eq!(
        max,
        MAX_FRAME_DIMENSION.min(ctx.device.limits().max_texture_dimension_2d)
    );
    if max >= MAX_FRAME_DIMENSION {
        eprintln!("skipped: the adapter holds the whole wire range ({max})");
        return;
    }
    match Renderer::new(&ctx, max + 1, 64, 3, &[], false, false) {
        Err(GpuError::FrameTooLarge {
            width,
            height,
            max: m,
        }) => assert_eq!((width, height, m), (max + 1, 64, max)),
        Err(e) => panic!("wrong error: {e}"),
        Ok(_) => panic!("{} wide must be refused", max + 1),
    }
}

/// The refusal paths on any adapter: a device opened with a 4096 texture limit
/// (as a small GPU would report) refuses a 4097-wide frame at creation and
/// mid-session with `FrameTooLarge`, and keeps working at the old size.
#[test]
fn a_device_below_the_wire_bound_refuses_with_frame_too_large_at_build_and_mid_session() {
    use ghostframe_client_gpu::GpuError;

    let ctx = WgpuContext::new_with_texture_limit(4096).expect("wgpu context");
    assert_eq!(ctx.device.limits().max_texture_dimension_2d, 4096);
    assert_eq!(ctx.max_frame_dimension(), 4096);

    // 4096 itself still builds; one more is refused, on either axis.
    drop(Renderer::new(&ctx, 4096, 64, 3, &[], false, false).expect("4096 fits"));
    for (w, h) in [(4097, 64), (64, 4097), (8192, 8192)] {
        match Renderer::new(&ctx, w, h, 3, &[], false, false) {
            Err(GpuError::FrameTooLarge { width, height, max }) => {
                assert_eq!((width, height, max), (w, h, 4096));
            }
            Err(e) => panic!("{w}x{h}: wrong error {e}"),
            Ok(_) => panic!("{w}x{h} must be refused"),
        }
    }

    // Mid-session: the error comes back, and the renderer still works at the
    // size it had.
    let mut r = Renderer::new(&ctx, 1920, 1080, 3, &[], false, false).expect("renderer");
    let err = r
        .apply_event(
            &ctx,
            Event::FrameDimensions {
                width: 5000,
                height: 1080,
            },
        )
        .expect_err("5000 wide exceeds the device");
    assert!(
        matches!(
            err,
            GpuError::FrameTooLarge {
                width: 5000,
                height: 1080,
                max: 4096
            }
        ),
        "{err}"
    );
    let blue = [0x00, 0x00, 0xFF, 0xFF];
    r.apply_event(
        &ctx,
        Event::TileReady {
            tile_x: 0,
            tile_y: 0,
            rgba: solid_tile(blue),
            frame_seq: 0,
        },
    )
    .expect("gpu ok");
    r.flush_and_publish(&ctx).expect("still renders");
    let fb = r.debug_read_framebuffer(&ctx);
    assert_eq!(fb.len(), 1920 * 1080 * 4, "the old size is kept");
    assert_eq!(&fb[0..4], &blue);
}
