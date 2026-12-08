// SPDX-License-Identifier: AGPL-3.0-or-later
//! `GpuBackend::finish_tile` reads the GPU's CDF 5/3 records through the
//! processor's `FrameOutputs` view: a slot the GPU did not dispatch this
//! frame is never decoded, because its buffers still hold the previous frame's
//! record; and a record the checks refuse is encoded again, on the CPU, as a new tile.
//!
//! GPU tests: they fail rather than skip without a Vulkan device, and carry
//! the `gpu_backend_pre_encodes_` or `gpu_backend_reencodes_` prefix CI skips
//! by name.

use super::frame_backend::Cdf53Encoded;
use super::frame_backend::{EscalationSlot, FrameBackend, GpuBackend, TileRequest};
use crate::capture::gpu_pipeline::GpuFrameProcessor;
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

/// The CPU encoding of tile `idx` of `px`: what the GPU's escalation encode
/// must have produced for a slot dispatched for it.
fn expected(px: &[u8], idx: u32) -> (u16, Vec<(u8, Vec<u8>)>) {
    let e = Cdf53Encoded::of_tile(&tile_of(px, idx));
    (e.present_passes, e.passes)
}

fn tile_of(px: &[u8], idx: u32) -> Vec<u8> {
    let grid = crate::tile::TileGrid::new(W, H);
    grid.extract_tile(px, W * 4, idx % COLS, idx / COLS)
}

/// Frame 1 dispatches three candidates, frame 2 two others: the two slots of
/// frame 2 carry frame 2's tiles, not what frame 1 left in those slots. (The
/// slot frame 2 did not dispatch is the next test's.)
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

/// A slot the frame did not dispatch holds the previous frame's coefficients
/// (here frame 1's third candidate), and `finish_tile` must not encode them:
/// that slot comes back `None`. A debug build stops earlier, on the assert the
/// test above pins, so this one runs only where debug assertions are off
/// (`CARGO_PROFILE_DEV_DEBUG_ASSERTIONS=false`, or `--release`).
#[cfg(not(debug_assertions))]
#[test]
fn gpu_backend_pre_encodes_nothing_for_a_slot_the_gpu_did_not_dispatch() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let (px1, px2) = (pixels(1), pixels(2));
    let f1 = submission(&px1);
    b.analyse(&f1, &[0, 1, 2], false).expect("analyse 1");
    let slots1 = [stranded(0), stranded(1), stranded(2)];
    let _ = b.finish_tile(
        &f1,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &slots1,
            fallback: &[],
        },
    );
    // Frame 2 dispatches two; the third buffer slot still holds frame 1's tile 2.
    let f2 = submission(&px2);
    b.analyse(&f2, &[5, 7], false).expect("analyse 2");
    let slots2 = [stranded(5), stranded(7), stranded(2)];
    let out = b.finish_tile(
        &f2,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &slots2,
            fallback: &[],
        },
    );
    assert_eq!(out.cdf53_escalation.len(), 3);
    assert!(out.cdf53_escalation[0].is_some() && out.cdf53_escalation[1].is_some());
    assert!(
        out.cdf53_escalation[2].is_none(),
        "the undispatched slot must not hand back the previous frame's data"
    );
}

// -- A refused record becomes a new tile ---------------------------------

fn request<'a>(escalation: &'a [EscalationSlot]) -> TileRequest<'a> {
    TileRequest {
        cols: COLS,
        rows: ROWS,
        escalation,
        fallback: &[],
    }
}

/// A frame with nothing changed: no pixels, as the loop sends an idle tick.
fn unchanged() -> FrameSubmission {
    FrameSubmission {
        width: W,
        height: H,
        stride: W * 4,
        pixels: Vec::new().into(),
        dmabuf_fd: None,
        timestamp_us: 0,
        content: Content::Unchanged,
        damage: FrameDamage::Unknown,
        capture_done_ns: 0,
    }
}

