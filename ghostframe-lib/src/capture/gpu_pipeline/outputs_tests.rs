// SPDX-License-Identifier: AGPL-3.0-or-later
//! The view over a frame's GPU outputs: which analyses a
//! processor still honours, and how far the escalation encodings reach.
//!
//! The first two tests need no GPU. The `dmabuf_real_` ones create a processor
//! and fail rather than skip without a Vulkan device; CI skips that prefix.

use super::cdf53_encode::decode_slot;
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

/// The records, payload and byte counter a correct shader would leave for
/// `encs`, one slot each, slot `k` for tile `tiles[k]`, every payload at a
/// 4-byte aligned offset.
fn pack_slots(encs: &[Cdf53Encoded], tiles: &[u32]) -> (Vec<u32>, Vec<u8>, u32) {
    assert_eq!(encs.len(), tiles.len());
    let mut records = vec![0u32; encs.len() * RECORD_WORDS];
    let mut payload = Vec::new();
    for (slot, enc) in encs.iter().enumerate() {
        let rec = &mut records[slot * RECORD_WORDS..][..RECORD_WORDS];
        let off = payload.len();
        for (p, bytes) in &enc.passes {
            let p = usize::from(*p);
            rec[3 + p / 2] |= (bytes.len() as u32) << (16 * (p % 2));
            payload.extend_from_slice(bytes);
        }
        rec[0] = off as u32;
        rec[1] = (payload.len() - off) as u32;
        rec[2] = u32::from(enc.present_passes);
        rec[10] = tiles[slot];
        payload.resize(payload.len().next_multiple_of(4), 0);
    }
    let used = payload.len() as u32;
    (records, payload, used)
}

/// A slot the GPU did not dispatch holds a previous frame's record, so the
/// view decodes only the slots up to the dispatched count, and never more than
/// the buffer's 512.
#[test]
fn escalation_encodings_stop_at_the_dispatched_count() {
    // Every slot holds its own tile, so a decode from the wrong slot shows.
    let encs: Vec<Cdf53Encoded> = (0..MAX_ESCALATION_PER_FRAME)
        .map(|slot| {
            Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(
                4 + (slot % 4) as u32,
                slot as u64,
            ))
        })
        .collect();
    // Slot k was dispatched for tile 3k + 1.
    let list: Vec<u32> = (0..MAX_ESCALATION_PER_FRAME as u32)
        .map(|k| 3 * k + 1)
        .collect();
    let (records, payload, used) = pack_slots(&encs, &list);
    let view = |dispatched: u32| {
        FrameOutputs::from_backing(
            OutputBacking {
                escalation_records: &records,
                escalation_payload: &payload,
                escalation_used: used,
                escalation_list: &list,
                ..OutputBacking::default()
            },
            0,
            0,
            dispatched,
        )
    };

    let out = view(2);
    assert_eq!(out.escalation_dispatched(), 2);
    for (slot, want) in encs.iter().enumerate().take(2) {
        let e = out
            .escalation_encoded_for(slot)
            .unwrap_or_else(|| panic!("slot {slot} was dispatched"))
            .expect("the record is valid");
        assert_eq!(&e, want, "slot {slot}'s own data");
    }
    // Premise: the records of the slots below are valid, so that `None` is the
    // view's rule and not a refused record.
    for slot in [2, 3, 511] {
        assert!(
            decode_slot(&records, &payload, used, slot, list[slot]).is_some_and(|r| r.is_ok()),
            "slot {slot}'s record is valid"
        );
    }
    for slot in [2, 3, 511, 512, 513, usize::MAX] {
        assert!(
            out.escalation_encoded_for(slot).is_none(),
            "slot {slot} was not dispatched"
        );
    }

    // A count past what the buffer can hold is capped at the buffer.
    let out = view(u32::MAX);
    assert_eq!(out.escalation_dispatched(), MAX_ESCALATION_PER_FRAME);
    assert!(out.escalation_encoded_for(511).is_some());
    assert!(out.escalation_encoded_for(512).is_none());

    // Nothing dispatched, nothing decoded.
    let out = view(0);
    assert_eq!(out.escalation_dispatched(), 0);
    assert!(out.escalation_encoded_for(0).is_none());
}

