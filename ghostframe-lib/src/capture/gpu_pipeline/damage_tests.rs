// SPDX-License-Identifier: AGPL-3.0-or-later
//! Damage-driven encoding, library side: a frame told which tile rows
//! changed uploads and compares only those rows, and must leave exactly what a
//! full compare would have left.
//!
//! The oracle: for any `Tiles(S)` where `S` holds every tile that really
//! changed, the dirty list, the NV12 buffer, the analysis of the dirty tiles
//! and the committed reference equal the `Unknown` run's, frame after frame.
//! Both runs are on the GPU (the CPU path has its own exact compare).
#![allow(
    clippy::disallowed_methods,
    reason = "wall-clock measurement of real GPU time in the #[ignore]d report"
)]

use super::super::pipeline_builder::alloc_host_buffer_mapped;
use super::*;
use crate::frame_damage::{FrameDamage, TileBits};
use proptest::prelude::any;
use proptest::test_runner::{Config, TestCaseError, TestRunner};

const NEEDS_GPU: &str = "needs a Vulkan GPU";

/// What one frame left behind.
#[derive(Debug, PartialEq)]
struct Snap {
    dirty: Vec<u32>,
    /// Which of `dirty` are faint (SAD at most `MOTION_SAD`), same order.
    faint: Vec<bool>,
    nv12: Vec<u8>,
    /// The analysis of each dirty tile, colours sorted (the type has no `Eq`).
    analysis: Vec<String>,
    /// The committed per-tile reference, tightly packed BGRA.
    reference: Vec<u8>,
    /// The escalation candidates' encodings the GPU dispatched this frame.
    escalation: Vec<Cdf53Encoded>,
}

/// The encodings of every escalation slot the GPU dispatched.
fn escalation_encoded(view: &FrameOutputs<'_>) -> Vec<Cdf53Encoded> {
    (0..view.escalation_dispatched())
        .map(|k| {
            view.escalation_encoded_for(k)
                .expect("a dispatched slot has a record")
                .expect("the GPU's record was accepted")
        })
        .collect()
}

fn step(gpu: &mut GpuFrameProcessor, px: &[u8], w: u32, h: u32, d: &FrameDamage) -> Snap {
    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from this thread
    // only; the callee is `unsafe` for its Vulkan calls and its other inputs are plain integers and
    // a pixel slice it validates against the stride before copying.
    let a = unsafe { gpu.process_frame_inner_from_pixels_damaged(px, w, h, w * 4, d) }
        .expect("process_frame");
    snap_of(gpu, &a, w, h)
}

/// What the frame of `a`, the last one `gpu` processed, left behind.
fn snap_of(gpu: &GpuFrameProcessor, a: &FrameAnalysis, w: u32, h: u32) -> Snap {
    let view = gpu.outputs(a).expect("the frame just processed");
    let nv12 = view.nv12().expect("the frame's NV12 image").to_vec();
    let ta = view.tile_analysis_slice();
    let analysis = a
        .dirty_tiles
        .iter()
        .map(|&i| {
            let t = ta[i as usize];
            // Colours come back in slot order, and are undefined past 16.
            let mut colors = t.colors[..(t.count as usize).min(16)].to_vec();
            if t.count > 16 {
                colors.clear();
            }
            colors.sort_unstable();
            format!("{} {} {colors:?}", t.count, t.edge_density_thou)
        })
        .collect();
    let dirty = a.dirty_tiles.clone();
    let faint = a.dirty_faint.clone();
    let escalation = escalation_encoded(&view);
    // SAFETY: `gpu` is this test's own processor and the frame above has returned, so the GPU is
    // idle; `read_reference` records and submits on the processor's own frame command buffer and
    // fence, which are free once the frame has returned, reading `prev_image` into its own staging
    // buffer.
    let reference = unsafe { read_reference(gpu, w, h) };
    Snap {
        dirty,
        faint,
        nv12,
        analysis,
        reference,
        escalation,
    }
}

/// The committed reference image, read back.
unsafe fn read_reference(gpu: &GpuFrameProcessor, w: u32, h: u32) -> Vec<u8> {
    // SAFETY: `gpu` is a live processor borrowed for the call, and the frame before it has
    // returned (every frame waits on its fence), so `prev.image` is idle in `GENERAL`. The
    // staging buffer comes from `alloc_host_buffer_mapped` with the device and memory
    // properties of that same processor; the copy is recorded on the processor's own command
    // buffer, submitted and waited on through `submit_frame_cmd_and_wait` before the mapped
    // bytes are read, and the buffer is destroyed, unmapped and freed once.
    unsafe {
        let Some(prev) = gpu.prev_image.as_ref() else {
            return Vec::new();
        };
        let props = gpu
            .instance
            .get_physical_device_memory_properties(gpu.physical_device);
        let size = u64::from(w) * u64::from(h) * 4;
        let (buf, mem, ptr) = alloc_host_buffer_mapped::<u8>(
            &gpu.device,
            &props,
            size,
            vk::BufferUsageFlags::TRANSFER_DST,
            "reference readback",
        )
        .expect("readback buffer");
        let cmd = gpu.begin_frame_cmd().expect("cmd");
        gpu.device
            .begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .unwrap();
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D {
                width: w,
                height: h,
                depth: 1,
            });
        gpu.device.cmd_copy_image_to_buffer(
            cmd,
            prev.image,
            vk::ImageLayout::GENERAL,
            buf,
            &[region],
        );
        let barrier = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ);
        gpu.device.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::HOST,
            vk::DependencyFlags::empty(),
            &[barrier],
            &[],
            &[],
        );
        gpu.device.end_command_buffer(cmd).unwrap();
        gpu.submit_frame_cmd_and_wait(cmd).expect("submit");
        let out = std::slice::from_raw_parts(ptr, size as usize).to_vec();
        gpu.device.destroy_buffer(buf, None);
        gpu.device.unmap_memory(mem);
        gpu.device.free_memory(mem, None);
        out
    }
}

// -- frames -----------------------------------------------------------------

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn cols_rows(w: u32, h: u32) -> (u32, u32) {
    (w.div_ceil(32), h.div_ceil(32))
}

/// A frame whose tiles alternate between opaque noise (over the palette
/// limit) and four flat colours (a palette tile), so the analysis differs.
fn noise_frame(w: u32, h: u32, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed | 1);
    let (cols, _) = cols_rows(w, h);
    let mut px = vec![0u8; (w * h * 4) as usize];
    let pal = [[10u8, 20, 30], [200, 100, 50], [0, 255, 0], [90, 90, 255]];
    for y in 0..h {
        for x in 0..w {
            let t = (y / 32) * cols + x / 32;
            let o = ((y * w + x) * 4) as usize;
            if t % 2 == 0 {
                let v = r.next();
                px[o..o + 3].copy_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8]);
            } else {
                px[o..o + 3].copy_from_slice(&pal[((x / 8 + y / 8) % 4) as usize]);
            }
            px[o + 3] = 255;
        }
    }
    px
}