/// The tiles of a `finish_tile` dirty list, sorted, each with its encoding.
fn dirty_by_tile(out: &super::frame_backend::TileOut) -> Vec<(u32, Cdf53Encoded)> {
    let mut v: Vec<(u32, Cdf53Encoded)> = out
        .cdf53_dirty
        .iter()
        .map(|t| {
            (
                u32::from(t.tile_y) * COLS + u32::from(t.tile_x),
                t.encoded.clone(),
            )
        })
        .collect();
    v.sort_by_key(|(t, _)| *t);
    v
}

/// A noise frame lists (nearly) every tile. Returns the control: the sorted
/// dirty list a frame with no refusal produces.
fn control_dirty(b: &mut GpuBackend, px: &[u8]) -> Vec<(u32, Cdf53Encoded)> {
    let f = submission(px);
    b.analyse(&f, &[], false).expect("analyse (control)");
    let out = b.finish_tile(&f, &request(&[]));
    assert_eq!(b.refused_record_frames(), 0, "premise: nothing refused");
    let dirty = dirty_by_tile(&out);
    assert!(
        dirty.len() >= 3,
        "premise: a noise frame lists most tiles, got {}",
        dirty.len()
    );
    // Premise: every control encoding is the oracle's.
    for (tile, e) in &dirty {
        assert_eq!(
            e,
            &Cdf53Encoded::of_tile(&tile_of(px, *tile)),
            "tile {tile}"
        );
    }
    dirty
}

/// The dirty tile at compact slot 0 is refused: it is encoded again from this
/// frame's pixels and keeps its place, so the list is the control's list.
#[test]
fn gpu_backend_reencodes_a_dirty_tile_whose_record_was_refused() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let px = pixels(1);
    let control = control_dirty(&mut b, &px);
    // The same pixels again, every tile dirty (the baseline is invalidated).
    b.processor_mut().invalidate_baseline(1);

    let f = submission(&px);
    let analysed = b.analyse(&f, &[], false).expect("analyse");
    assert!(
        analysed.dirty_tiles.len() >= control.len(),
        "premise: the invalidated baseline lists every tile again"
    );
    b.processor_mut().refuse_cdf53_dirty_record(0);
    let out = b.finish_tile(&f, &request(&[]));
    assert_eq!(
        b.refused_record_frames(),
        1,
        "the refusal reached finish_tile"
    );
    let got = dirty_by_tile(&out);
    assert_eq!(
        got.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
        control.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
        "the refused tile stays in the list"
    );
    for (tile, e) in &got {
        assert_eq!(
            e,
            &Cdf53Encoded::of_tile(&tile_of(&px, *tile)),
            "tile {tile}"
        );
    }
}

/// An escalation slot with a refused record, on a frame that carries pixels,
/// is encoded again from them.
#[test]
fn gpu_backend_reencodes_an_escalation_slot_whose_record_was_refused() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let px = pixels(2);
    let f = submission(&px);
    b.analyse(&f, &[0, 1, 2], false).expect("analyse");
    b.processor_mut().refuse_cdf53_escalation_record(1);
    let slots = [stranded(0), stranded(1), stranded(2)];
    let out = b.finish_tile(&f, &request(&slots));
    assert_eq!(
        b.refused_record_frames(),
        1,
        "the refusal reached finish_tile"
    );
    assert_eq!(out.cdf53_escalation.len(), 3);
    for (slot, idx) in [0u32, 1, 2].into_iter().enumerate() {
        let got = out.cdf53_escalation[slot]
            .as_ref()
            .unwrap_or_else(|| panic!("slot {slot} has an encoding"));
        let (present, passes) = expected(&px, idx);
        assert_eq!(
            (got.present_passes, &got.passes),
            (present, &passes),
            "slot {slot}"
        );
    }
}

