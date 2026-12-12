// SPDX-License-Identifier: AGPL-3.0-or-later
//! The server GPU's CDF 5/3 encode against the CPU oracle
//! (`cdf53::encode_passes_sparse` of `cdf53::forward`), byte for byte, for each
//! variant: through the fallback entry point `encode_cdf53_tiles_with`, through
//! a frame's own dirty list and escalation list, and at its capacity. Also the
//! start-up self-test's wiring. Needs a Vulkan GPU; CI skips this module by
//! name.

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

/// A processor that encodes with `encoder` and has not run the self-test, or
/// `None` (with a note) for the subgroup variant on a device that cannot run it.
/// Only a device that genuinely cannot is excused: setup downgrades a failed
/// subgroup build to a warning, which a silent skip here would hide.
fn processor_for(max_tiles: u32, encoder: Cdf53Encoder) -> Option<GpuFrameProcessor> {
    let gpu = GpuFrameProcessor::unchecked(max_tiles, encoder).expect(NEEDS_GPU);
    if encoder == Cdf53Encoder::Subgroup && gpu.cdf53_encode_sg.is_none() {
        assert!(
            gpu.cdf53_subgroup_plan.is_none(),
            "the device could run the subgroup variant ({:?}) but its pipeline did not build",
            gpu.cdf53_subgroup_plan
        );
        eprintln!(
            "NOTE: this device has no subgroup CDF 5/3 encode; its frame-level gate is skipped"
        );
        return None;
    }
    Some(gpu)
}

const VARIANTS: [Cdf53Encoder; 2] = [Cdf53Encoder::Workgroup, Cdf53Encoder::Subgroup];

/// Deterministic full-range noise, `w` x `h` BGRA.
fn noise(w: u32, h: u32, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    (0..w * h)
        .flat_map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            [s as u8, (s >> 8) as u8, (s >> 16) as u8, 255]
        })
        .collect()
}

/// Tile `t` of the `w`-wide frame `px` (the frame is a whole number of tiles).
fn tile_at(px: &[u8], w: u32, t: u32) -> Vec<u8> {
    let cols = w / 32;
    let (tx, ty) = (t % cols, t / cols);
    let mut tile = vec![0u8; 4096];
    for r in 0..32u32 {
        let src = (((ty * 32 + r) * w + tx * 32) * 4) as usize;
        tile[(r * 128) as usize..(r * 128 + 128) as usize].copy_from_slice(&px[src..src + 128]);
    }
    tile
}

/// A full noise frame through `process_frame_from_pixels`: the frame's own
/// compact list, an indirect dispatch, every listed slot's record decoded and
/// equal to the CPU encoding of the tile the slot names.
#[test]
fn a_full_noise_frame_matches_on_every_listed_tile() {
    let (w, h) = (1920u32, 1088u32);
    let (cols, rows) = (w / 32, h / 32);
    let px = noise(w, h, 0x2545_F491_4F6C_DD1D);
    for encoder in VARIANTS {
        let Some(mut gpu) = processor_for(cols * rows + 8, encoder) else {
            continue;
        };
        let analysis = gpu
            .process_frame_from_pixels(&px, w, h, w * 4)
            .expect("process_frame_from_pixels");
        let out = gpu.outputs(&analysis).expect("the frame just processed");
        let list = out.cdf53_compact_list();
        let count = list.len();
        // Noise has far more than 16 colours per tile, so nearly every tile is
        // listed. The exact count is the classifier's business; the gate is that
        // every listed tile is exact, and that the list is not tiny.
        assert!(
            count >= (cols * rows) as usize * 9 / 10 && count <= (cols * rows) as usize,
            "{encoder:?}: compact list holds {count} of {} tiles",
            cols * rows
        );
        let bad: Vec<u32> = list
            .iter()
            .enumerate()
            .filter(|&(slot, &t)| {
                out.cdf53_encoded_for(slot) != Some(Ok(Cdf53Encoded::of_tile(&tile_at(&px, w, t))))
            })
            .map(|(_, &t)| t)
            .collect();
        assert!(
            bad.is_empty(),
            "{encoder:?}: {}/{count} listed tiles differ from the CPU encoder, first {:?}",
            bad.len(),
            &bad[..bad.len().min(8)]
        );
    }
}