/// How a tile changes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Every pixel replaced: a large SAD.
    Big,
    /// Five pixels nudged by 3 in R: SAD 15, a faint change (the compare is
    /// exact, so the tile is committed all the same).
    Small,
}

fn change_tile(px: &mut [u8], w: u32, h: u32, tile: u32, how: Change, r: &mut Rng) {
    let (cols, _) = cols_rows(w, h);
    let (tx, ty) = (tile % cols, tile / cols);
    let (x0, y0) = (tx * 32, ty * 32);
    let (x1, y1) = ((x0 + 32).min(w), (y0 + 32).min(h));
    match how {
        Change::Big => {
            for y in y0..y1 {
                for x in x0..x1 {
                    let o = ((y * w + x) * 4) as usize;
                    let v = r.next();
                    px[o..o + 3].copy_from_slice(&[v as u8, (v >> 8) as u8, (v >> 16) as u8]);
                }
            }
        }
        Change::Small => {
            for _ in 0..5 {
                let x = x0 + r.below(u64::from(x1 - x0)) as u32;
                let y = y0 + r.below(u64::from(y1 - y0)) as u32;
                let o = ((y * w + x) * 4 + 2) as usize;
                px[o] = px[o].wrapping_add(3);
            }
        }
    }
}

fn tiles_damage(w: u32, h: u32, hint: &[u32], verify: &[u32]) -> FrameDamage {
    let mk = |v: &[u32]| {
        let mut b = TileBits::new(w, h);
        for &i in v {
            b.set(i as usize);
        }
        b
    };
    FrameDamage::Tiles {
        hint: mk(hint),
        verify: mk(verify),
    }
}

/// Run the same frames through an `Unknown` processor and a `Tiles` one.
/// `frames[i]` is `(pixels, damage for frame i)`; frame 0 is always whole.
fn oracle(
    a: &mut GpuFrameProcessor,
    b: &mut GpuFrameProcessor,
    w: u32,
    h: u32,
    frames: &[(Vec<u8>, FrameDamage)],
) -> Result<usize, String> {
    oracle_with(a, b, w, h, frames, None)
}

/// [`oracle`], dropping both baselines before frame `invalidate_at`.
fn oracle_with(
    a: &mut GpuFrameProcessor,
    b: &mut GpuFrameProcessor,
    w: u32,
    h: u32,
    frames: &[(Vec<u8>, FrameDamage)],
    invalidate_at: Option<usize>,
) -> Result<usize, String> {
    // Frames that took the partial path: fewer tile rows compared than exist.
    let mut partial = 0;
    a.invalidate_baseline(0);
    b.invalidate_baseline(0);
    for (i, (px, damage)) in frames.iter().enumerate() {
        if invalidate_at == Some(i) {
            a.invalidate_baseline(0);
            b.invalidate_baseline(0);
        }
        let d = if i == 0 {
            &FrameDamage::Unknown
        } else {
            damage
        };
        let want = step(a, px, w, h, &FrameDamage::Unknown);
        let got = step(b, px, w, h, d);
        if i > 0 && b.probe.dispatched_tile_rows < cols_rows(w, h).1 {
            partial += 1;
        }
        if want.dirty != got.dirty {
            return Err(format!(
                "frame {i}: dirty {:?} != Unknown's {:?}",
                got.dirty, want.dirty
            ));
        }
        if want.faint != got.faint {
            return Err(format!(
                "frame {i}: faint {:?} != Unknown's {:?}",
                got.faint, want.faint
            ));
        }
        if want.reference != got.reference {
            return Err(format!("frame {i}: committed reference differs"));
        }
        if want.nv12 != got.nv12 {
            return Err(format!("frame {i}: NV12 differs"));
        }
        if want.analysis != got.analysis {
            return Err(format!("frame {i}: analysis of the dirty tiles differs"));
        }
    }
    Ok(partial)
}

const SIZES: [(u32, u32); 4] = [(96, 64), (100, 70), (160, 128), (192, 160)];

/// A random sequence in which every frame's damage is a superset of what
/// changed (`extra` adds tiles that did not).
fn sequence(
    w: u32,
    h: u32,
    seed: u64,
    n_frames: usize,
    extra: bool,
) -> Vec<(Vec<u8>, FrameDamage)> {
    let mut r = Rng(seed | 1);
    let (cols, rows) = cols_rows(w, h);
    let tiles = cols * rows;
    let mut px = noise_frame(w, h, seed ^ 0x9e37_79b9);
    let mut out = vec![(px.clone(), FrameDamage::Unknown)];
    for _ in 1..n_frames {
        let mut changed = Vec::new();
        for t in 0..tiles {
            match r.below(6) {
                0 => {
                    change_tile(&mut px, w, h, t, Change::Big, &mut r);
                    changed.push(t);
                }
                1 => {
                    change_tile(&mut px, w, h, t, Change::Small, &mut r);
                    changed.push(t);
                }
                _ => {}
            }
        }
        let (mut hint, mut verify) = (Vec::new(), Vec::new());
        for t in 0..tiles {
            let named = changed.contains(&t) || (extra && r.below(8) == 0);
            if named {
                if r.below(3) == 0 {
                    verify.push(t);
                } else {
                    hint.push(t);
                }
            }
        }
        out.push((px.clone(), tiles_damage(w, h, &hint, &verify)));
    }
    out
}

fn pair() -> (GpuFrameProcessor, GpuFrameProcessor) {
    (
        GpuFrameProcessor::new(256).expect(NEEDS_GPU),
        GpuFrameProcessor::new(256).expect(NEEDS_GPU),
    )
}

/// Over random frame sequences whose damage is a superset of the change, a
/// damaged run equals the whole-frame run: dirty list, NV12, analysis and
/// the committed reference, every frame.
#[test]
fn oracle_any_superset_of_the_changed_tiles_equals_the_unknown_run() {
    let (a, b) = pair();
    let (a, b) = (std::cell::RefCell::new(a), std::cell::RefCell::new(b));
    let mut runner = TestRunner::new(Config {
        cases: 40,
        ..Config::default()
    });
    let partial = std::cell::Cell::new(0usize);
    runner
        .run(
            &(0usize..SIZES.len(), any::<u64>(), 2usize..5, any::<bool>()),
            |(si, seed, n, extra)| {
                let (w, h) = SIZES[si];
                let frames = sequence(w, h, seed, n, extra);
                let p = oracle(&mut a.borrow_mut(), &mut b.borrow_mut(), w, h, &frames)
                    .map_err(TestCaseError::fail)?;
                partial.set(partial.get() + p);
                Ok(())
            },
        )
        .unwrap();
    // The property is vacuous if the damaged run rarely took the partial path.
    assert!(
        partial.get() >= 20,
        "only {} frames compared fewer rows than the whole frame",
        partial.get()
    );
}