/// S12. An unchanged tick has no pixels (`PixelSource::Owned(vec![])`), and idle
/// escalation happens on exactly those ticks, so a refused escalation record
/// cannot be encoded again. The slot stays `None`, and the baseline is
/// invalidated so the next frame (which has pixels) repaints.
#[test]
fn gpu_backend_reencodes_leaves_an_escalation_slot_empty_on_an_unchanged_tick() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let px = pixels(3);
    let f1 = submission(&px);
    b.analyse(&f1, &[], false).expect("first frame");
    let _ = b.finish_tile(&f1, &request(&[]));
    // Premise: without an invalidation the same pixels list nothing.
    let a = b.analyse(&f1, &[], false).expect("identical frame");
    assert!(
        a.dirty_tiles.is_empty(),
        "premise: identical pixels, nothing dirty"
    );
    let _ = b.finish_tile(&f1, &request(&[]));

    // The idle tick, with escalation candidates.
    let idle = unchanged();
    b.analyse(&idle, &[0, 1, 2], false).expect("unchanged tick");
    b.processor_mut().refuse_cdf53_escalation_record(1);
    let slots = [stranded(0), stranded(1), stranded(2)];
    let out = b.finish_tile(&idle, &request(&slots));
    assert_eq!(
        b.refused_record_frames(),
        1,
        "premise: the tick dispatched the escalation list and the refusal reached finish_tile"
    );
    assert_eq!(out.cdf53_escalation.len(), 3);
    assert!(
        out.cdf53_escalation[0].is_some(),
        "the other slots are encoded"
    );
    assert!(
        out.cdf53_escalation[1].is_none(),
        "nothing to encode it again from"
    );
    assert!(out.cdf53_escalation[2].is_some());
    assert!(out.cdf53_dirty.is_empty());

    // The baseline was invalidated: the same pixels are dirty everywhere.
    let a = b.analyse(&f1, &[], false).expect("the next frame");
    assert_eq!(
        a.dirty_tiles.len(),
        (COLS * ROWS) as usize,
        "the next frame repaints every tile"
    );
}

/// A shader that gets a tile wrong gets it wrong again: here every dirty record
/// of two frames in a row is refused (what a deterministic shader fault looks
/// like), and every dirty tile is still sent, exactly the CPU encoder's
/// encoding, in both frames. The baseline is not invalidated: the last frame's
/// pixels, sent again, list nothing, so no repaint was scheduled for a tile
/// that would be refused again.
#[test]
fn gpu_backend_reencodes_a_tile_the_gpu_refuses_every_frame() {
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let first = pixels(4);
    let f = submission(&first);
    b.analyse(&f, &[], false).expect("first frame");
    let _ = b.finish_tile(&f, &request(&[]));

    let mut last = first;
    for frame in 1..=2u32 {
        // A frame whose every tile changed.
        last = pixels(4 + frame);
        let f = submission(&last);
        let analysed = b.analyse(&f, &[], false).expect("analyse");
        assert!(
            analysed.dirty_tiles.len() >= 3,
            "premise: the changed frame lists tiles, got {}",
            analysed.dirty_tiles.len()
        );
        for slot in 0..analysed.dirty_tiles.len() {
            b.processor_mut().refuse_cdf53_dirty_record(slot);
        }
        let out = b.finish_tile(&f, &request(&[]));
        assert_eq!(
            b.refused_record_frames(),
            frame,
            "premise: the records of frame {frame} were refused and counted"
        );
        let got = dirty_by_tile(&out);
        let mut listed = analysed.dirty_tiles.clone();
        listed.sort_unstable();
        assert_eq!(
            got.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            listed,
            "frame {frame}: no refused tile is dropped"
        );
        for (tile, e) in &got {
            assert_eq!(
                e,
                &Cdf53Encoded::of_tile(&tile_of(&last, *tile)),
                "frame {frame} tile {tile}"
            );
        }
    }

    // Nothing was invalidated: the same pixels again list nothing.
    let f = submission(&last);
    let a = b.analyse(&f, &[], false).expect("the next frame");
    assert!(
        a.dirty_tiles.is_empty(),
        "no repaint was scheduled: {} tiles dirty",
        a.dirty_tiles.len()
    );
}