/// A view with a dirty list of `listed` tiles over `backing_encs` (one per
/// slot, packed like the GPU leaves them), counted by the GPU word `count`.
fn dirty_view<'a>(
    list: &'a [u32],
    analysis: &'a [TileAnalysis],
    records: &'a [u32],
    payload: &'a [u8],
    used: u32,
) -> FrameOutputs<'a> {
    FrameOutputs::from_backing(
        OutputBacking {
            tile_analysis: analysis,
            cdf53_compact_list: list,
            cdf53_compact_count: list.len() as u32,
            cdf53_records: records,
            cdf53_payload: payload,
            cdf53_used: used,
            ..OutputBacking::default()
        },
        analysis.len() as u32,
        0,
        0,
    )
}

/// A slot at or past the dirty list's length is not decoded, though the same
/// record decodes through `decode_slot` directly.
#[test]
fn a_dirty_slot_past_the_list_is_not_decoded() {
    let encs: Vec<Cdf53Encoded> = (0..4)
        .map(|k| Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(4 + k, u64::from(k))))
        .collect();
    // The list names two tiles; the buffers hold four valid records.
    let tiles = [3u32, 5, 6, 7];
    let (records, payload, used) = pack_slots(&encs, &tiles);
    let analysis = vec![TileAnalysis::default(); 8];
    let list = [3u32, 5];
    let out = dirty_view(&list, &analysis, &records, &payload, used);
    for (slot, want) in encs.iter().enumerate().take(2) {
        assert_eq!(
            out.cdf53_encoded_for(slot).expect("listed").as_ref(),
            Ok(want),
            "slot {slot}"
        );
    }
    for slot in [2usize, 3, 4, usize::MAX] {
        if slot < encs.len() {
            // Premise: the record is valid, so `None` is the view's rule.
            assert_eq!(
                decode_slot(&records, &payload, used, slot, tiles[slot]).expect("in the buffer"),
                Ok(encs[slot].clone()),
                "premise: slot {slot}'s record decodes directly"
            );
        }
        assert!(
            out.cdf53_encoded_for(slot).is_none(),
            "slot {slot} is past the list"
        );
    }
}

/// A slot the GPU did not dispatch is not decoded although its record is
/// valid (the stale-slot rule: it holds a previous frame's tile).
#[test]
fn a_stale_escalation_slot_is_not_decoded_though_its_record_is_valid() {
    let encs: Vec<Cdf53Encoded> = (0..3)
        .map(|k| Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(5 + k, 9)))
        .collect();
    let tiles = [4u32, 9, 2];
    let (records, payload, used) = pack_slots(&encs, &tiles);
    let out = FrameOutputs::from_backing(
        OutputBacking {
            escalation_records: &records,
            escalation_payload: &payload,
            escalation_used: used,
            escalation_list: &tiles,
            ..OutputBacking::default()
        },
        0,
        0,
        1,
    );
    assert!(out.escalation_encoded_for(0).is_some_and(|r| r.is_ok()));
    assert!(
        decode_slot(&records, &payload, used, 1, tiles[1]).is_some_and(|r| r.is_ok()),
        "premise: slot 1's record is valid"
    );
    assert!(out.escalation_encoded_for(1).is_none());
    assert!(out.escalation_encoded_for(2).is_none());
}

/// A hostile `used` (`u32::MAX`) with a record that points past the payload
/// slice is refused, not read.
#[test]
fn a_hostile_used_word_cannot_reach_past_the_payload() {
    let enc = Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(4, 1));
    let (mut records, payload, _) = pack_slots(std::slice::from_ref(&enc), &[0]);
    // The record claims bytes beyond the payload slice.
    let len = records[1];
    records[0] = payload.len() as u32;
    records[1] = len;
    let analysis = vec![TileAnalysis::default(); 2];
    let list = [0u32];
    let out = dirty_view(&list, &analysis, &records, &payload, u32::MAX);
    assert_eq!(
        out.cdf53_encoded_for(0),
        Some(Err(RecordError::OutOfRange)),
        "refused, not read"
    );
    // Premise: with the record pointing inside, the same hostile `used` is harmless.
    let (records, payload, _) = pack_slots(std::slice::from_ref(&enc), &[0]);
    let out = dirty_view(&list, &analysis, &records, &payload, u32::MAX);
    assert_eq!(out.cdf53_encoded_for(0), Some(Ok(enc)));
}