/// The mutation of the oracle's precondition: a tile that changed but is in
/// no named row is missed, and the oracle says so. Without this the oracle
/// could pass for any input.
#[test]
fn oracle_fails_when_a_changed_tile_is_omitted() {
    let (mut a, mut b) = pair();
    let (w, h) = (160u32, 128u32); // 5 x 4 tiles
    let mut r = Rng(7);
    let f0 = noise_frame(w, h, 1);
    let mut f1 = f0.clone();
    change_tile(&mut f1, w, h, 12, Change::Big, &mut r); // tile (2, 2)
    change_tile(&mut f1, w, h, 1, Change::Big, &mut r); // tile (1, 0)

    let named_both = tiles_damage(w, h, &[1, 12], &[]);
    let partial = oracle(
        &mut a,
        &mut b,
        w,
        h,
        &[(f0.clone(), FrameDamage::Unknown), (f1.clone(), named_both)],
    )
    .expect("naming every changed tile is the oracle's precondition");
    assert_eq!(partial, 1, "rows 0 and 2 of 4 are compared");

    let omitted = tiles_damage(w, h, &[1], &[]); // tile 12 changed, row 2 unnamed
    let err = oracle(
        &mut a,
        &mut b,
        w,
        h,
        &[(f0, FrameDamage::Unknown), (f1, omitted)],
    )
    .expect_err("an omitted changed tile must break the oracle");
    assert!(err.contains("dirty"), "{err}");
}

/// The authority rule: every tile in an uploaded band is a SAD candidate. A
/// tile that changed and is not named, in a row that is, is still sent.
#[test]
fn a_changed_unnamed_tile_inside_a_band_is_still_sent() {
    let (w, h) = (160u32, 128u32); // 5 x 4 tiles, row 1 = tiles 5..10
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let mut r = Rng(3);
    let f0 = noise_frame(w, h, 2);
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    let mut f1 = f0.clone();
    change_tile(&mut f1, w, h, 6, Change::Big, &mut r); // named
    change_tile(&mut f1, w, h, 8, Change::Big, &mut r); // same row, NOT named
    change_tile(&mut f1, w, h, 17, Change::Big, &mut r); // another row, NOT named
    let got = step(&mut gpu, &f1, w, h, &tiles_damage(w, h, &[6], &[]));
    assert_eq!(
        got.dirty,
        vec![6, 8],
        "tile 8 shares a band with the hint and must be sent; tile 17 is in no band"
    );
    assert_eq!(
        gpu.probe.dispatched_tile_rows, 1,
        "only the band is compared"
    );

    // Tile 17 was not compared, so the reference still holds its old pixels
    // and the next frame that reaches its row reports it: the sweep's job.
    let got = step(&mut gpu, &f1, w, h, &tiles_damage(w, h, &[], &[17]));
    assert_eq!(got.dirty, vec![17]);
}

/// The uploaded and dispatched rows are exactly the tile rows holding a named
/// tile, across damaged fractions; nothing else is copied or compared.
#[test]
fn uploaded_and_compared_rows_are_the_named_rows() {
    let (w, h) = (192u32, 160u32); // 6 x 5 tiles
    let (cols, rows) = cols_rows(w, h);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let f0 = noise_frame(w, h, 5);
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    let mut last = 0;
    for n in 0..=rows {
        // Name one tile in each of the first `n` rows.
        let hint: Vec<u32> = (0..n).map(|r| r * cols + 1).collect();
        step(&mut gpu, &f0, w, h, &tiles_damage(w, h, &hint, &[]));
        let p = gpu.probe;
        assert_eq!(p.dispatched_tile_rows, n, "{n} rows named");
        assert_eq!(p.uploaded_rows, (n * 32).min(h), "{n} rows named");
        assert!(p.uploaded_rows >= last, "monotone in the damaged rows");
        last = p.uploaded_rows;
    }
    // Unknown is the whole frame.
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    assert_eq!(gpu.probe.uploaded_rows, h);
    assert_eq!(gpu.probe.dispatched_tile_rows, rows);
}