/// The escalation list (a direct dispatch of its own, its own `Cdf53Out`).
#[test]
fn the_escalation_list_matches_the_cpu_encoder() {
    let (w, h) = (256u32, 128u32);
    let px = noise(w, h, 0x9E37_79B9_7F4A_7C15);
    let candidates = [0u32, 3, 9, 17, 31];
    for encoder in VARIANTS {
        let Some(mut gpu) = processor_for(64, encoder) else {
            continue;
        };
        gpu.set_escalation_candidates(&candidates);
        let analysis = gpu
            .process_frame_from_pixels(&px, w, h, w * 4)
            .expect("process_frame_from_pixels");
        let out = gpu.outputs(&analysis).expect("the frame just processed");
        assert_eq!(
            out.escalation_dispatched(),
            candidates.len(),
            "premise: the frame dispatched the candidates"
        );
        for (slot, &t) in candidates.iter().enumerate() {
            assert_eq!(
                out.escalation_encoded_for(slot),
                Some(Ok(Cdf53Encoded::of_tile(&tile_at(&px, w, t)))),
                "{encoder:?}: escalation slot {slot} (tile {t})"
            );
        }
    }
}

/// With room for about three tiles, eight noise tiles: the shader never writes
/// at or past the capacity it was told, each slot is either exact or refused
/// "no room", and both outcomes happen. `atomicAdd` order across workgroups is
/// unspecified, so which slots win is not assumed.
#[test]
fn the_encoder_never_writes_past_its_capacity() {
    const FILL: u8 = 0xAB;
    let tiles: Vec<Vec<u8>> = (0..8u64).map(|i| noise(32, 32, 0xC0FF_EE00 + i)).collect();
    let refs: Vec<&[u8]> = tiles.iter().map(Vec::as_slice).collect();
    let want: Vec<Cdf53Encoded> = tiles.iter().map(|t| Cdf53Encoded::of_tile(t)).collect();
    // Room for three of the largest tiles (each payload is 4-byte aligned).
    let biggest = want
        .iter()
        .map(|e| {
            e.passes
                .iter()
                .map(|(_, b)| b.len())
                .sum::<usize>()
                .next_multiple_of(4)
        })
        .max()
        .expect("eight tiles");
    let limit = 3 * biggest;
    for encoder in VARIANTS {
        let Some(mut gpu) = processor_for(64, encoder) else {
            continue;
        };
        gpu.cdf53_fallback_out.cap_limit = Some(u32::try_from(limit).expect("small"));
        let total = gpu.cdf53_fallback_out.slots * MAX_TILE_PASSES_PAYLOAD;
        // SAFETY: the payload buffer is a persistent coherent mapping of `total` bytes, no
        // frame is in flight, and `gpu` is borrowed exclusively.
        unsafe { std::ptr::write_bytes(gpu.cdf53_fallback_out.payload.ptr, FILL, total) };
        let result = gpu.encode_cdf53_tiles_with(encoder, &refs);
        // The canary first: it is the property under test, and with the shader's
        // capacity check removed it fails here, ahead of any premise below.
        // SAFETY: `encode_cdf53_tiles_with` returned after waiting for its fence (or failing
        // before the submission, in which case nothing writes), so the GPU is idle and the
        // mapping is live; the slice is the whole payload buffer, read once.
        let payload =
            unsafe { std::slice::from_raw_parts(gpu.cdf53_fallback_out.payload.ptr, total) };
        let first_touched = payload[limit..].iter().position(|&b| b != FILL);
        assert_eq!(
            first_touched, None,
            "{encoder:?}: the shader wrote past its capacity of {limit} bytes"
        );
        assert!(
            result.is_err(),
            "{encoder:?}: premise: tiles that do not fit make the batch fail"
        );
        // SAFETY: as above; nothing writes the mappings meanwhile.
        let records = unsafe { gpu.cdf53_fallback_out.decode(tiles.len(), |i| i as u32) };
        assert_eq!(records.len(), tiles.len());
        let (mut ok, mut refused) = (0, 0);
        for (slot, r) in records.iter().enumerate() {
            match r {
                Ok(e) => {
                    assert_eq!(
                        e, &want[slot],
                        "{encoder:?}: slot {slot} is exact when accepted"
                    );
                    ok += 1;
                }
                Err(RecordError::Status(1)) => refused += 1,
                Err(e) => panic!("{encoder:?}: slot {slot} refused for another reason: {e}"),
            }
        }
        assert!(
            (1..=3).contains(&ok) && refused >= 5 && ok + refused == tiles.len(),
            "{encoder:?}: {ok} accepted, {refused} refused with room for about three"
        );
        // Premise: the fill was not simply never overwritten.
        assert!(
            payload[..limit].iter().any(|&b| b != FILL),
            "{encoder:?}: nothing was written below the limit either"
        );
    }
}

