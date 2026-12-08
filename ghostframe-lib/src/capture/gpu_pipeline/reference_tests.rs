// SPDX-License-Identifier: AGPL-3.0-or-later
//! The compare is exact (#469): a tile is dirty when any R, G or B byte differs from its
//! reference, and the reference (per tile, damage-driven encoding) is replaced exactly when the
//! tile is committed dirty.
#![allow(
    clippy::disallowed_methods,
    reason = "wall-clock measurement of real GPU time in the #[ignore]d report"
)]

use super::*;
use std::time::Instant;

const NEEDS_GPU: &str = "needs a Vulkan GPU";

fn run(gpu: &mut GpuFrameProcessor, px: &[u8], w: u32, h: u32) -> Vec<u32> {
    // SAFETY: `gpu` is this test's own processor, borrowed exclusively and used from this thread
    // only; the callee is `unsafe` for its Vulkan calls and its other inputs are plain integers and
    // a pixel slice it validates against the stride before copying.
    unsafe { gpu.process_frame_inner_from_pixels(px, w, h, w * 4) }
        .expect("process_frame")
        .dirty_tiles
}

/// Mid-grey frame with one pixel of tile 0 raised by `delta` over grey.
fn ramp_frame(w: u32, h: u32, delta: u8) -> Vec<u8> {
    let mut px = vec![128u8; (w * h * 4) as usize];
    for p in px.chunks_exact_mut(4) {
        p[3] = 255;
    }
    // One pixel of tile 0: SAD contribution is exactly `delta` (R only here).
    px[2] = 128u8.saturating_add(delta);
    px
}

/// Any change, however small, is sent the tick it happens, and the reference then is that frame:
/// a ramp of one-level steps is sent at every step and an identical frame is clean. (Before #469
/// a change scoring at most 64 was never sent, and a one-level step scored 0.)
#[test]
fn every_difference_is_committed_at_once() {
    let (w, h) = (64u32, 64u32);
    let mut gpu = GpuFrameProcessor::new(64).expect(NEEDS_GPU);
    let first = run(&mut gpu, &ramp_frame(w, h, 0), w, h);
    assert_eq!(first.len(), 4);
    for tick in 1..=20u8 {
        let d = run(&mut gpu, &ramp_frame(w, h, tick), w, h);
        assert_eq!(d, vec![0], "tick {tick}: only tile 0 changes, by one level");
        assert_eq!(sad0(&gpu), 1, "tick {tick}: the score is the integer SAD");
        assert!(
            run(&mut gpu, &ramp_frame(w, h, tick), w, h).is_empty(),
            "tick {tick}: the same frame again is clean"
        );
    }
}

/// A tile is committed alone: a neighbour's commit does not move another tile's reference, and
/// a clean tile stays clean.
#[test]
fn commit_updates_only_committed_tiles() {
    let (w, h) = (64u32, 32u32); // tiles 0 and 1
    let mut gpu = GpuFrameProcessor::new(64).expect(NEEDS_GPU);
    let mk = |t0: u8, t1: u8| {
        let mut px = vec![128u8; (w * h * 4) as usize];
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
        px[2] = 128u8.saturating_add(t0); // tile 0, pixel 0, R
        px[(32 * 4) + 2] = 128u8.saturating_add(t1); // tile 1, pixel 0, R
        px
    };
    run(&mut gpu, &mk(0, 0), w, h);
    assert_eq!(run(&mut gpu, &mk(0, 40), w, h), vec![1]);
    assert_eq!(run(&mut gpu, &mk(100, 40), w, h), vec![0]);
    assert_eq!(run(&mut gpu, &mk(100, 41), w, h), vec![1]);
    assert!(run(&mut gpu, &mk(100, 41), w, h).is_empty());
}

/// SAD of tile 0 as the shader last wrote it.
fn sad0(gpu: &GpuFrameProcessor) -> u32 {
    // SAFETY: `sad_buf.ptr` is the persistent `HOST_VISIBLE` mapping of the SAD buffer, which holds
    // at least one `u32`; the frame that wrote it has returned (every frame waits on its fence), so
    // the GPU is idle.
    unsafe { *gpu.sad_buf.ptr }
}

/// Grey frame with the first `n` pixels of tile 0 (row-major within the tile) `d` levels up in R.
fn bump_frame(w: u32, h: u32, n: usize, d: u8) -> Vec<u8> {
    let mut px = ramp_frame(w, h, 0);
    for i in 0..n {
        let (x, y) = (i % 32, i / 32); // fill tile 0 row by row
        px[(y * w as usize + x) * 4 + 2] = 128 + d;
    }
    px
}

