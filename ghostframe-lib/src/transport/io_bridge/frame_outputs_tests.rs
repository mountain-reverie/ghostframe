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

/// `px` (tight `W` x `H` BGRA) laid out at `stride`, the bytes between the
/// rows set to `0xEE`.
#[cfg(not(feature = "cdf53-diag"))]
fn strided(px: &[u8], stride: u32) -> Vec<u8> {
    let mut bytes = vec![0xEE; (stride * H) as usize];
    for y in 0..H as usize {
        let (from, to) = (y * (W * 4) as usize, y * stride as usize);
        bytes[to..to + (W * 4) as usize].copy_from_slice(&px[from..from + (W * 4) as usize]);
    }
    bytes
}

/// The fallback tiles of a `finish_tile`, by flat index, sorted.
#[cfg(not(feature = "cdf53-diag"))]
fn fallback_by_tile(out: &super::frame_backend::TileOut) -> Vec<(u32, Cdf53Encoded)> {
    let mut v: Vec<(u32, Cdf53Encoded)> = out
        .cdf53_fallback
        .iter()
        .map(|((x, y), e)| (y * COLS + x, e.clone()))
        .collect();
    v.sort_by_key(|(t, _)| *t);
    v
}

/// The PalRle index of each tile of the compact list, by flat index, sorted:
/// the GPU fills the list in no fixed order.
#[cfg(not(feature = "cdf53-diag"))]
fn palrle_index_by_tile(out: &super::frame_backend::TileOut) -> Vec<(u32, Vec<u8>)> {
    let list = &out.palrle.compact_list;
    if list.is_empty() {
        return Vec::new();
    }
    assert_eq!(out.palrle.index.len() % list.len(), 0);
    let per_tile = out.palrle.index.len() / list.len();
    let mut v: Vec<(u32, Vec<u8>)> = list
        .iter()
        .zip(out.palrle.index.chunks(per_tile.max(1)))
        .map(|(&t, index)| (t, index.to_vec()))
        .collect();
    v.sort_by_key(|(t, _)| *t);
    v
}