/// A descriptor holding `px` (tight `W` x `H` BGRA) at `stride`, the bytes
/// between the rows set to `0xEE`. A memfd, not a dma-buf: the GPU refuses to
/// import it, which leaves the read-back under test as it is for a real one.
fn dmabuf_of(px: &[u8], stride: u32) -> std::os::fd::OwnedFd {
    use std::os::fd::{AsRawFd, FromRawFd};
    let mut bytes = vec![0xEE; (stride * H) as usize];
    for y in 0..H as usize {
        let (from, to) = (y * (W * 4) as usize, y * stride as usize);
        bytes[to..to + (W * 4) as usize].copy_from_slice(&px[from..from + (W * 4) as usize]);
    }
    // SAFETY: plain libc calls; the name is a NUL-terminated literal, the
    // descriptor is owned here once `memfd_create` succeeded, and `pwrite`
    // reads `bytes.len()` bytes from a live vector.
    unsafe {
        let fd = libc::memfd_create(c"gf-tile-readback".as_ptr(), 0);
        assert!(fd >= 0, "memfd_create");
        let fd = std::os::fd::OwnedFd::from_raw_fd(fd);
        let written = libc::pwrite(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len(), 0);
        assert_eq!(written, bytes.len() as isize, "pwrite");
        fd
    }
}

fn dmabuf_submission(px: &[u8], stride: u32) -> FrameSubmission {
    FrameSubmission {
        width: W,
        height: H,
        stride,
        pixels: Vec::new().into(),
        dmabuf_fd: Some(crate::server::DmabufFrame::new(dmabuf_of(px, stride))),
        timestamp_us: 0,
        content: Content::Pixels,
        damage: FrameDamage::Unknown,
        capture_done_ns: 0,
    }
}

/// A dma-buf frame is read back for the tiles the tile path reads, not whole:
/// the first frame for every tile (and no byte of the stride's padding), the
/// next one for its two changed tiles and the fallback tile asked for. What
/// was read is the frame's own pixels. Needs a Vulkan GPU, which CI has not:
/// it skips the `dmabuf_real_` prefix.
#[test]
fn dmabuf_real_finish_tile_reads_back_only_the_tiles_it_reads() {
    use super::frame_backend::PixelSource;
    const STRIDE: u32 = W * 4 + 64;
    const TILE: u64 = 32 * 32 * 4;
    let _gpu = crate::gpu_test_lock::lock();
    let _readback = crate::capture::dmabuf::serial_for_tests();
    let mut b = backend();
    let grid = crate::tile::TileGrid::new(W, H);
    let read_tile = |out: &super::frame_backend::TileOut, idx: u32| match &out.pixels {
        Ok(PixelSource::Readback(rb)) => grid.extract_tile(rb, STRIDE, idx % COLS, idx / COLS),
        _ => panic!("a dma-buf frame is read back"),
    };

    let px1 = pixels(1);
    let f1 = dmabuf_submission(&px1, STRIDE);
    let analysed = b.analyse(&f1, &[], false).expect("analyse 1");
    assert_eq!(
        analysed.dirty_tiles.len(),
        (COLS * ROWS) as usize,
        "premise: the first frame is dirty everywhere"
    );
    let out1 = b.finish_tile(&f1, &request(&[]));
    let first = b.dmabuf_readback_stats();
    assert_eq!(
        (first.frames, first.copied_bytes, first.frame_bytes),
        (1, u64::from(W * 4 * H), u64::from(STRIDE * H)),
    );
    for idx in 0..COLS * ROWS {
        assert_eq!(
            read_tile(&out1, idx),
            tile_of(&px1, idx),
            "frame 1 tile {idx}"
        );
    }
    drop(out1);

    // Tiles 5 and 11 change; tile 2 does not, and is asked for as a fallback.
    let mut px2 = px1.clone();
    let other = pixels(2);
    for idx in [5u32, 11] {
        let (x0, y0) = ((idx % COLS) * 32, (idx / COLS) * 32);
        for y in y0..y0 + 32 {
            let at = ((y * W + x0) * 4) as usize;
            px2[at..at + 128].copy_from_slice(&other[at..at + 128]);
        }
    }
    let f2 = dmabuf_submission(&px2, STRIDE);
    let mut dirty = b.analyse(&f2, &[], false).expect("analyse 2").dirty_tiles;
    dirty.sort_unstable();
    assert_eq!(dirty, [5, 11], "premise: two tiles changed");
    let out2 = b.finish_tile(
        &f2,
        &TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &[],
            fallback: &[(2, 0)],
        },
    );
    let second = b.dmabuf_readback_stats();
    assert_eq!(
        (
            second.frames,
            second.copied_bytes - first.copied_bytes,
            second.frame_bytes - first.frame_bytes
        ),
        (2, 3 * TILE, u64::from(STRIDE * H)),
        "three tiles of the second frame, not the frame"
    );
    for idx in [2u32, 5, 11] {
        assert_eq!(
            read_tile(&out2, idx),
            tile_of(&px2, idx),
            "frame 2 tile {idx}"
        );
    }
    assert_eq!(
        out2.cdf53_fallback,
        vec![((2, 0), Cdf53Encoded::of_tile(&tile_of(&px2, 2)))],
        "the fallback tile is encoded from this frame's pixels"
    );
}

