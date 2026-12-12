// SPDX-License-Identifier: MIT OR Apache-2.0
//! Real-WGSL pipeline tests. Requires a GPU; NOT named in any CI workflow.

use ghostframe_client_gpu::{
    framebuffer::Framebuffer,
    pipelines::{palrle::PalRlePipeline, rgba::RgbaPipeline, solid::SolidPipeline},
    wgpu_ctx::WgpuContext,
};

fn px(fb_bytes: &[u8], fb_w: u32, x: u32, y: u32) -> [u8; 4] {
    let o = ((y * fb_w + x) * 4) as usize;
    [
        fb_bytes[o],
        fb_bytes[o + 1],
        fb_bytes[o + 2],
        fb_bytes[o + 3],
    ]
}

#[test]
fn solid_tile_fills_exactly_its_32x32_region_and_swizzles_bgra_to_rgba() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);

    let mut pipe = SolidPipeline::new(&ctx.device);
    pipe.set_canvas_size(&ctx.device, &ctx.queue, 64, 64);

    // Wire colour is BGRA: B=0x10 G=0x20 R=0x30 -> RGBA 0x30,0x20,0x10.
    pipe.draw(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(1u16, 1u16, [0x10, 0x20, 0x30, 0xFF])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let b = fb.debug_read(&ctx.device, &ctx.queue);
    // Inside tile (1,1): pixels 32..63 in both axes.
    assert_eq!(
        px(&b, 64, 32, 32),
        [0x30, 0x20, 0x10, 0xFF],
        "channel order wrong"
    );
    assert_eq!(
        px(&b, 64, 63, 63),
        [0x30, 0x20, 0x10, 0xFF],
        "tile does not reach its far corner"
    );
    // Just outside must be untouched -- catches an off-by-one in the quad.
    assert_eq!(px(&b, 64, 31, 32), [0, 0, 0, 0xFF], "bled left of the tile");
    assert_eq!(px(&b, 64, 32, 31), [0, 0, 0, 0xFF], "bled above the tile");
}

#[test]
fn solid_draw_preserves_previously_written_tiles() {
    // The render pass must LOAD, not CLEAR. A Clear here would wipe every
    // tile another codec wrote earlier in the same frame, which is the most
    // damaging mistake available in this pipeline.
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    fb.debug_fill_tile(&ctx.device, &ctx.queue, 0, 0, [0x99, 0x88, 0x77, 0xFF]);

    let mut pipe = SolidPipeline::new(&ctx.device);
    pipe.set_canvas_size(&ctx.device, &ctx.queue, 64, 64);
    pipe.draw(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(1u16, 1u16, [0x10, 0x20, 0x30, 0xFF])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let b = fb.debug_read(&ctx.device, &ctx.queue);
    assert_eq!(
        px(&b, 64, 5, 5),
        [0x99, 0x88, 0x77, 0xFF],
        "solid draw cleared the framebuffer instead of loading it"
    );
    assert_eq!(
        px(&b, 64, 40, 40),
        [0x30, 0x20, 0x10, 0xFF],
        "new tile missing"
    );
}

#[test]
fn multiple_solid_tiles_draw_in_one_pass() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = SolidPipeline::new(&ctx.device);
    pipe.set_canvas_size(&ctx.device, &ctx.queue, 64, 64);
    pipe.draw(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[
            (0u16, 0u16, [0x01, 0x02, 0x03, 0xFF]),
            (1u16, 1u16, [0x04, 0x05, 0x06, 0xFF]),
        ],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    let b = fb.debug_read(&ctx.device, &ctx.queue);
    assert_eq!(px(&b, 64, 10, 10), [0x03, 0x02, 0x01, 0xFF]);
    assert_eq!(px(&b, 64, 40, 40), [0x06, 0x05, 0x04, 0xFF]);
}

#[test]
fn empty_solid_draw_is_a_no_op() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0x11, 0x22, 0x33, 0xFF]);
    let mut pipe = SolidPipeline::new(&ctx.device);
    pipe.set_canvas_size(&ctx.device, &ctx.queue, 64, 64);
    pipe.draw(&ctx.device, &ctx.queue, &fb, &[]);
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    let b = fb.debug_read(&ctx.device, &ctx.queue);
    assert_eq!(px(&b, 64, 5, 5), [0x11, 0x22, 0x33, 0xFF]);
}