/// A dma-buf frame the GPU imported stays on the GPU: the tile path copies no
/// byte of it to the CPU, in its finish or when the loop commits it. Its
/// fallback tiles are encoded from the image the processor keeps, and they,
/// with the dirty list and the PalRle inputs, are what the same pixels
/// submitted as CPU pixels produce, byte for byte. The producer draws over
/// its buffer as soon as the frame is finished. A frame whose image was given
/// up before its finish is read back as before. Needs a Vulkan GPU, which CI
/// has not: it skips the `dmabuf_real_` prefix.
#[cfg(not(feature = "cdf53-diag"))]
#[test]
fn dmabuf_real_finish_tile_leaves_an_imported_frame_on_the_gpu() {
    use super::frame_backend::{Control, PixelSource};
    const STRIDE: u32 = W * 4 + 64;
    let _gpu = crate::gpu_test_lock::lock();
    let _readback = crate::capture::dmabuf::serial_for_tests();
    let mut b = backend();
    // The same frames as CPU pixels, through another backend.
    let mut cpu = backend();
    let buffer =
        crate::capture::gpu_pipeline::ProducerBuffer::new(b.processor_mut(), (STRIDE * H) as usize);
    let oracle = |px: &[u8], tiles: &[u32]| -> Vec<(u32, Cdf53Encoded)> {
        tiles
            .iter()
            .map(|&t| (t, Cdf53Encoded::of_tile(&tile_of(px, t))))
            .collect()
    };
    let scribble = vec![0x5A; (STRIDE * H) as usize];
    let mut frames = 0;
    let mut finish = |b: &mut GpuBackend,
                      cpu: &mut GpuBackend,
                      px: &[u8],
                      fallback: &[(u32, u32)],
                      forget: bool| {
        let req = TileRequest {
            cols: COLS,
            rows: ROWS,
            escalation: &[],
            fallback,
        };
        buffer.draw(&strided(px, STRIDE));
        let f = real_dmabuf_submission(&buffer, (W, H, STRIDE));
        let analysed = b
            .analyse(&f, &[], false)
            .expect("analyse the dma-buf frame");
        assert_eq!(
            b.processor_mut().last_ingest_tier(),
            Some(crate::capture::gpu_pipeline::IngestTier::DmabufBuffer),
            "premise: the frame went through the GPU import"
        );
        if forget {
            b.apply(Control::ForgetDamage);
        }
        let before = b.dmabuf_readback_stats();
        let out = b.finish_tile(&f, &req);
        let after = b.dmabuf_readback_stats();
        frames += 1;
        assert_eq!(after.frames, frames, "every dma-buf frame is counted");
        assert_eq!(
            after.frame_bytes - before.frame_bytes,
            u64::from(STRIDE * H)
        );
        // The library is done with the buffer: its producer draws again.
        drop(f);
        buffer.draw(&scribble);

        let p = submission(px);
        let cpu_analysed = cpu.analyse(&p, &[], false).expect("analyse the pixels");
        assert_eq!(analysed.dirty_tiles, cpu_analysed.dirty_tiles);
        let cpu_out = cpu.finish_tile(&p, &req);
        assert_eq!(dirty_by_tile(&out), dirty_by_tile(&cpu_out), "dirty list");
        assert_eq!(fallback_by_tile(&out), fallback_by_tile(&cpu_out));
        assert_eq!(palrle_index_by_tile(&out), palrle_index_by_tile(&cpu_out));
        (
            out,
            analysed.dirty_tiles,
            after.copied_bytes - before.copied_bytes,
        )
    };

    // Frame 1: every tile dirty, and noise, so the frame's own compact list
    // holds them all and there is no fallback tile to encode.
    let px1 = pixels(1);
    let (out1, dirty1, copied1) = finish(&mut b, &mut cpu, &px1, &[], false);
    assert_eq!(dirty1.len(), (COLS * ROWS) as usize, "premise: all dirty");
    assert!(matches!(out1.pixels, Ok(PixelSource::Gpu)));
    assert_eq!(copied1, 0, "no byte of frame 1 was copied to the CPU");

    // What the loop asks for when it commits: by coordinate, from the image.
    assert_eq!(
        b.encode_cdf53_frame_tiles(&[(1, 1), (3, 2), (0, 0)])
            .expect("frame tiles"),
        oracle(&px1, &[5, 11, 0])
            .into_iter()
            .map(|(_, e)| e)
            .collect::<Vec<_>>(),
        "tiles of the frame just finished, though its buffer was drawn over"
    );
    assert!(
        b.encode_cdf53_frame_tiles(&[(COLS, 0)]).is_err(),
        "a tile off the grid is refused, not read from the next row"
    );

    // Frame 2: two tiles change, to one colour each, which the compact list
    // leaves out. One of them and an unchanged tile are fallback tiles.
    let mut px2 = px1.clone();
    for (idx, color) in [(5u32, [1u8, 2, 3, 4]), (10, [250, 0, 9, 0xFF])] {
        let (x0, y0) = ((idx % COLS) * 32, (idx / COLS) * 32);
        for y in y0..y0 + 32 {
            for x in x0..x0 + 32 {
                let at = ((y * W + x) * 4) as usize;
                px2[at..at + 4].copy_from_slice(&color);
            }
        }
    }
    let (out2, mut dirty2, copied2) = finish(&mut b, &mut cpu, &px2, &[(2, 0), (1, 1)], false);
    dirty2.sort_unstable();
    assert_eq!(dirty2, [5, 10], "premise: two tiles changed");
    assert!(matches!(out2.pixels, Ok(PixelSource::Gpu)));
    assert_eq!(copied2, 0, "no byte of frame 2 was copied to the CPU");
    assert_eq!(fallback_by_tile(&out2), oracle(&px2, &[2, 5]));

    // Frame 3: its image is given up before the finish, so it is read back
    // as a frame the GPU could not import is, and encodes the same.
    let px3 = pixels(3);
    let (out3, dirty3, copied3) = finish(&mut b, &mut cpu, &px3, &[(2, 0)], true);
    assert!(matches!(out3.pixels, Ok(PixelSource::Readback(_))));
    assert!(copied3 > 0 && !dirty3.is_empty());
    assert!(
        b.encode_cdf53_frame_tiles(&[(0, 0)]).is_err(),
        "no image of a frame that was read back"
    );
    buffer.destroy(b.processor_mut());
}