/// Damage is ignored until a whole frame has gone through: after a dropped
/// frame, a failed one or a resize the named rows are not enough.
#[test]
fn damage_is_ignored_until_a_whole_frame_has_been_processed() {
    let (w, h) = (160u32, 128u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let mut r = Rng(11);
    let f0 = noise_frame(w, h, 9);
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    let mut f1 = f0.clone();
    change_tile(&mut f1, w, h, 12, Change::Big, &mut r);

    // The frame carrying tile 12's change never reached the processor.
    gpu.forget_damage();
    let mut f2 = f1.clone();
    change_tile(&mut f2, w, h, 1, Change::Big, &mut r);
    let got = step(&mut gpu, &f2, w, h, &tiles_damage(w, h, &[1], &[]));
    assert_eq!(got.dirty, vec![1, 12], "compared whole after forget_damage");
    assert_eq!(gpu.probe.uploaded_rows, h);

    // And the very next frame trusts damage again.
    let got = step(&mut gpu, &f2, w, h, &tiles_damage(w, h, &[1], &[]));
    assert!(got.dirty.is_empty());
    assert_eq!(gpu.probe.dispatched_tile_rows, 1);

    // A resize and back: the upload image is rebuilt, so damage cannot be
    // trusted for the first frame at each size.
    let (w2, h2) = (96u32, 128u32);
    let g1 = noise_frame(w2, h2, 4);
    let got = step(&mut gpu, &g1, w2, h2, &tiles_damage(w2, h2, &[], &[]));
    let (c2, r2) = cols_rows(w2, h2);
    assert_eq!(got.dirty.len() as u32, c2 * r2, "first frame at a new size");
    assert_eq!(gpu.probe.uploaded_rows, h2);
    let mut f3 = f2.clone();
    change_tile(&mut f3, w, h, 7, Change::Big, &mut r);
    let got = step(&mut gpu, &f3, w, h, &tiles_damage(w, h, &[], &[]));
    let (c1, r1) = cols_rows(w, h);
    assert_eq!(got.dirty.len() as u32, c1 * r1, "back at the old size");
    assert_eq!(gpu.probe.uploaded_rows, h);

    // A frame the processor rejects (one byte short) leaves nothing to trust.
    let mut f4 = f3.clone();
    change_tile(&mut f4, w, h, 3, Change::Big, &mut r);
    let short = &f4[..f4.len() - 1];
    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from this thread
    // only; the callee is `unsafe` for its Vulkan calls and its other inputs are plain integers and
    // a pixel slice it validates against the stride before copying. The slice is one byte short, so
    // `check_pixels` refuses it before anything is recorded.
    let rejected = unsafe {
        gpu.process_frame_inner_from_pixels_damaged(short, w, h, w * 4, &FrameDamage::Unknown)
    };
    assert!(rejected.is_err());
    let mut f5 = f4.clone();
    change_tile(&mut f5, w, h, 9, Change::Big, &mut r);
    let got = step(&mut gpu, &f5, w, h, &tiles_damage(w, h, &[9], &[]));
    assert_eq!(
        got.dirty,
        vec![3, 9],
        "compared whole after a rejected frame"
    );

    // A frame with damage for another frame size says nothing.
    let got = step(&mut gpu, &f5, w, h, &tiles_damage(64, 64, &[0], &[]));
    assert!(got.dirty.is_empty());
    assert_eq!(gpu.probe.uploaded_rows, h, "mis-sized damage uploads whole");
}

/// Upload and GPU time against the damaged fraction, `Unknown` against
/// `Tiles`, in one process. A measurement, not a gate (the gate is the row
/// counts above).
/// `gf-gpu-run cargo test -p ghostframe-lib --lib damage_report -- --ignored --nocapture`
#[test]
#[ignore]
fn damage_report() {
    for (label, w, h) in [("1080p", 1920u32, 1088u32), ("4K", 3840, 2160)] {
        let (cols, rows) = cols_rows(w, h);
        let mut gpu = GpuFrameProcessor::new(cols * rows + 8).expect(NEEDS_GPU);
        // (scene, damaged tile rows, changed tiles per damaged row)
        let mut scenes: Vec<(String, u32, u32)> = vec![("typing".into(), 1, 2)];
        for pct in [0u32, 1, 5, 25, 100] {
            scenes.push((format!("scroll{pct}%"), (rows * pct).div_ceil(100), cols));
        }
        for (scene, nrows, per_row) in scenes {
            let base = noise_like(w, h, 0);
            let frames: Vec<Vec<u8>> = (1..=14u64)
                .map(|n| {
                    let mut f = base.clone();
                    // Scroll or type: the damaged rows get new content each tick.
                    let mut r = Rng(n * 7919);
                    for ty in 0..nrows {
                        for tx in 0..per_row {
                            change_tile(&mut f, w, h, ty * cols + tx, Change::Big, &mut r);
                        }
                    }
                    f
                })
                .collect();
            let hint: Vec<u32> = (0..nrows).map(|r| r * cols).collect();
            for (mode, damage) in [
                ("unknown", FrameDamage::Unknown),
                ("tiles", tiles_damage(w, h, &hint, &[])),
            ] {
                // Seed the baseline, then alternate the base and a changed frame
                // so every measured frame changes the same rows.
                // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from
                // this thread only; the callee is `unsafe` for its Vulkan calls and its other
                // inputs are plain integers and a pixel slice it validates against the stride
                // before copying.
                unsafe { gpu.process_frame_inner_from_pixels(&base, w, h, w * 4) }.unwrap();
                let (mut up, mut gp) = (Vec::new(), Vec::new());
                for f in &frames {
                    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used
                    // from this thread only; the callee is `unsafe` for its Vulkan calls and its
                    // other inputs are plain integers and a pixel slice it validates against the
                    // stride before copying.
                    unsafe { gpu.process_frame_inner_from_pixels_damaged(f, w, h, w * 4, &damage) }
                        .unwrap();
                    up.push(gpu.probe.upload_us);
                    gp.push(gpu.probe.gpu_us);
                    // Back to the base so the next frame differs in the same rows.
                    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used
                    // from this thread only; the callee is `unsafe` for its Vulkan calls and its
                    // other inputs are plain integers and a pixel slice it validates against the
                    // stride before copying.
                    unsafe {
                        gpu.process_frame_inner_from_pixels_damaged(&base, w, h, w * 4, &damage)
                    }
                    .unwrap();
                }
                up.drain(..2);
                gp.drain(..2);
                up.sort_unstable();
                gp.sort_unstable();
                println!(
                    "DMG {label} {scene} mode={mode} rows={nrows} upload_us={} gpu_us={}",
                    up[up.len() / 2],
                    gp[gp.len() / 2]
                );
            }
        }
    }
}

/// Flat mid-grey with a pattern: cheap to build at 4K, unlike noise.
fn noise_like(w: u32, h: u32, seed: u64) -> Vec<u8> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let v = ((x * 3 + y + seed as u32) % 200) as u8;
            let o = ((y * w + x) * 4) as usize;
            px[o..o + 4].copy_from_slice(&[v, v ^ 0x55, v.wrapping_mul(3), 255]);
        }
    }
    px
}

/// 17 separate runs of tile rows at 1080p exceed the 16 dispatches a stage
/// makes, so `merge_runs` joins a pair and the gap row is compared too.
#[test]
fn oracle_more_runs_than_dispatches_are_merged_and_still_equal() {
    let (w, h) = (1920u32, 1088u32);
    let (cols, rows) = cols_rows(w, h);
    let mut a = GpuFrameProcessor::new(cols * rows + 8).expect(NEEDS_GPU);
    let mut b = GpuFrameProcessor::new(cols * rows + 8).expect(NEEDS_GPU);
    let mut r = Rng(21);
    let f0 = noise_like(w, h, 1);
    let mut f1 = f0.clone();
    let mut named = Vec::new();
    for ty in (0..rows).step_by(2) {
        let t = ty * cols + 5;
        change_tile(&mut f1, w, h, t, Change::Big, &mut r);
        named.push(t);
    }
    assert_eq!(named.len(), 17);
    let partial = oracle(
        &mut a,
        &mut b,
        w,
        h,
        &[
            (f0, FrameDamage::Unknown),
            (f1, tiles_damage(w, h, &named, &[])),
        ],
    )
    .unwrap();
    assert_eq!(partial, 1);
    let dispatched = b.probe.dispatched_tile_rows;
    assert!(
        (18..rows).contains(&dispatched),
        "17 rows named, 16 runs dispatched: {dispatched} rows compared"
    );
}

/// Dropping the baseline while damage is trusted (a session reset) leaves the
/// next damaged frame comparing everything, on both paths alike.
#[test]
fn oracle_holds_across_a_baseline_invalidation() {
    let (mut a, mut b) = pair();
    let (w, h) = (160u32, 128u32);
    for seed in [3u64, 77] {
        let frames = sequence(w, h, seed, 5, true);
        oracle_with(&mut a, &mut b, w, h, &frames, Some(3)).unwrap();
    }
}

// -- Content::Unchanged ------------------------------------------------