#[test]
fn palrle_decodes_low_nibble_first_against_the_palette() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);

    let mut pipe = PalRlePipeline::new(&ctx.device);

    // Palette 3: slot 0 blue-ish, slot 1 red-ish. Colours are BGRA.
    let mut palette = [[0u8; 4]; 16];
    palette[0] = [0xC0, 0x10, 0x20, 0xFF]; // B=C0 G=10 R=20
    palette[1] = [0x20, 0x10, 0xC0, 0xFF]; // B=20 G=10 R=C0
    pipe.upload_palette(&ctx.queue, 3, &palette);

    // 512 bytes, two 4-bit indices per byte, LOW NIBBLE FIRST.
    // 0x10 => pixel 0 -> slot 0, pixel 1 -> slot 1.
    let indices = vec![0x10u8; 512];
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 3u8, 2u8, indices)],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let b = fb.debug_read(&ctx.device, &ctx.queue);
    // Pixel 0 -> slot 0 -> RGBA 0x20,0x10,0xC0
    assert_eq!(
        px(&b, 64, 0, 0),
        [0x20, 0x10, 0xC0, 0xFF],
        "pixel 0 wrong (nibble order or swizzle)"
    );
    // Pixel 1 -> slot 1 -> RGBA 0xC0,0x10,0x20
    assert_eq!(
        px(&b, 64, 1, 0),
        [0xC0, 0x10, 0x20, 0xFF],
        "pixel 1 wrong (nibble order)"
    );
}

#[test]
fn palrle_covers_the_whole_tile_including_the_far_corner() {
    // The 2x2 workgroup arrangement means a wg.y/wg.z mix-up still paints
    // the top-left quadrant correctly. Check the far corner, which only
    // the (1,1) sub-workgroup reaches.
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    let mut palette = [[0u8; 4]; 16];
    palette[0] = [0x11, 0x22, 0x33, 0xFF];
    pipe.upload_palette(&ctx.queue, 0, &palette);
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 0u8, 1u8, vec![0x00u8; 512])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let b = fb.debug_read(&ctx.device, &ctx.queue);
    for (x, y) in [(0u32, 0u32), (31, 0), (0, 31), (31, 31), (16, 16)] {
        assert_eq!(
            px(&b, 64, x, y),
            [0x33, 0x22, 0x11, 0xFF],
            "tile pixel ({x},{y}) not written"
        );
    }
    // Outside the tile stays untouched.
    assert_eq!(px(&b, 64, 32, 0), [0, 0, 0, 0xFF]);
}

#[test]
fn palrle_writes_the_correct_tile_offset() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let mut fb = Framebuffer::new(&ctx.device, 64, 64);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    let mut palette = [[0u8; 4]; 16];
    palette[0] = [0x44, 0x55, 0x66, 0xFF];
    pipe.upload_palette(&ctx.queue, 0, &palette);
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(1u16, 1u16, 0u8, 1u8, vec![0x00u8; 512])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let b = fb.debug_read(&ctx.device, &ctx.queue);
    assert_eq!(
        px(&b, 64, 32, 32),
        [0x66, 0x55, 0x44, 0xFF],
        "tile (1,1) not at pixel (32,32)"
    );
    assert_eq!(
        px(&b, 64, 0, 0),
        [0, 0, 0, 0xFF],
        "wrote to tile (0,0) instead"
    );
}

#[test]
fn palrle_reports_an_out_of_range_index() {
    // The shader stores code 5 (ERR_INDEX_OOB, matching
    // DecodeErrorCode::IndexOob) when an index is >= count. If this is not
    // surfaced, corrupt palette data decodes to arbitrary colours silently.
    let ctx = WgpuContext::new().expect("wgpu context");
    let fb = Framebuffer::new(&ctx.device, 64, 64);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    let mut palette = [[0u8; 4]; 16];
    palette[0] = [0x11, 0x22, 0x33, 0xFF];
    pipe.upload_palette(&ctx.queue, 0, &palette);

    // count = 1, but every index is 7 -> out of range.
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 0u8, 1u8, vec![0x77u8; 512])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");

    let errors = pipe.take_errors(&ctx.device, &ctx.queue).expect("gpu ok");
    assert_eq!(
        errors,
        vec![(0u32, 5u32)],
        "expected ERR_INDEX_OOB for tile 0, got {errors:?}"
    );
}