/// A frame the producer drew into `buffer`, submitted as its dma-buf.
fn real_dmabuf_submission(
    buffer: &crate::capture::gpu_pipeline::ProducerBuffer,
    (w, h, stride): (u32, u32, u32),
) -> FrameSubmission {
    FrameSubmission {
        width: w,
        height: h,
        stride,
        pixels: Vec::new().into(),
        dmabuf_fd: Some(crate::server::DmabufFrame::new(
            buffer.fd.try_clone().expect("dup the dma-buf"),
        )),
        timestamp_us: 0,
        content: Content::Pixels,
        damage: FrameDamage::Unknown,
        capture_done_ns: 0,
    }
}

/// The backend says what it holds of the screen with each analysis, and frees
/// the image of a dma-buf frame when it is told to. With no image the ticks
/// that encode nothing are still applied; one with a tile to encode is
/// refused. An image that was not freed is what a tick's tiles are encoded
/// from, exactly, after the producer has drawn over its buffer. A from-pixels
/// frame leaves nothing to free. Needs a Vulkan GPU, which CI has not: it
/// skips the `dmabuf_real_` prefix.
#[test]
fn dmabuf_real_backend_frees_the_image_of_a_frame_when_told_and_still_ticks() {
    use super::frame_backend::{AnalyseError, PixelSource, ScreenImage};
    let _gpu = crate::gpu_test_lock::lock();
    let _readback = crate::capture::dmabuf::serial_for_tests();
    let mut b = backend();
    let buffer =
        crate::capture::gpu_pipeline::ProducerBuffer::new(b.processor_mut(), (W * 4 * H) as usize);
    let geometry = (W, H, W * 4);
    let px = pixels(4);
    let frame = |b: &mut GpuBackend| {
        buffer.draw(&px);
        let f = real_dmabuf_submission(&buffer, geometry);
        let analysed = b.analyse(&f, &[], false).expect("analyse");
        assert_eq!(
            b.processor_mut().last_ingest_tier(),
            Some(crate::capture::gpu_pipeline::IngestTier::DmabufBuffer),
            "premise: the frame went through the GPU import"
        );
        assert_eq!(
            analysed.screen,
            ScreenImage::Kept,
            "a frame leaves its image"
        );
        let out = b.finish_tile(&f, &request(&[]));
        assert!(out.pixels.is_ok());
        // The producer has its buffer back and draws the next thing into it.
        buffer.draw(&vec![0x5A; px.len()]);
    };

    // No tile left to encode: the image goes, the ticks stay.
    frame(&mut b);
    frame(&mut b);
    assert!(b.processor_mut().dmabuf_screen_is_kept());
    b.release_screen();
    assert!(!b.processor_mut().dmabuf_screen_is_kept(), "freed");
    for tick in 0..3 {
        let analysed = b
            .analyse(&unchanged(), &[], false)
            .unwrap_or_else(|e| panic!("tick {tick} with no image: {e}"));
        assert_eq!(analysed.screen, ScreenImage::Released);
        assert!(analysed.dirty_tiles.is_empty());
        let out = b.finish_tile(&unchanged(), &request(&[]));
        assert!(matches!(out.pixels, Ok(PixelSource::Owned(ref v)) if v.is_empty()));
        assert!(out.cdf53_dirty.is_empty() && out.palrle.compact_list.is_empty());
        assert!(!b.processor_mut().dmabuf_screen_is_kept());
    }
    assert!(
        matches!(
            b.analyse(&unchanged(), &[5], false),
            Err(AnalyseError::Refused(_))
        ),
        "a tile to encode and no image: the producer is asked for the frame"
    );

    // A tile may still be encoded: the image stays until it has been.
    frame(&mut b);
    for tick in 0..2 {
        let analysed = b.analyse(&unchanged(), &[], false).expect("idle tick");
        assert_eq!(analysed.screen, ScreenImage::Kept, "tick {tick}");
        b.finish_tile(&unchanged(), &request(&[]));
    }
    let slots = [stranded(5), stranded(10)];
    let analysed = b.analyse(&unchanged(), &[5, 10], false).expect("tick");
    assert_eq!(analysed.screen, ScreenImage::Kept);
    let out = b.finish_tile(&unchanged(), &request(&slots));
    for (slot, idx) in [5u32, 10].into_iter().enumerate() {
        let got = out.cdf53_escalation[slot].as_ref().expect("encoded");
        assert_eq!(
            (got.present_passes, got.passes.clone()),
            expected(&px, idx),
            "tile {idx} is encoded from the frame, not from the drawn-over buffer"
        );
    }
    b.release_screen();
    assert!(!b.processor_mut().dmabuf_screen_is_kept(), "freed after it");
    b.analyse(&unchanged(), &[], false)
        .expect("and the ticks go on");
    b.finish_tile(&unchanged(), &request(&[]));

    // The upload image of the from-pixels path is not this call's to free.
    let f = submission(&px);
    assert_eq!(
        b.analyse(&f, &[], false).expect("analyse").screen,
        ScreenImage::Persistent
    );
    b.finish_tile(&f, &request(&[]));
    b.release_screen();
    let analysed = b.analyse(&unchanged(), &[5], false).expect("tick");
    assert_eq!(analysed.screen, ScreenImage::Persistent);
    b.finish_tile(&unchanged(), &request(&[stranded(5)]));
    buffer.destroy(b.processor_mut());
}