/// An unchanged tick leaves what a full compare of identical pixels leaves:
/// no dirty tile, the same NV12, analysis and reference, and an escalation
/// encode that reads the screen (the upload image), not the SAD reference.
#[test]
fn an_unchanged_tick_equals_a_full_compare_of_identical_pixels() {
    let (w, h) = (160u32, 128u32);
    let (mut full, mut unch) = pair();
    let mut r = Rng(77);
    let mut px = noise_frame(w, h, 21);
    // Tile 5 is the one the one-byte change lands on.
    let candidates = [3u32, 5, 7, 12];
    for gpu in [&mut full, &mut unch] {
        gpu.invalidate_baseline(0);
    }
    step(&mut full, &px, w, h, &FrameDamage::Unknown);
    step(&mut unch, &px, w, h, &FrameDamage::Unknown);
    let mut esc_nonzero = 0;
    for round in 0..6 {
        // A change, then idle ticks. After round 2 the change is one byte on
        // one tile, which the exact compare commits like any other.
        if round < 3 {
            change_tile(&mut px, w, h, 5 + round, Change::Big, &mut r);
        } else {
            let o = (32 * w * 4 + 4) as usize;
            px[o] = px[o].wrapping_add(1);
        }
        let d = FrameDamage::Unknown;
        assert_eq!(
            step(&mut full, &px, w, h, &d),
            step(&mut unch, &px, w, h, &d),
            "round {round}: changed frame"
        );
        for tick in 0..3 {
            full.set_escalation_candidates(&candidates);
            unch.set_escalation_candidates(&candidates);
            let want = step(&mut full, &px, w, h, &FrameDamage::Unknown);
            // SAFETY: `unch` is this test's own processor, used from this thread only;
            // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain
            // integers.
            let a = unsafe { unch.process_frame_inner_unchanged(w, h) }.expect("unchanged tick");
            let (got, ge) = {
                // Same readback as `step`, from the analysis just made.
                let view = unch.outputs(&a).unwrap();
                let nv12 = view.nv12().expect("the frame's NV12 image").to_vec();
                ((a.dirty_tiles.clone(), nv12), escalation_encoded(&view))
            };
            assert!(
                got.0.is_empty(),
                "round {round} tick {tick}: dirty {:?}",
                got.0
            );
            assert_eq!(want.dirty, got.0);
            assert_eq!(want.nv12, got.1, "round {round} tick {tick}: NV12");
            assert_eq!(
                want.reference,
                // SAFETY: `unch` is this test's own processor and the frame above has returned, so
                // the GPU is idle; `read_reference` records and submits on the processor's own
                // frame command buffer and fence, which are free once the frame has returned,
                // reading `prev_image` into its own staging buffer.
                unsafe { read_reference(&unch, w, h) },
                "round {round} tick {tick}: reference"
            );
            let we = &want.escalation;
            assert_eq!(
                we.len(),
                candidates.len(),
                "premise: the full frame dispatched them"
            );
            assert_eq!(we, &ge, "round {round} tick {tick}: escalation encode");
            // And both are the CPU encoding of what the screen shows.
            let grid = crate::tile::TileGrid::new(w, h);
            let (cols, _) = cols_rows(w, h);
            for (k, &tile) in candidates.iter().enumerate() {
                let cpu =
                    Cdf53Encoded::of_tile(&grid.extract_tile(&px, w * 4, tile % cols, tile / cols));
                assert_eq!(
                    ge[k], cpu,
                    "round {round} tick {tick}: tile {tile} encode vs CPU of the screen"
                );
            }
            // A non-zero coefficient has a magnitude bit, so it sets a plane above pass 0.
            esc_nonzero += usize::from(ge.iter().any(|e| e.passes.len() > 1));
            // Nothing was uploaded or compared.
            assert_eq!(unch.probe.uploaded_rows, 0);
            assert_eq!(unch.probe.dispatched_tile_rows, 0);
        }
    }
    assert!(
        esc_nonzero > 0,
        "the escalation encode never produced a pass above pass 0"
    );
}

/// A compositor buffer: a real dma-buf, exported from memory of the
/// processor's own device (no `/dev/udmabuf` needed), that its producer keeps
/// mapped and draws into again once the library has let go of it.
pub(crate) struct ProducerBuffer {
    pub(crate) fd: std::os::fd::OwnedFd,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    map: *mut u8,
    len: usize,
}

impl ProducerBuffer {
    /// A buffer of `len` bytes. Panics where the driver exports no dma-buf: a
    /// test that cannot get its input must fail, not pass.
    pub(crate) fn new(gpu: &GpuFrameProcessor, len: usize) -> Self {
        use std::os::fd::{FromRawFd, OwnedFd};
        const DMA_BUF: vk::ExternalMemoryHandleTypeFlags =
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
        // SAFETY: every handle is created from `gpu.device`, which outlives this value (the
        // tests call `destroy` before the processor drops); each `CreateInfo` is built here,
        // the memory is HOST_VISIBLE and mapped once, whole, and `get_memory_fd` returns a new
        // descriptor this value owns.
        unsafe {
            let info = vk::PhysicalDeviceExternalBufferInfo::default()
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .handle_type(DMA_BUF);
            let mut props = vk::ExternalBufferProperties::default();
            gpu.instance.get_physical_device_external_buffer_properties(
                gpu.physical_device,
                &info,
                &mut props,
            );
            let feats = props.external_memory_properties.external_memory_features;
            assert!(
                feats.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE),
                "this test needs a Vulkan driver that exports a buffer as a dma-buf"
            );
            let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(DMA_BUF);
            let buffer = gpu
                .device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(len as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .push_next(&mut external),
                    None,
                )
                .expect("exportable buffer");
            let reqs = gpu.device.get_buffer_memory_requirements(buffer);
            let mem_props = gpu
                .instance
                .get_physical_device_memory_properties(gpu.physical_device);
            let memory_type = super::super::pipeline_builder::find_memory_type(
                &mem_props,
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .expect("host-visible memory for the exportable buffer");
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA_BUF);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
            let memory = gpu
                .device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(reqs.size)
                        .memory_type_index(memory_type)
                        .push_next(&mut export)
                        .push_next(&mut dedicated),
                    None,
                )
                .expect("exportable memory");
            gpu.device
                .bind_buffer_memory(buffer, memory, 0)
                .expect("bind");
            let map = gpu
                .device
                .map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
                .expect("map")
                .cast::<u8>();
            let fd = ash::khr::external_memory_fd::Device::new(&gpu.instance, &gpu.device)
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(DMA_BUF),
                )
                .expect("export the memory as a dma-buf");
            Self {
                fd: OwnedFd::from_raw_fd(fd),
                buffer,
                memory,
                map,
                len,
            }
        }
    }

    /// Draw `px` into the buffer.
    pub(crate) fn draw(&self, px: &[u8]) {
        assert_eq!(px.len(), self.len);
        // SAFETY: `map` is the live mapping of `len` bytes of host-coherent memory, `px` is
        // `len` bytes of host memory, and the two do not overlap.
        unsafe { std::ptr::copy_nonoverlapping(px.as_ptr(), self.map, self.len) };
    }

    pub(crate) fn destroy(self, gpu: &GpuFrameProcessor) {
        // SAFETY: the handles were created from `gpu.device` by `new`, no frame is running,
        // and `self` is consumed, so each is released once.
        unsafe {
            gpu.device.unmap_memory(self.memory);
            gpu.device.destroy_buffer(self.buffer, None);
            gpu.device.free_memory(self.memory, None);
        }
    }
}