/// A refused record of a frame left on the GPU: its tile, and no other, is
/// read back and encoded again on the CPU, and takes its place in the list.
/// It is read from the image the GPU keeps, not through a mapping of the
/// dma-buf: the test draws over the dma-buf before the finish, and the tiles
/// are still the frame's.
#[cfg(not(feature = "cdf53-diag"))]
#[test]
fn dmabuf_real_a_refused_record_of_a_frame_on_the_gpu_reads_back_its_tile_only() {
    use super::frame_backend::PixelSource;
    const STRIDE: u32 = W * 4 + 64;
    const TILE: u64 = 32 * 32 * 4;
    let _gpu = crate::gpu_test_lock::lock();
    let _readback = crate::capture::dmabuf::serial_for_tests();
    let mut b = backend();
    let buffer =
        crate::capture::gpu_pipeline::ProducerBuffer::new(b.processor_mut(), (STRIDE * H) as usize);
    let px = pixels(6);
    buffer.draw(&strided(&px, STRIDE));
    let f = real_dmabuf_submission(&buffer, (W, H, STRIDE));
    let analysed = b.analyse(&f, &[0, 1, 2], false).expect("analyse");
    assert!(
        analysed.dirty_tiles.len() >= 3,
        "premise: the first frame lists tiles"
    );
    b.processor_mut().refuse_cdf53_dirty_record(1);
    b.processor_mut().refuse_cdf53_escalation_record(2);
    let slots = [stranded(0), stranded(1), stranded(2)];
    buffer.draw(&vec![0x5A; (STRIDE * H) as usize]);
    let out = b.finish_tile(&f, &request(&slots));
    assert_eq!(
        b.refused_record_frames(),
        1,
        "the refusals reached finish_tile"
    );
    assert!(matches!(out.pixels, Ok(PixelSource::Gpu)));
    let stats = b.dmabuf_readback_stats();
    assert_eq!(
        stats.copied_bytes,
        2 * TILE,
        "the tiles of the two refused records alone were read back, not the {} dirty ones",
        analysed.dirty_tiles.len()
    );
    let got = dirty_by_tile(&out);
    assert!(got.len() >= 3, "premise: the frame lists tiles");
    for (tile, e) in &got {
        assert_eq!(
            e,
            &Cdf53Encoded::of_tile(&tile_of(&px, *tile)),
            "tile {tile}"
        );
    }
    for (slot, idx) in [0u32, 1, 2].into_iter().enumerate() {
        let got = out.cdf53_escalation[slot]
            .as_ref()
            .unwrap_or_else(|| panic!("slot {slot} has an encoding"));
        assert_eq!(
            got,
            &Cdf53Encoded::of_tile(&tile_of(&px, idx)),
            "slot {slot}"
        );
    }
    drop(f);
    buffer.destroy(b.processor_mut());
}

/// Run one submission through the loop and the frame worker, as
/// `begin_gpu_frame` does once a client is connected, until it is committed.
#[cfg(not(feature = "cdf53-diag"))]
async fn through_the_loop(bridge: &mut super::IoBridge, frame: FrameSubmission) {
    bridge.frame_path.frame_seq += 1;
    let seq = bridge.frame_path.frame_seq;
    let candidates = bridge.collect_escalation_candidates();
    bridge.start_analysis(frame, seq, 1200, candidates, 0);
    while bridge.frame_path.in_flight.is_some() {
        let rx = &mut bridge.frame_path.frame_pipeline.as_mut().unwrap().rx;
        let msg = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("the worker answered within 10 s")
            .expect("the worker is alive");
        bridge.on_frame_worker_message(msg);
    }
}