/// The score is the exact integer SAD (one level is 1, not 0), faint tiles are marked faint at
/// `MOTION_SAD` and above that are not, and the reference is committed in both cases.
#[test]
fn score_is_the_exact_integer_sad_and_faint_is_at_most_motion_sad() {
    let (w, h) = (64u32, 32u32);
    let mut gpu = GpuFrameProcessor::new(64).expect(NEEDS_GPU);
    let analyse = |gpu: &mut GpuFrameProcessor, px: &[u8]| {
        // SAFETY: as `run`.
        unsafe { gpu.process_frame_inner_from_pixels(px, w, h, w * 4) }.expect("process_frame")
    };
    analyse(&mut gpu, &bump_frame(w, h, 0, 0));
    let mut prev_n = 0usize;
    for (n, d, faint) in [
        (1usize, 1u8, true),
        (64, 1, true),
        (65, 1, false),
        (30, 2, true),
    ] {
        // Back to grey first so every case is scored against the same reference.
        analyse(&mut gpu, &bump_frame(w, h, 0, 0));
        let a = analyse(&mut gpu, &bump_frame(w, h, n, d));
        assert_eq!(sad0(&gpu), n as u32 * u32::from(d), "n={n} d={d}");
        assert_eq!(a.dirty_tiles, vec![0], "n={n} d={d}");
        assert_eq!(a.dirty_faint, vec![faint], "n={n} d={d}");
        prev_n = n;
    }
    assert!(prev_n > 0);
}

/// Frame size not a multiple of 32: a change in the partial right and bottom tiles is sent at once.
#[test]
fn change_in_partial_edge_tiles() {
    let (w, h) = (70u32, 40u32); // 3x2 tiles; x 64..70 and y 32..40 are partial
    let mut gpu = GpuFrameProcessor::new(64).expect(NEEDS_GPU);
    let mk = |delta: u8| {
        let mut px = ramp_frame(w, h, 0);
        for (x, y) in [(66u32, 0u32), (0, 36), (68, 36)] {
            px[((y * w + x) * 4 + 2) as usize] = 128 + delta;
        }
        px
    };
    assert_eq!(run(&mut gpu, &mk(0), w, h).len(), 6);
    assert_eq!(run(&mut gpu, &mk(1), w, h), vec![2, 3, 5]);
    assert!(run(&mut gpu, &mk(1), w, h).is_empty());
}

fn dirty_frame(w: u32, h: u32, tiles_dirty: u32, n: u32) -> Vec<u8> {
    let cols = w / 32;
    let mut px = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let t = (y / 32) * cols + x / 32;
            let v = if t < tiles_dirty {
                ((x + y + n * 37) % 251) as u8 // changes every tick
            } else {
                ((x * 3 + y) % 200) as u8 // static
            };
            let o = ((y * w + x) * 4) as usize;
            px[o..o + 4].copy_from_slice(&[v, v ^ 0x55, v.wrapping_mul(3), 255]);
        }
    }
    px
}

/// Across dirty fractions {0,1,5,25,100}% the committed set is exactly the
/// dirty set, and the reference it leaves is consistent with it: replaying the
/// same frame is entirely clean (every committed tile was written, no other
/// tile ever differed). The cost side of the property (time against committed
/// tiles) is `reference_report`.
#[test]
fn committed_tiles_track_dirty_fraction() {
    let (w, h) = (1920u32, 1088u32);
    let tiles = (w / 32) * h.div_ceil(32);
    let mut gpu = GpuFrameProcessor::new(tiles + 8).expect(NEEDS_GPU);
    for pct in [0u32, 1, 5, 25, 100] {
        let want = (tiles * pct).div_ceil(100);
        run(&mut gpu, &dirty_frame(w, h, 0, 0), w, h);
        let d = run(&mut gpu, &dirty_frame(w, h, want, 1), w, h);
        assert_eq!(d.len() as u32, want, "{pct}%");
        // The same frame again is entirely clean: the committed tiles were
        // written to the reference, the others never differed.
        assert!(run(&mut gpu, &dirty_frame(w, h, want, 1), w, h).is_empty());
        // Reverting to the original content differs from the committed
        // reference in exactly the committed tiles: dirty again. If a commit
        // had not written the reference, the reference would still be the
        // original and this would be empty.
        let back = run(&mut gpu, &dirty_frame(w, h, 0, 0), w, h);
        assert_eq!(back.len() as u32, want, "{pct}% revert");
    }
}

/// Per-frame wall time at several dirty fractions. A measurement, not a gate.
/// `gf-gpu-run cargo test -p ghostframe-lib --lib reference_report -- --ignored --nocapture`
#[test]
#[ignore]
fn reference_report() {
    for (label, w, h) in [("1080p", 1920u32, 1088u32), ("4K", 3840, 2160)] {
        let tiles = (w / 32) * h.div_ceil(32);
        let mut gpu = GpuFrameProcessor::new(tiles + 8).expect(NEEDS_GPU);
        for pct in [0u32, 1, 5, 25, 100] {
            let want = (tiles * pct).div_ceil(100);
            let frames: Vec<Vec<u8>> = (0..12).map(|n| dirty_frame(w, h, want, n + 1)).collect();
            run(&mut gpu, &dirty_frame(w, h, 0, 0), w, h);
            let mut t = Vec::new();
            for f in &frames {
                let t0 = Instant::now();
                let d = run(&mut gpu, f, w, h);
                t.push(t0.elapsed().as_secs_f64() * 1e3);
                assert_eq!(d.len() as u32, want);
            }
            t.drain(..2);
            t.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "REF {label} dirty={pct}% tiles={want} median_ms={:.3} min_ms={:.3}",
                t[t.len() / 2],
                t[0]
            );
        }
    }
}