/// A frame the producer draws into `buffer` and submits as a dma-buf. Once
/// the frame has returned the library has released the buffer, and the
/// producer draws something else into it, as a compositor does with the few
/// buffers of its swapchain.
fn step_dmabuf(
    gpu: &mut GpuFrameProcessor,
    buffer: &ProducerBuffer,
    px: &[u8],
    w: u32,
    h: u32,
) -> Snap {
    use std::os::fd::AsFd;
    buffer.draw(px);
    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from this
    // thread only; the descriptor is an open dma-buf of `w * h * 4` bytes.
    let a =
        unsafe { gpu.process_frame_inner(buffer.fd.as_fd(), w, h, w * 4) }.expect("process_frame");
    assert_eq!(
        gpu.last_ingest_tier(),
        Some(IngestTier::DmabufBuffer),
        "premise: the frame went through the GPU import, not the CPU mapping"
    );
    let snap = snap_of(gpu, &a, w, h);
    buffer.draw(&vec![0xA5; px.len()]);
    snap
}

/// An unchanged tick after a dma-buf frame leaves what a full compare of
/// identical pixels leaves, as after a from-pixels frame: no dirty tile, the
/// same NV12, analysis and reference, and an escalation encode of what the
/// screen shows. The screen is neither the SAD reference (tile 5 differs from
/// it by less than the threshold from round 3 on) nor the producer's buffer,
/// which has been drawn over by the time of the tick.
#[test]
fn dmabuf_real_unchanged_tick_after_a_dmabuf_frame_equals_a_full_compare() {
    let (w, h) = (160u32, 128u32);
    let (mut full, mut unch) = pair();
    let buffer = ProducerBuffer::new(&unch, (w * h * 4) as usize);
    let mut r = Rng(77);
    let mut px = noise_frame(w, h, 21);
    let candidates = [3u32, 5, 7, 12];
    for gpu in [&mut full, &mut unch] {
        gpu.invalidate_baseline(0);
    }
    step(&mut full, &px, w, h, &FrameDamage::Unknown);
    step_dmabuf(&mut unch, &buffer, &px, w, h);
    let mut esc_nonzero = 0;
    let mut differs_from_reference = false;
    for round in 0..6 {
        if round < 3 {
            change_tile(&mut px, w, h, 5 + round, Change::Big, &mut r);
        } else {
            let o = (32 * w * 4 + 4) as usize;
            px[o] = px[o].wrapping_add(1);
        }
        assert_eq!(
            step(&mut full, &px, w, h, &FrameDamage::Unknown),
            step_dmabuf(&mut unch, &buffer, &px, w, h),
            "round {round}: changed frame"
        );
        for tick in 0..3 {
            full.set_escalation_candidates(&candidates);
            unch.set_escalation_candidates(&candidates);
            let want = step(&mut full, &px, w, h, &FrameDamage::Unknown);
            // SAFETY: `unch` is this test's own processor, used from this thread only;
            // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain
            // integers.
            let a = unsafe { unch.process_frame_inner_unchanged(w, h) }.expect("unchanged tick");
            let got = snap_of(&unch, &a, w, h);
            assert!(
                got.dirty.is_empty(),
                "round {round} tick {tick}: dirty {:?}",
                got.dirty
            );
            assert_eq!(want, got, "round {round} tick {tick}");
            assert_eq!(
                got.escalation.len(),
                candidates.len(),
                "premise: the tick dispatched the candidates"
            );
            // The escalation encodes are the CPU encoding of what the screen shows.
            let grid = crate::tile::TileGrid::new(w, h);
            let (cols, _) = cols_rows(w, h);
            for (k, &tile) in candidates.iter().enumerate() {
                let (x, y) = (tile % cols, tile / cols);
                let cpu = Cdf53Encoded::of_tile(&grid.extract_tile(&px, w * 4, x, y));
                assert_eq!(
                    got.escalation[k], cpu,
                    "round {round} tick {tick}: tile {tile} encode vs CPU of the screen"
                );
                let reference =
                    Cdf53Encoded::of_tile(&grid.extract_tile(&got.reference, w * 4, x, y));
                differs_from_reference |= reference != cpu;
            }
            esc_nonzero += usize::from(got.escalation.iter().any(|e| e.passes.len() > 1));
            assert_eq!(unch.probe.uploaded_rows, 0);
            assert_eq!(unch.probe.dispatched_tile_rows, 0);
        }
    }
    assert!(
        esc_nonzero > 0,
        "the escalation encode never produced a pass above pass 0"
    );
    assert!(
        differs_from_reference,
        "premise: an escalated tile's screen differed from the SAD reference"
    );
    buffer.destroy(&unch);
}