/// A 32x32 tile that looks like text: a light ground with a few dark 2-3 pixel
/// strokes and an anti-aliased edge here and there.
#[cfg(feature = "cdf53-diag")]
fn text_like_tile(seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut t = vec![240u8; 32 * 32 * 4];
    for px in t.chunks_exact_mut(4) {
        px[3] = 255;
    }
    for _ in 0..6 {
        let (x0, y0) = ((rnd() % 28) as usize, (rnd() % 26) as usize);
        let (w, h) = (1 + (rnd() % 3) as usize, 3 + (rnd() % 5) as usize);
        for y in y0..(y0 + h).min(32) {
            for x in x0..(x0 + w).min(32) {
                for c in 0..3 {
                    t[(y * 32 + x) * 4 + c] = 20;
                }
            }
        }
    }
    t
}

/// A 32x32 tile that looks like a photograph: a smooth gradient plus a little
/// noise.
#[cfg(feature = "cdf53-diag")]
fn photo_like_tile(seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut t = vec![0u8; 32 * 32 * 4];
    for i in 0..1024usize {
        let (x, y) = (i % 32, i / 32);
        for c in 0..3usize {
            let base = 40 + (x * 3 + y * 2 + c * 30 + (seed as usize % 64)) % 160;
            t[i * 4 + c] = (base as u64 + rnd() % 6) as u8;
        }
        t[i * 4 + 3] = 255;
    }
    t
}

/// GPU time of the forward stage and of each encode variant over 512 tiles,
/// with timestamps around the same dispatches in one command buffer. Prints the
/// microseconds per tile and the extra the encode costs over the forward alone
/// (acceptance criterion 5). `cargo test --release -p ghostframe-lib --lib
/// --features cdf53-diag cdf53_encode_gpu_time -- --ignored --nocapture
/// --test-threads=1`, under `gf-gpu-run`.
#[test]
#[ignore = "measurement"]
#[cfg(feature = "cdf53-diag")]
fn cdf53_encode_gpu_time() {
    const TILES: u64 = MAX_ESCALATION_PER_FRAME as u64;
    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }
    let mut gpu = GpuFrameProcessor::unchecked(600, Cdf53Encoder::Workgroup).expect(NEEDS_GPU);
    let classes: [(&str, Vec<Vec<u8>>); 4] = [
        (
            "noise",
            (0..TILES)
                .map(|i| cdf53_encode::fixture_tile(6, i))
                .collect(),
        ),
        ("photo", (0..TILES).map(photo_like_tile).collect()),
        ("text", (0..TILES).map(text_like_tile).collect()),
        (
            "mixed",
            (0..TILES)
                .map(|i| match i % 3 {
                    0 => cdf53_encode::fixture_tile(6, i),
                    1 => photo_like_tile(i),
                    _ => text_like_tile(i),
                })
                .collect(),
        ),
    ];
    println!(
        "cdf53 GPU time, {TILES} tiles per dispatch, median of 30 (microseconds per tile; \
         extra = encode - forward):"
    );
    for (name, tiles) in &classes {
        let Some(samples) = gpu.measure_cdf53_gpu_us(tiles, 30).expect("measure") else {
            println!("no valid timestamp bits on this queue family: nothing measured");
            return;
        };
        let per = |f: &dyn Fn(&frame::Cdf53GpuSample) -> f64| {
            median(samples.iter().map(f).collect()) / TILES as f64
        };
        let fwd = per(&|s| s.forward_us);
        let wg = per(&|s| s.encode_wg_us);
        let empty_us = median(samples.iter().map(|s| s.empty_us).collect());
        let sg = samples[0]
            .encode_sg_us
            .map(|_| per(&|s| s.encode_sg_us.expect("every sample has the subgroup time")));
        println!(
            "{name:6} forward {fwd:7.3}  wg {wg:7.3} (extra {:7.3})  sg {} \
             | fixed cost of fill+barriers+empty dispatch: {empty_us:.1} us per frame",
            wg - fwd,
            sg.map_or("n/a".to_string(), |v| format!(
                "{v:7.3} (extra {:7.3})",
                v - fwd
            )),
        );
    }
}