/// A records slice shorter than `slots * RECORD_WORDS` yields `None`, not a
/// panic, for every slot the slice does not wholly hold.
#[test]
fn a_short_records_slice_yields_none() {
    let encs: Vec<Cdf53Encoded> = (0..2)
        .map(|k| Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(4 + k, 2)))
        .collect();
    let (records, payload, used) = pack_slots(&encs, &[0, 1]);
    let analysis = vec![TileAnalysis::default(); 4];
    let list = [0u32, 1, 2];
    // Slot 1's record is cut one word short.
    let cut = &records[..RECORD_WORDS + RECORD_WORDS - 1];
    let out = dirty_view(&list, &analysis, cut, &payload, used);
    assert!(out.cdf53_encoded_for(0).is_some_and(|r| r.is_ok()));
    assert!(out.cdf53_encoded_for(1).is_none(), "the half record");
    assert!(out.cdf53_encoded_for(2).is_none(), "no record at all");
    // No records at all.
    let out = dirty_view(&list, &analysis, &[], &payload, used);
    assert!(out.cdf53_encoded_for(0).is_none());
}

/// A record that names another tile than the slot was listed for is refused
/// through the view, for the dirty list and for the escalation list: a valid
/// record in the wrong slot (or left from another frame) is not sent as this
/// tile.
#[test]
fn a_record_for_another_tile_is_refused_through_the_view() {
    let encs: Vec<Cdf53Encoded> = (0..2)
        .map(|k| Cdf53Encoded::of_tile(&cdf53_encode::fixture_tile(4 + k, 5)))
        .collect();
    let (records, payload, used) = pack_slots(&encs, &[3, 5]);
    let analysis = vec![TileAnalysis::default(); 8];
    // Premise: listed for the tiles the records name, both decode.
    let right = dirty_view(&[3, 5], &analysis, &records, &payload, used);
    assert!(right.cdf53_encoded_for(0).is_some_and(|r| r.is_ok()));
    assert!(right.cdf53_encoded_for(1).is_some_and(|r| r.is_ok()));
    // Listed in the other order, each record names the other slot's tile.
    let swapped = dirty_view(&[5, 3], &analysis, &records, &payload, used);
    assert_eq!(
        swapped.cdf53_encoded_for(0),
        Some(Err(RecordError::WrongTile {
            expected: 5,
            found: 3
        }))
    );
    assert!(matches!(
        swapped.cdf53_encoded_for(1),
        Some(Err(RecordError::WrongTile { .. }))
    ));
    // The same for the escalation list.
    fn view<'a>(
        records: &'a [u32],
        payload: &'a [u8],
        used: u32,
        list: &'a [u32],
    ) -> FrameOutputs<'a> {
        FrameOutputs::from_backing(
            OutputBacking {
                escalation_records: records,
                escalation_payload: payload,
                escalation_used: used,
                escalation_list: list,
                ..OutputBacking::default()
            },
            0,
            0,
            2,
        )
    }
    assert!(
        view(&records, &payload, used, &[3, 5])
            .escalation_encoded_for(1)
            .is_some_and(|r| r.is_ok())
    );
    assert_eq!(
        view(&records, &payload, used, &[3, 6]).escalation_encoded_for(1),
        Some(Err(RecordError::WrongTile {
            expected: 6,
            found: 5
        }))
    );
    // Dispatched slots with no candidate behind them are not decoded.
    assert!(
        view(&records, &payload, used, &[3])
            .escalation_encoded_for(1)
            .is_none()
    );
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
    assert!(out.escalation_encoded_for(1).is_some());
    assert!(out.escalation_encoded_for(2).is_none());
    // The staged list is consumed by the frame; the next one has none.
    let a = p
        .process_frame_from_pixels(&px, 64, 64, 256)
        .expect("frame");
    let out = p.outputs(&a).unwrap();
    assert_eq!(out.escalation_dispatched(), 0);
    assert!(out.escalation_encoded_for(0).is_none());
}