/// The image of a dma-buf frame left on the GPU lives from the frame's
/// analysis until the loop has committed the frame, whatever the tile states,
/// and past that only while a tile may still be encoded from it.
///
/// The frame here has no lossy tile: every tile is one colour. One of them
/// (a single white pixel, the colour the analysis cannot name) has no encoder
/// left when the frame commits, so the loop asks the worker for it by
/// coordinate then, after the frame's finish and after the producer has drawn
/// over its buffer: what is queued for it is the CPU encoding of the frame's
/// tile, byte for byte. That tile is then in CDF 5/3 refinement, so the image
/// stays; once its passes are acknowledged the next tick frees the image, the
/// worker has none to encode from, and the ticks go on. A frame that leaves
/// no such tile loses its image as soon as it is committed.
#[cfg(not(feature = "cdf53-diag"))]
#[tokio::test]
async fn dmabuf_real_the_image_of_a_frame_lives_until_the_loop_has_committed_it() {
    use crate::tile::CodecState;
    const FW: u32 = 97;
    const FH: u32 = 65;
    const STRIDE: u32 = FW * 4 + 20;
    const TCOLS: u32 = 4;
    const CORNER: (u32, u32) = (3, 2);
    let grid = crate::tile::TileGrid::new(FW, FH);
    // The buffer is the producer's: made on a device of its own, so that the
    // backend, which moves to the worker thread, owns nothing of it.
    let producer = GpuFrameProcessor::new(256).expect("the producer's Vulkan device");
    let buffer =
        crate::capture::gpu_pipeline::ProducerBuffer::new(&producer, (STRIDE * FH) as usize);
    let drawn = |corner: [u8; 4]| -> Vec<u8> {
        let mut bytes = vec![0xEE; (STRIDE * FH) as usize];
        for y in 0..FH {
            for x in 0..FW {
                let idx = (y / 32) * TCOLS + x / 32;
                let px = if (x / 32, y / 32) == CORNER {
                    corner
                } else {
                    [(idx * 17 + 1) as u8, (idx * 29 + 3) as u8, idx as u8, 255]
                };
                let at = (y * STRIDE + x * 4) as usize;
                bytes[at..at + 4].copy_from_slice(&px);
            }
        }
        bytes
    };
    let tick = |timestamp_us: u32| FrameSubmission {
        width: FW,
        height: FH,
        stride: FW * 4,
        pixels: Vec::new().into(),
        dmabuf_fd: None,
        timestamp_us,
        content: Content::Unchanged,
        damage: FrameDamage::Unknown,
        capture_done_ns: 0,
    };

    let (ours, _peer) = tokio::net::UnixStream::pair().expect("pair");
    let server = crate::QuicServer::new().expect("server");
    let (_tx, rx) = tokio::sync::mpsc::channel(1);
    let mut bridge = super::IoBridge::new_with_frames_for_test(ours, server, rx);
    bridge.set_frame_backend(Box::new(backend()));
    bridge.hooks.test.test_commit_dg_size = Some(1200);
    // The worker's answer to "encode tile 0 of the frame you keep".
    let ask = |bridge: &super::IoBridge| {
        bridge
            .frame_path
            .frame_pipeline
            .as_ref()
            .unwrap()
            .encode_cdf53_frame_tiles(&[(0, 0)])
    };
    let state = |bridge: &super::IoBridge, (x, y): (u32, u32)| {
        bridge.tile.metrics_tracker.get(x, y).codec_state
    };

    // A frame whose corner tile the analysis cannot name the colour of.
    let bytes = drawn([0xFF; 4]);
    buffer.draw(&bytes);
    let mut frame = real_dmabuf_submission(&buffer, (FW, FH, STRIDE));
    frame.timestamp_us = 1_000_000;
    through_the_loop(&mut bridge, frame).await;
    // The producer has its buffer back.
    buffer.draw(&vec![0x5A; bytes.len()]);
    for idx in 0..TCOLS * 3 {
        let xy = (idx % TCOLS, idx / TCOLS);
        if xy == CORNER {
            assert!(
                matches!(state(&bridge, xy), CodecState::Cdf53 { .. }),
                "the corner tile went out as CDF 5/3: {:?}",
                state(&bridge, xy)
            );
        } else {
            assert_eq!(state(&bridge, xy), CodecState::Solid, "tile {idx}");
        }
    }
    // Its passes, wherever the dispatch left them: sent (the emitter's cache
    // of datagrams, header stripped) or still queued.
    let (cx, cy) = (CORNER.0 as u8, CORNER.1 as u8);
    let queued: Vec<(u8, Vec<u8>)> = {
        use crate::transport::reliable_emitter::EmitKey;
        let seq = bridge.frame_path.frame_seq | super::TILE_DATAGRAM_FLAG;
        let sent = (0..crate::encoder::cdf53::CDF53_PASS_COUNT as u8).filter_map(|p| {
            let entry = bridge
                .wire
                .reliable_emitter
                .cache
                .get(&EmitKey::new(seq, cx, cy, p))?;
            Some((p, entry.datagram[24..].to_vec()))
        });
        let mut v: Vec<(u8, Vec<u8>)> = bridge
            .tile
            .scheduler
            .refinement_peek_for_test()
            .into_iter()
            .chain(bridge.tile.scheduler.peek_for_test())
            .filter(|w| (w.tile_x, w.tile_y) == (cx, cy))
            .map(|w| (w.pass_idx, w.payload))
            .chain(sent)
            .collect();
        v.sort();
        v
    };
    let want = Cdf53Encoded::of_tile(&grid.extract_tile(&bytes, STRIDE, CORNER.0, CORNER.1));
    assert_eq!(
        queued, want.passes,
        "the tile encoded at commit is the frame's, byte for byte"
    );
    assert_eq!(
        bridge
            .frame_path
            .frame_pipeline
            .as_ref()
            .unwrap()
            .encode_requests(),
        1,
        "premise: the loop asked the worker for it while committing"
    );
    // In refinement: it may have to be encoded again, so the image stays.
    assert!(bridge.screen_may_be_read());
    assert!(bridge.frame_path.screen_kept);
    assert_eq!(bridge.frame_path.screen_releases, 0);
    assert_eq!(
        ask(&bridge).expect("the image is held"),
        vec![Cdf53Encoded::of_tile(
            &grid.extract_tile(&bytes, STRIDE, 0, 0)
        )],
        "and is the frame, not the buffer drawn over since"
    );

    // An idle tick changes nothing of that: the worker says it still holds
    // the image.
    through_the_loop(&mut bridge, tick(2_000_000)).await;
    assert!(bridge.frame_path.screen_kept);
    assert_eq!(bridge.frame_path.screen_releases, 0);

    // The client acknowledges every pass: the next tick sees the tile whole
    // and nothing is left that could read the image.
    let CodecState::Cdf53 { present_passes, .. } = state(&bridge, CORNER) else {
        unreachable!("checked above");
    };
    let generation = bridge.tile.scheduler.generation_for(cx, cy);
    for p in (0..16u8).filter(|p| present_passes & (1 << p) != 0) {
        bridge
            .tile
            .scheduler
            .record_cdf53_ack(cx, cy, generation, p);
    }
    through_the_loop(&mut bridge, tick(3_000_000)).await;
    assert_eq!(state(&bridge, CORNER), CodecState::PixelPerfect);
    assert!(!bridge.screen_may_be_read());
    assert!(!bridge.frame_path.screen_kept);
    assert_eq!(bridge.frame_path.screen_releases, 1);
    // The next tick is applied, and the worker says it ran with no image.
    let before = bridge.frame_path.unchanged_ticks;
    through_the_loop(&mut bridge, tick(4_000_000)).await;
    assert_eq!(
        bridge.frame_path.unchanged_ticks,
        before + 1,
        "still ticking"
    );
    assert_eq!(bridge.frame_path.unchanged_ticks_no_screen, 1);
    assert_eq!(bridge.frame_path.unchanged_ticks_refused, 0);

    // A frame that leaves no tile to encode later: its image goes with its commit.
    let bytes = drawn([0x10, 0x20, 0x30, 0x00]);
    buffer.draw(&bytes);
    let mut frame = real_dmabuf_submission(&buffer, (FW, FH, STRIDE));
    frame.timestamp_us = 9_000_000;
    through_the_loop(&mut bridge, frame).await;
    assert_eq!(state(&bridge, CORNER), CodecState::Solid);
    assert!(!bridge.screen_may_be_read());
    assert!(!bridge.frame_path.screen_kept);
    assert_eq!(bridge.frame_path.screen_releases, 2);
    assert!(
        ask(&bridge).is_err(),
        "freed as soon as the frame was committed"
    );

    drop(bridge);
    buffer.destroy(&producer);
}