/// The screen kept from a dma-buf frame is the library's own image: the
/// import of the producer's buffer ends with the frame. And it is given up
/// wherever it may no longer be the screen, as the upload image is: a tick of
/// another size, a frame that never reached the processor, a from-pixels
/// frame (whose own upload image takes over). In the reset cushion a tick is
/// refused and the screen is kept.
#[test]
fn dmabuf_real_the_screen_of_a_dmabuf_frame_is_owned_and_given_up_when_stale() {
    let (w, h) = (160u32, 128u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let buffer = ProducerBuffer::new(&gpu, (w * h * 4) as usize);
    let tick = |gpu: &mut GpuFrameProcessor, w, h| {
        // SAFETY: `gpu` is this test's own processor, used from this thread only;
        // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain
        // integers.
        match unsafe { gpu.process_frame_inner_unchanged(w, h) } {
            Ok(_) => true,
            Err(GpuError::UnchangedRefused(_)) => false,
            Err(e) => panic!("an unchanged tick failed: {e}"),
        }
    };
    let px = noise_frame(w, h, 3);

    // The first frame seeds the reference; the tick after it is taken.
    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    let DmabufScreen::Kept(screen) = &gpu.dmabuf_screen else {
        panic!("a screen is kept");
    };
    assert!(screen.ingest.is_none(), "nothing of the producer's is kept");
    assert!(tick(&mut gpu, w, h), "after the first dma-buf frame");
    assert!(tick(&mut gpu, w, h), "and again");

    assert!(!tick(&mut gpu, 96, 128), "another size");
    assert!(!tick(&mut gpu, w, h), "the refusal gave the screen up");

    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    gpu.forget_damage();
    assert!(!tick(&mut gpu, w, h), "a frame the processor never saw");

    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    gpu.invalidate_baseline(2);
    assert!(!tick(&mut gpu, w, h), "no reference in the reset cushion");
    assert!(gpu.dmabuf_screen_is_kept(), "the cushion keeps the screen");

    // A from-pixels frame takes over: its upload image is the screen, and
    // the damage it is told is trusted against that image only.
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    assert!(matches!(gpu.dmabuf_screen, DmabufScreen::None));
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    assert!(tick(&mut gpu, w, h), "against the upload image");
    // And a dma-buf frame takes it back: damage is not trusted after it.
    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    assert!(tick(&mut gpu, w, h));
    step(&mut gpu, &px, w, h, &tiles_damage(w, h, &[], &[]));
    assert_eq!(gpu.probe.uploaded_rows, h, "uploaded whole after a dma-buf");
    buffer.destroy(&gpu);
}

/// Everything a tick leaves that a later call can read: the frame's snapshot,
/// the whole analysis buffer (a tick has no dirty tile to list it by) and the
/// two counts of the palette stages.
fn tick_outputs(
    gpu: &GpuFrameProcessor,
    a: &FrameAnalysis,
    w: u32,
    h: u32,
) -> (Snap, Vec<String>, u32, u32) {
    let analysis = gpu
        .outputs(a)
        .expect("the frame just processed")
        .tile_analysis_slice()
        .iter()
        .map(|t| format!("{} {}", t.count, t.edge_density_thou))
        .collect();
    (
        snap_of(gpu, a, w, h),
        analysis,
        a.palrle_compact_count,
        a.frame_palette_set_count,
    )
}

/// The image of a dma-buf frame is only read by the tiles a tick is asked to
/// encode. Once it is freed (`release_dmabuf_screen`) a tick with no
/// escalation candidate is still applied, and leaves what the same tick
/// leaves with the image kept, and what a full compare of identical pixels
/// leaves; the frames that follow are processed alike too. A tick that has
/// candidates is refused and changes nothing, so the producer's next frame is
/// what they are encoded from.
#[test]
fn dmabuf_real_an_unchanged_tick_needs_no_image_when_it_encodes_nothing() {
    let (w, h) = (160u32, 128u32);
    let (mut full, mut kept) = pair();
    let mut freed = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let kept_buffer = ProducerBuffer::new(&kept, (w * h * 4) as usize);
    let freed_buffer = ProducerBuffer::new(&freed, (w * h * 4) as usize);
    let mut r = Rng(91);
    let mut px = noise_frame(w, h, 34);
    for gpu in [&mut full, &mut kept, &mut freed] {
        gpu.invalidate_baseline(0);
    }
    step(&mut full, &px, w, h, &FrameDamage::Unknown);
    step_dmabuf(&mut kept, &kept_buffer, &px, w, h);
    step_dmabuf(&mut freed, &freed_buffer, &px, w, h);
    for round in 0..5 {
        // As in the test above: from round 3 on the screen and the SAD
        // reference differ on tile 5, by less than the threshold.
        if round < 3 {
            change_tile(&mut px, w, h, 5 + round, Change::Big, &mut r);
        } else {
            let o = (32 * w * 4 + 4) as usize;
            px[o] = px[o].wrapping_add(1);
        }
        let want = step(&mut full, &px, w, h, &FrameDamage::Unknown);
        assert_eq!(
            want,
            step_dmabuf(&mut kept, &kept_buffer, &px, w, h),
            "round {round}: changed frame, image kept before it"
        );
        assert_eq!(
            want,
            step_dmabuf(&mut freed, &freed_buffer, &px, w, h),
            "round {round}: changed frame, image freed before it"
        );
        assert!(freed.dmabuf_screen_is_kept(), "a frame leaves its image");
        freed.release_dmabuf_screen();
        assert!(!freed.dmabuf_screen_is_kept(), "round {round}: freed");
        assert!(freed.dmabuf_screen_is_released());
        assert!(kept.dmabuf_screen_is_kept());

        for tick in 0..3 {
            let at = format!("round {round} tick {tick}");
            for gpu in [&mut full, &mut kept, &mut freed] {
                gpu.set_escalation_candidates(&[]);
            }
            // SAFETY: the three are this test's own processors, used from this thread only;
            // the callees are `unsafe` for their Vulkan calls and take plain integers and a
            // pixel slice they validate.
            let (a_full, a_kept, a_freed) = unsafe {
                (
                    full.process_frame_inner_from_pixels_damaged(
                        &px,
                        w,
                        h,
                        w * 4,
                        &FrameDamage::Unknown,
                    )
                    .expect("full compare"),
                    kept.process_frame_inner_unchanged(w, h)
                        .expect("tick with the image"),
                    freed
                        .process_frame_inner_unchanged(w, h)
                        .expect("tick without the image"),
                )
            };
            let want = tick_outputs(&full, &a_full, w, h);
            assert!(want.0.dirty.is_empty(), "{at}: premise, nothing changed");
            assert_eq!(want, tick_outputs(&kept, &a_kept, w, h), "{at}: image kept");
            assert_eq!(
                want,
                tick_outputs(&freed, &a_freed, w, h),
                "{at}: image freed"
            );
            assert!(freed.dmabuf_screen_is_released(), "{at}: still freed");
            assert_eq!(freed.probe.uploaded_rows, 0);
            assert_eq!(freed.probe.dispatched_tile_rows, 0);
        }

        // Tiles to encode need the screen's pixels: with the image the tick
        // encodes them, without it the tick is refused.
        let candidates = [3u32, 5, 7];
        kept.set_escalation_candidates(&candidates);
        freed.set_escalation_candidates(&candidates);
        // SAFETY: as above.
        let (a_kept, refused) = unsafe {
            (
                kept.process_frame_inner_unchanged(w, h)
                    .expect("tick with the image"),
                freed.process_frame_inner_unchanged(w, h),
            )
        };
        let grid = crate::tile::TileGrid::new(w, h);
        let (cols, _) = cols_rows(w, h);
        let encoded = snap_of(&kept, &a_kept, w, h).escalation;
        assert_eq!(encoded.len(), candidates.len());
        for (k, &tile) in candidates.iter().enumerate() {
            let cpu =
                Cdf53Encoded::of_tile(&grid.extract_tile(&px, w * 4, tile % cols, tile / cols));
            assert_eq!(encoded[k], cpu, "round {round}: tile {tile} from the image");
        }
        assert!(
            matches!(refused, Err(GpuError::UnchangedRefused(_))),
            "round {round}: a tick with tiles to encode and no image is refused"
        );
        assert!(
            freed.dmabuf_screen_is_released(),
            "round {round}: the refusal changes nothing"
        );
        // Nothing, the staged candidates included: the next call restages.
        freed.set_escalation_candidates(&[]);
    }
    kept_buffer.destroy(&kept);
    freed_buffer.destroy(&freed);
}

/// A freed image is not a stale screen: what makes the last dma-buf frame
/// stop being the screen still refuses the tick (another size, a frame the
/// processor never saw, no reference), and freeing is a no-op where there is
/// no image of a dma-buf frame to free.
#[test]
fn dmabuf_real_a_freed_screen_is_given_up_when_stale_as_a_kept_one_is() {
    let (w, h) = (160u32, 128u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let buffer = ProducerBuffer::new(&gpu, (w * h * 4) as usize);
    let tick = |gpu: &mut GpuFrameProcessor, w, h| {
        gpu.set_escalation_candidates(&[]);
        // SAFETY: `gpu` is this test's own processor, used from this thread only;
        // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain
        // integers.
        match unsafe { gpu.process_frame_inner_unchanged(w, h) } {
            Ok(_) => true,
            Err(GpuError::UnchangedRefused(_)) => false,
            Err(e) => panic!("an unchanged tick failed: {e}"),
        }
    };
    let px = noise_frame(w, h, 3);

    // Nothing to free before any frame.
    gpu.release_dmabuf_screen();
    assert!(matches!(gpu.dmabuf_screen, DmabufScreen::None));

    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    gpu.release_dmabuf_screen();
    gpu.release_dmabuf_screen();
    assert!(gpu.dmabuf_screen_is_released());
    assert!(tick(&mut gpu, w, h), "after the first dma-buf frame");
    assert!(tick(&mut gpu, w, h), "and again");

    assert!(!tick(&mut gpu, 96, 128), "another size");
    assert!(matches!(gpu.dmabuf_screen, DmabufScreen::None));
    assert!(!tick(&mut gpu, w, h), "the refusal gave the screen up");

    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    gpu.release_dmabuf_screen();
    gpu.forget_damage();
    assert!(!tick(&mut gpu, w, h), "a frame the processor never saw");
    // Freeing does not bring a screen back.
    gpu.release_dmabuf_screen();
    assert!(matches!(gpu.dmabuf_screen, DmabufScreen::None));

    step_dmabuf(&mut gpu, &buffer, &px, w, h);
    gpu.release_dmabuf_screen();
    gpu.invalidate_baseline(2);
    assert!(!tick(&mut gpu, w, h), "no reference in the reset cushion");
    assert!(
        gpu.dmabuf_screen_is_released(),
        "the cushion keeps the screen"
    );

    // After a from-pixels frame the screen is the upload image, which is not
    // this call's to free: the ticks go on against it.
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    step(&mut gpu, &px, w, h, &FrameDamage::Unknown);
    gpu.release_dmabuf_screen();
    assert!(matches!(gpu.dmabuf_screen, DmabufScreen::None));
    assert!(tick(&mut gpu, w, h), "against the upload image");
    buffer.destroy(&gpu);
}

/// An unchanged tick that the upload image cannot stand in for is refused and
/// leaves the next pixels frame to compare whole.
#[test]
fn an_unchanged_tick_without_a_consistent_upload_image_is_refused() {
    let (w, h) = (160u32, 128u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    // Nothing uploaded yet.
    let refused = |gpu: &mut GpuFrameProcessor, w, h| {
        // SAFETY: `gpu` is this test's own processor, used from this thread only;
        // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain
        // integers.
        unsafe { gpu.process_frame_inner_unchanged(w, h) }
            .err()
            .is_some_and(|e| matches!(e, GpuError::UnchangedRefused(_)))
    };
    assert!(refused(&mut gpu, w, h));
    let mut r = Rng(5);
    let f0 = noise_frame(w, h, 3);
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    // Another size.
    assert!(refused(&mut gpu, 96, 128));
    // The refusal cleared the baseline, so damage is not trusted next.
    let mut f1 = f0.clone();
    change_tile(&mut f1, w, h, 9, Change::Big, &mut r);
    let got = step(&mut gpu, &f1, w, h, &tiles_damage(w, h, &[], &[]));
    assert_eq!(got.dirty, vec![9], "compared whole after a refused tick");
    assert_eq!(gpu.probe.uploaded_rows, h);
    // After forget_damage the upload image is not known to match the screen.
    gpu.forget_damage();
    assert!(refused(&mut gpu, w, h));
}

/// In the session-reset cushion there is no reference. An unchanged tick
/// would have to re-send every tile from the host-visible upload image, which
/// costs 30-190 ms to read back (1080p-4K), so it is refused (and keeps the
/// upload image trusted: the next pixels frame goes in as damage).
#[test]
fn an_unchanged_tick_in_the_reset_cushion_is_refused_and_keeps_the_baseline() {
    let (w, h) = (160u32, 128u32);
    let mut gpu = GpuFrameProcessor::new(256).expect(NEEDS_GPU);
    let f0 = noise_frame(w, h, 8);
    step(&mut gpu, &f0, w, h, &FrameDamage::Unknown);
    gpu.invalidate_baseline(2);
    // SAFETY: `gpu` is this test's own processor, used from this thread only;
    // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes plain integers.
    let e = unsafe { gpu.process_frame_inner_unchanged(w, h) }.expect_err("refused");
    assert!(matches!(e, GpuError::UnchangedRefused(_)), "{e}");
    // Not a fault, and the upload image is still the screen.
    let got = step(&mut gpu, &f0, w, h, &tiles_damage(w, h, &[], &[]));
    let (c, rws) = cols_rows(w, h);
    assert_eq!(
        got.dirty.len() as u32,
        c * rws,
        "the cushion frame reports every tile"
    );
    assert_eq!(gpu.probe.uploaded_rows, 0, "damage was still trusted");
}

/// Per-tick library cost of an idle screen: the whole frame, a
/// `Tiles` frame naming nothing (upload and compare skipped, pixels still
/// handed over) and an `Unchanged` tick (no pixels at all).
/// `gf-gpu-run cargo test -p ghostframe-lib --lib unchanged_report -- --ignored --nocapture`
#[test]
#[ignore]
fn unchanged_report() {
    for (label, w, h) in [("1080p", 1920u32, 1088u32), ("4K", 3840, 2160)] {
        let (cols, rows) = cols_rows(w, h);
        let mut gpu = GpuFrameProcessor::new(cols * rows + 8).expect(NEEDS_GPU);
        let base = noise_like(w, h, 0);
        // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from this
        // thread only; the callee is `unsafe` for its Vulkan calls and its other inputs are plain
        // integers and a pixel slice it validates against the stride before copying.
        unsafe { gpu.process_frame_inner_from_pixels(&base, w, h, w * 4) }.unwrap();
        let empty = tiles_damage(w, h, &[], &[]);
        for mode in ["unknown", "tiles-empty", "unchanged"] {
            let mut us = Vec::new();
            for _ in 0..16 {
                // The probe covers the upload and the GPU stage, as in `damage_report`.
                match mode {
                    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used
                    // from this thread only; the callee is `unsafe` for its Vulkan calls and its
                    // other inputs are plain integers and a pixel slice it validates against the
                    // stride before copying.
                    "unknown" => unsafe {
                        gpu.process_frame_inner_from_pixels_damaged(
                            &base,
                            w,
                            h,
                            w * 4,
                            &FrameDamage::Unknown,
                        )
                    }
                    .map(|_| ()),
                    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used
                    // from this thread only; the callee is `unsafe` for its Vulkan calls and its
                    // other inputs are plain integers and a pixel slice it validates against the
                    // stride before copying.
                    "tiles-empty" => unsafe {
                        gpu.process_frame_inner_from_pixels_damaged(&base, w, h, w * 4, &empty)
                    }
                    .map(|_| ()),
                    // SAFETY: `gpu` is this test's own processor, used from this thread only;
                    // `process_frame_inner_unchanged` is `unsafe` for its Vulkan calls and takes
                    // plain integers.
                    _ => unsafe { gpu.process_frame_inner_unchanged(w, h) }.map(|_| ()),
                }
                .unwrap();
                us.push(gpu.probe.upload_us + gpu.probe.gpu_us);
            }
            us.drain(..2);
            us.sort_unstable();
            println!(
                "UNCH {label} mode={mode} upload+gpu_us={}",
                us[us.len() / 2]
            );
        }
    }
}