#[test]
fn palrle_errors_do_not_leak_between_decodes() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let fb = Framebuffer::new(&ctx.device, 64, 64);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    let mut palette = [[0u8; 4]; 16];
    palette[0] = [0x11, 0x22, 0x33, 0xFF];
    pipe.upload_palette(&ctx.queue, 0, &palette);

    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 0u8, 1u8, vec![0x77u8; 512])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    assert!(
        !pipe
            .take_errors(&ctx.device, &ctx.queue)
            .expect("gpu ok")
            .is_empty()
    );

    // A clean decode must not still report the previous failure.
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 0u8, 1u8, vec![0x00u8; 512])],
    );
    ctx.device
        .poll(wgpu::PollType::wait_indefinitely())
        .expect("poll");
    assert!(
        pipe.take_errors(&ctx.device, &ctx.queue)
            .expect("gpu ok")
            .is_empty(),
        "stale error leaked"
    );
}

/// Device loss while reading back errors must surface as `Err`, not panic
/// the render thread.
#[test]
fn palrle_take_errors_after_device_loss_is_an_error_not_a_panic() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let fb = Framebuffer::new(&ctx.device, 64, 64);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    pipe.decode(
        &ctx.device,
        &ctx.queue,
        &fb,
        &[(0u16, 0u16, 0u8, 1u8, vec![0x00u8; 512])],
    );
    ctx.device.destroy();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pipe.take_errors(&ctx.device, &ctx.queue)
    }));
    match r {
        Ok(res) => assert!(res.is_err(), "expected Err, got {res:?}"),
        Err(_) => panic!("take_errors panicked on a destroyed device"),
    }
}

// --- batches longer than one dispatch may carry ------------------------------
//
// A tile pipeline dispatches one workgroup column per tile, and a dimension
// holds at most 65535 (and an RGBA batch's pixel buffer has a size limit of its
// own): an 8192x8192 repaint is 65536 tiles. The pipelines split such a batch
// into chunks with buffers of their own. The tests force a small chunk, so a
// 16-tile batch takes four, and compare with the same batch in one dispatch.

/// 4x4 tiles, tile `i` painted with a colour of its own.
fn tile_colour(i: usize) -> [u8; 4] {
    [
        (i * 15 + 10) as u8,
        (i * 7 + 3) as u8,
        (255 - i * 11) as u8,
        0xFF,
    ]
}

fn rgba_frame(ctx: &WgpuContext, max_tiles: Option<usize>) -> Vec<u8> {
    let mut fb = Framebuffer::new(&ctx.device, 128, 128);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = RgbaPipeline::new(&ctx.device);
    pipe.set_max_tiles_per_dispatch(max_tiles);
    let pixels: Vec<Vec<u8>> = (0..16).map(|i| tile_colour(i).repeat(32 * 32)).collect();
    let tiles: Vec<(u32, u32, &[u8])> = (0..16)
        .map(|i| ((i % 4) as u32, (i / 4) as u32, &pixels[i][..]))
        .collect();
    pipe.draw(&ctx.device, &ctx.queue, &fb, &tiles);
    ctx.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    fb.debug_read(&ctx.device, &ctx.queue)
}

#[test]
fn an_rgba_batch_split_into_chunks_draws_what_one_dispatch_draws() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let whole = rgba_frame(&ctx, None);
    // The premise: the batch painted something, and each tile its own colour.
    let centre =
        |b: &[u8], i: usize| px(b, 128, (i % 4) as u32 * 32 + 16, (i / 4) as u32 * 32 + 16);
    let colours: std::collections::HashSet<_> = (0..16).map(|i| centre(&whole, i)).collect();
    assert_eq!(
        colours.len(),
        16,
        "the unsplit draw did not paint 16 distinct tiles"
    );
    assert!(!colours.contains(&[0, 0, 0, 0xFF]), "a tile stayed black");

    // 16 tiles in chunks of 5: 5, 5, 5, 1.
    let split = rgba_frame(&ctx, Some(5));
    assert_eq!(split, whole, "a split batch drew something else");
}

fn palrle_frame(ctx: &WgpuContext, max_tiles: Option<usize>) -> (Vec<u8>, Vec<(u32, u32)>) {
    let mut fb = Framebuffer::new(&ctx.device, 128, 128);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = PalRlePipeline::new(&ctx.device);
    pipe.set_max_tiles_per_dispatch(max_tiles);
    for i in 0..16usize {
        let mut palette = [[0u8; 4]; 16];
        palette[0] = tile_colour(i);
        pipe.upload_palette(&ctx.queue, i as u8, &palette);
    }
    // Tile 11 names palette entry 7 of a one-entry palette: an error, which
    // the readback must report at the batch's index 11, not at its chunk's.
    let tiles: Vec<(u16, u16, u8, u8, Vec<u8>)> = (0..16usize)
        .map(|i| {
            let fill = if i == 11 { 0x77 } else { 0x00 };
            (
                (i % 4) as u16,
                (i / 4) as u16,
                i as u8,
                1u8,
                vec![fill; 512],
            )
        })
        .collect();
    pipe.decode(&ctx.device, &ctx.queue, &fb, &tiles);
    ctx.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    let errors = pipe.take_errors(&ctx.device, &ctx.queue).expect("gpu ok");
    (fb.debug_read(&ctx.device, &ctx.queue), errors)
}