// ---- issue 469: a still screen must end exact ------------------------------

const W469: u32 = 128;
const H469: u32 = 64;

fn dark_frame() -> Vec<u8> {
    let mut px = vec![20u8; (W469 * H469 * 4) as usize];
    for p in px.chunks_exact_mut(4) {
        p[3] = 255;
    }
    px
}

fn put(px: &mut [u8], x: u32, y: u32, ch: usize, v: i32) {
    let o = ((y * W469 + x) * 4) as usize + ch;
    px[o] = (i32::from(px[o]) + v).clamp(0, 255) as u8;
}

/// Replays `frames` through the real compare, then `still` identical ticks of the last frame, and
/// models the client as "a tile's pixels are replaced by the current frame's when the tile is
/// reported dirty". Returns `(max per-channel error, wrong pixels)` of that model against the last
/// frame. (Damage always covers every changed pixel in the issue, so the compare is the only gate.)
fn residue(frames: &[Vec<u8>], still: u32) -> (u8, usize) {
    let mut gpu = GpuFrameProcessor::new(64).expect(NEEDS_GPU);
    let mut client = frames[0].clone();
    run(&mut gpu, &frames[0], W469, H469);
    let last = frames.last().unwrap();
    let seq = frames[1..]
        .iter()
        .chain(std::iter::repeat_n(last, still as usize));
    for f in seq {
        for t in run(&mut gpu, f, W469, H469) {
            let (tx, ty) = ((t % (W469 / 32)) * 32, (t / (W469 / 32)) * 32);
            for y in ty..(ty + 32).min(H469) {
                let o = ((y * W469 + tx) * 4) as usize;
                let n = (32.min(W469 - tx) * 4) as usize;
                client[o..o + n].copy_from_slice(&f[o..o + n]);
            }
        }
    }
    let mut max = 0u8;
    let mut wrong = 0usize;
    for (c, l) in client.chunks_exact(4).zip(last.chunks_exact(4)) {
        let e = (0..3).map(|i| c[i].abs_diff(l[i])).max().unwrap();
        max = max.max(e);
        wrong += usize::from(e > 0);
    }
    (max, wrong)
}

/// #469. What stayed wrong on a screen that is still before the compare was exact: every case ends with 60 unchanged ticks, and the
/// client must then equal the last frame. Prints the residue of each case (`--nocapture`).
#[test]
fn issue_469_a_still_screen_ends_exact() {
    let mut cases: Vec<(String, (u8, usize))> = Vec::new();
    // One pixel, one channel, by d levels (a pointer-shadow tail is a handful of these).
    for d in [1, 2, 3, 10, 40, 63, 64, 65] {
        let mut b = dark_frame();
        put(&mut b, 5, 5, 0, d);
        cases.push((format!("1 px R+{d}"), residue(&[dark_frame(), b], 60)));
    }
    // A whole tile, every pixel one channel up by d (a 1-step gradient / theme tweak).
    for d in [1, 2, 3] {
        let mut b = dark_frame();
        for y in 0..32 {
            for x in 0..32 {
                put(&mut b, x, y, 0, d);
            }
        }
        cases.push((format!("whole tile R+{d}"), residue(&[dark_frame(), b], 60)));
    }
    // The whole screen one level up in R: invisible to the old truncating score.
    {
        let mut b = dark_frame();
        for y in 0..H469 {
            for x in 0..W469 {
                put(&mut b, x, y, 0, 1);
            }
        }
        cases.push(("whole screen R+1".into(), residue(&[dark_frame(), b], 60)));
    }
    // A cursor fading in: 5 pixels, +1 a frame for 10 frames (the sum, 50, never reaches 64).
    {
        let mut fr = vec![dark_frame()];
        for step in 1..=10 {
            let mut b = dark_frame();
            for x in 0..5 {
                put(&mut b, 8 + x, 8, 0, step);
            }
            fr.push(b);
        }
        cases.push(("fade 5 px, 10 frames of +1".into(), residue(&fr, 60)));
    }
    // A soft shadow tail (peak 14) centred on a tile corner: each of the four tiles sees a few
    // faint pixels.
    {
        let mut b = dark_frame();
        for y in 24..40u32 {
            for x in 24..40u32 {
                let r2 = ((x as f32 - 31.5).powi(2) + (y as f32 - 31.5).powi(2)) / 16.0;
                let v = (14.0 * (-r2).exp()).round() as i32;
                put(&mut b, x, y, 0, v);
            }
        }
        cases.push((
            "soft patch peak 14 on a 4-tile corner".into(),
            residue(&[dark_frame(), b], 60),
        ));
    }
    let mut bad = Vec::new();
    for (name, (max, wrong)) in &cases {
        println!("issue469 {name:<42} max_err={max:<3} wrong_px={wrong}");
        if *wrong > 0 {
            bad.push(name.clone());
        }
    }
    assert!(
        bad.is_empty(),
        "client != screen after 60 still ticks: {bad:?}"
    );
}