/// The colour the tile analysis gives for a uniform tile of a dma-buf frame
/// is the tile's first pixel, byte for byte, the fourth byte included
/// whatever it holds; and it gives one for every uniform tile but the two it
/// cannot name (`solid_color`). So a Solid tile sends the same four bytes
/// whether they are read from the pixels or from the analysis.
///
/// The frame is 97 x 65: its last column of tiles is one pixel wide, its last
/// row one pixel high, and the corner tile a single pixel.
#[test]
fn dmabuf_real_a_solid_tiles_color_in_the_analysis_is_its_first_pixel() {
    use super::frame::solid_color;
    use super::frame_backend::Control;
    const FW: u32 = 97;
    const FH: u32 = 65;
    // Not tight: the bytes between the rows are not pixels.
    const STRIDE: u32 = FW * 4 + 20;
    const TCOLS: u32 = 4;
    const TROWS: u32 = 3;
    const CORNER: u32 = TCOLS * TROWS - 1;
    // Tiles that are not uniform: two colours, and one pixel that differs
    // from the others in its fourth byte only.
    const TWO_COLORS: u32 = 5;
    const ALPHA_ONLY: u32 = 6;
    // Uniform, but of the one value the analysis cannot list.
    const UNLISTED: u32 = 1;
    let _gpu = crate::gpu_test_lock::lock();
    let mut b = backend();
    let grid = crate::tile::TileGrid::new(FW, FH);
    let buffer = crate::capture::gpu_pipeline::ProducerBuffer::new(
        b.processor_mut(),
        (STRIDE * FH) as usize,
    );
    // Every fourth byte differs from tile to tile: 0, 255 and values between.
    let color_of = |idx: u32| -> [u8; 4] {
        [
            (idx * 17 + 1) as u8,
            (idx * 29 + 3) as u8,
            (idx * 5 + 7) as u8,
            [0, 255, 1, 0x80, 0xA5, 0x7F][idx as usize % 6],
        ]
    };
    for (round, corner) in [[0xA5; 4], [0xFF; 4], [0x10, 0x20, 0x30, 0x00]]
        .into_iter()
        .enumerate()
    {
        let mut bytes = vec![0xEE; (STRIDE * FH) as usize];
        for y in 0..FH {
            for x in 0..FW {
                let idx = (y / 32) * TCOLS + x / 32;
                let mut px = match idx {
                    CORNER => corner,
                    UNLISTED => [0xA5; 4],
                    _ => color_of(idx),
                };
                if idx == TWO_COLORS && (x % 32, y % 32) == (31, 31) {
                    px[1] ^= 0x80;
                }
                if idx == ALPHA_ONLY && (x % 32, y % 32) == (7, 9) {
                    px[3] ^= 0x01;
                }
                let at = (y * STRIDE + x * 4) as usize;
                bytes[at..at + 4].copy_from_slice(&px);
            }
        }
        buffer.draw(&bytes);
        b.apply(Control::InvalidateBaseline(0));
        let frame = real_dmabuf_submission(&buffer, (FW, FH, STRIDE));
        let analysed = b.analyse(&frame, &[], false).expect("analyse");
        assert_eq!(
            b.processor_mut().last_ingest_tier(),
            Some(crate::capture::gpu_pipeline::IngestTier::DmabufBuffer),
            "premise: the frame went through the GPU import"
        );
        b.finish_discard();
        assert_eq!(
            analysed.dirty_tiles.len(),
            (TCOLS * TROWS) as usize,
            "premise: every tile is dirty"
        );
        let mut named = Vec::new();
        for (&idx, entry) in analysed.dirty_tiles.iter().zip(&analysed.dirty_analysis) {
            let (x, y) = (idx % TCOLS, idx / TCOLS);
            let in_frame = (FW - x * 32).min(32) * (FH - y * 32).min(32);
            let entry = entry.as_ref().expect("an analysis for a dirty tile");
            if (round, idx) == (0, CORNER) {
                assert_eq!(
                    (entry.count, entry.colors[0], in_frame),
                    (1, u32::MAX, 1),
                    "premise: a single pixel of 0xA5A5A5A5 is listed as white"
                );
            }
            let Some(color) = solid_color(entry, in_frame) else {
                continue;
            };
            assert_eq!(
                color,
                grid.first_pixel(&bytes, STRIDE, x, y),
                "round {round} tile {idx}: the analysis against the first pixel"
            );
            named.push(idx);
        }
        named.sort_unstable();
        // The corner is named only when it is neither of the two values a
        // single-pixel tile lists as white.
        let want: Vec<u32> = (0..TCOLS * TROWS)
            .filter(|idx| ![TWO_COLORS, ALPHA_ONLY, UNLISTED].contains(idx))
            .filter(|&idx| idx != CORNER || round == 2)
            .collect();
        assert_eq!(named, want, "round {round}: the tiles the analysis names");
    }
    buffer.destroy(b.processor_mut());
}