#[test]
fn a_palrle_batch_split_into_chunks_draws_and_reports_what_one_dispatch_does() {
    let ctx = WgpuContext::new().expect("wgpu context");
    let (whole, whole_errors) = palrle_frame(&ctx, None);
    assert_eq!(
        whole_errors,
        vec![(11, 5)],
        "premise: the bad tile is reported"
    );
    let colours: std::collections::HashSet<_> = (0..16usize)
        .filter(|&i| i != 11)
        .map(|i| {
            px(
                &whole,
                128,
                (i % 4) as u32 * 32 + 16,
                (i / 4) as u32 * 32 + 16,
            )
        })
        .collect();
    assert_eq!(
        colours.len(),
        15,
        "the unsplit draw did not paint 15 distinct tiles"
    );

    let (split, split_errors) = palrle_frame(&ctx, Some(5));
    assert_eq!(split, whole, "a split batch drew something else");
    assert_eq!(
        split_errors, whole_errors,
        "an error in a later chunk must keep its place in the batch"
    );
}

// --- an 8K frame -------------------------------------------------------------
//
// 7680x4320 is 240 x 135 = 32400 tiles, the web client's upper bound. One batch
// of every tile is a 132.7 MB pixel buffer (just under a 128 MiB binding's 32768
// tiles); forced into chunks of 10000 it is 4 chunks, the last of 2400 tiles.
// Every tile gets a colour of its own, so a tile the dispatch skipped, drew
// twice, or put in another tile's place shows.

const W8K: u32 = 7680;
const H8K: u32 = 4320;
const COLS8K: usize = 240;
const ROWS8K: usize = 135;

fn index_colour(i: usize) -> [u8; 4] {
    [i as u8, (i >> 8) as u8, 0x55, 0xFF]
}

fn rgba_8k_frame(ctx: &WgpuContext, max_tiles: Option<usize>) -> Vec<u8> {
    let mut fb = Framebuffer::new(&ctx.device, W8K, H8K);
    fb.debug_fill(&ctx.device, &ctx.queue, [0, 0, 0, 0xFF]);
    let mut pipe = RgbaPipeline::new(&ctx.device);
    pipe.set_max_tiles_per_dispatch(max_tiles);
    let pixels: Vec<Vec<u8>> = (0..COLS8K * ROWS8K)
        .map(|i| index_colour(i).repeat(32 * 32))
        .collect();
    let tiles: Vec<(u32, u32, &[u8])> = pixels
        .iter()
        .enumerate()
        .map(|(i, p)| ((i % COLS8K) as u32, (i / COLS8K) as u32, &p[..]))
        .collect();
    pipe.draw(&ctx.device, &ctx.queue, &fb, &tiles);
    ctx.poll(wgpu::PollType::wait_indefinitely()).expect("poll");
    fb.debug_read(&ctx.device, &ctx.queue)
}

fn assert_every_8k_tile_drawn(frame: &[u8], what: &str) {
    for i in 0..COLS8K * ROWS8K {
        let (tx, ty) = ((i % COLS8K) as u32, (i / COLS8K) as u32);
        // The tile's four corners and centre: a tile drawn in part is caught.
        for (dx, dy) in [(0, 0), (31, 0), (0, 31), (31, 31), (16, 16)] {
            assert_eq!(
                px(frame, W8K, tx * 32 + dx, ty * 32 + dy),
                index_colour(i),
                "{what}: tile {i} ({tx},{ty}) at +({dx},{dy})"
            );
        }
    }
}

#[test]
fn an_8k_rgba_repaint_draws_every_tile_in_one_dispatch_and_in_chunks() {
    let ctx = WgpuContext::new().expect("wgpu context");
    assert_every_8k_tile_drawn(&rgba_8k_frame(&ctx, None), "default chunking");
    // Four chunks of 10000: the last holds tiles 30000..32400, the frame's tail.
    assert_every_8k_tile_drawn(&rgba_8k_frame(&ctx, Some(10_000)), "chunks of 10000");
}
