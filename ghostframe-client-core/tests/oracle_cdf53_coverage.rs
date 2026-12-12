// SPDX-License-Identifier: MIT OR Apache-2.0
//! Port of `ghostframe-web-client/tests/cdf53_coverage.test.ts` (11 cases).
//!
//! `now_us` here is treated as an opaque scaled timestamp matching the
//! vitest `nowMs` values directly (no unit conversion) — the tests only
//! ever compare relative ordering/equality of the stamped values, so the
//! literal numbers are ported byte-for-byte from the TS source.

use ghostframe_client_core::CoverageEntry;
use ghostframe_client_core::cdf53_coverage::apply_cdf53_arrival;

#[test]
fn creates_a_fresh_entry_for_a_brand_new_tile_generation() {
    let out = apply_cdf53_arrival(None, 3, 0, 7, 100, true, None);
    assert_eq!(out.entry.generation, 3);
    assert_eq!(out.entry.frame_seq, 7);
    assert_eq!(out.entry.pass_mask, 1);
    assert_eq!(out.entry.nacked_mask, 0);
    assert_eq!(out.entry.last_change_us, 100);
    assert_eq!(out.nack_passes, Vec::<u8>::new());
}

#[test]
fn replaces_the_entry_when_generation_differs() {
    let stale = CoverageEntry {
        generation: 2,
        frame_seq: 1,
        pass_mask: 0x3FFF,
        nacked_mask: 0x0F,
        present_passes: None,
        last_change_us: 50,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(stale), 3, 5, 7, 100, true, None);
    assert_eq!(out.entry.generation, 3);
    assert_eq!(out.entry.frame_seq, 7);
    assert_eq!(out.entry.pass_mask, 1 << 5);
    assert_eq!(out.entry.nacked_mask, 0);
    assert_eq!(out.entry.last_change_us, 100);
    assert_eq!(out.nack_passes, Vec::<u8>::new());
}

#[test]
fn refreshes_frame_seq_on_existing_generation_arrival() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 5,
        pass_mask: 1,
        nacked_mask: 0,
        present_passes: None,
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 1, 9, 10, true, None);
    assert_eq!(out.entry.frame_seq, 9);
}

#[test]
fn runs_gap_detection_on_existing_gen_success_and_nacks_missing_lower_passes() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 0b0000001,
        nacked_mask: 0,
        // Pass 0 is set in `pass_mask` below, and pass 0 is what carries
        // the bitmap -- so `None` here is not a state that can occur.
        // A dense tile (all 14 passes present) is the case this test
        // was written for.
        present_passes: Some(0x3FFF),
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 4, 0, 10, true, None);
    assert_eq!(out.nack_passes, vec![1, 2, 3]);
    assert_eq!(out.entry.pass_mask, 0b0010001);
    assert_eq!(out.entry.nacked_mask, 0b0001110);
}

#[test]
fn does_not_run_gap_detection_on_a_fresh_generation_entry() {
    let out = apply_cdf53_arrival(None, 0, 5, 0, 0, true, None);
    assert_eq!(out.nack_passes, Vec::<u8>::new());
    assert_eq!(out.entry.pass_mask, 1 << 5);
    assert_eq!(out.entry.nacked_mask, 0);
}

#[test]
fn dedups_gap_detection_nacks_via_nacked_mask() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 1,
        nacked_mask: 0b0000010,
        // Pass 0 is set in `pass_mask` below, and pass 0 is what carries
        // the bitmap -- so `None` here is not a state that can occur.
        // A dense tile (all 14 passes present) is the case this test
        // was written for.
        present_passes: Some(0x3FFF),
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 3, 0, 10, true, None);
    assert_eq!(out.nack_passes, vec![2]);
    assert_eq!(out.entry.nacked_mask, 0b0000110);
}

#[test]
fn phase_1_5a_nacks_the_failing_pass_on_prevalidation_failure() {
    let out = apply_cdf53_arrival(None, 2, 7, 0, 50, false, None);
    assert_eq!(out.nack_passes, vec![7]);
    assert_eq!(out.entry.pass_mask, 0);
    assert_eq!(out.entry.nacked_mask, 1 << 7);
}

#[test]
fn phase_1_5a_does_not_re_nack_an_already_nacked_failed_pass() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 0,
        nacked_mask: 1 << 7,
        present_passes: None,
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 7, 0, 100, false, None);
    assert_eq!(out.nack_passes, Vec::<u8>::new());
    assert_eq!(out.entry.pass_mask, 0);
    assert_eq!(out.entry.nacked_mask, 1 << 7);
}

#[test]
fn phase_1_5a_failure_does_not_advance_last_change_us() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 0,
        nacked_mask: 0,
        present_passes: None,
        last_change_us: 42,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 3, 0, 999, false, None);
    assert_eq!(out.entry.last_change_us, 42);
}

#[test]
fn phase_1_5a_success_on_a_previously_failed_pass_sets_bit_and_retains_nacked_mask_bit() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 0,
        nacked_mask: 1 << 5,
        present_passes: None,
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 5, 0, 200, true, None);
    assert_eq!(out.entry.pass_mask, 1 << 5);
    // Pass 0 has not arrived (`pass_mask: 0`), so the tile's bitmap is still
    // unknown and pass 0 is the only pass known to exist. Gap detection
    // therefore asks for pass 0 alone rather than every lower index: under
    // sparse encoding, 1..4 are usually planes the server never sent, and
    // NACKing them produces nothing but misses.
    assert_eq!(out.entry.nacked_mask, (1 << 5) | 1);
    assert_eq!(out.entry.last_change_us, 200);
    assert_eq!(out.nack_passes, vec![0]);
}

#[test]
fn duplicate_success_arrivals_do_not_advance_last_change_us() {
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 1 << 3,
        nacked_mask: 0,
        present_passes: None,
        last_change_us: 42,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(e), 1, 3, 0, 999, true, None);
    assert_eq!(out.entry.pass_mask, 1 << 3);
    assert_eq!(out.entry.last_change_us, 42);
    assert_eq!(out.nack_passes, Vec::<u8>::new());
}

// Representative case (a duplicate of the gap-detection test above, kept
// verbatim).
#[test]
fn gap_detection_nacks_missing_lower_passes() {
    let prev = CoverageEntry {
        generation: 3,
        frame_seq: 5,
        pass_mask: 0b1,
        nacked_mask: 0,
        // Pass 0 is set in `pass_mask` below, and pass 0 is what carries
        // the bitmap -- so `None` here is not a state that can occur.
        // A dense tile (all 14 passes present) is the case this test
        // was written for.
        present_passes: Some(0x3FFF),
        last_change_us: 42,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(prev), 3, 4, 5, 100, true, None);
    assert_eq!(out.nack_passes, vec![1, 2, 3]);
    assert_eq!(out.entry.pass_mask, 0b0010001);
    assert_eq!(out.entry.nacked_mask, 0b0001110);
}

// ---------------------------------------------------------------------------
// Stale-generation handling. Not part of the TS port: the behaviour below did
// not exist there, and its absence is what left a tile rendering wrong
// forever. See `refinement_completes_when_a_second_frame_supersedes_the_first`
// in ghostframe-e2e for the end-to-end reproduction.
// ---------------------------------------------------------------------------

/// A pass from an older generation must leave the entry untouched.
///
/// The catch-all that used to handle "generation differs" reset the entry to
/// whatever generation arrived -- including a stale one -- discarding
/// everything accumulated for the current generation. Guarded here as well as
/// at the reassembly call site because this function is public API: the wasm
/// boundary calls it directly, without that call site's protection.
#[test]
fn a_pass_from_an_older_generation_is_ignored() {
    let current = CoverageEntry {
        generation: 1,
        frame_seq: 10,
        pass_mask: 0b11, // gen 1 passes 0 and 1 already landed
        nacked_mask: 0,
        present_passes: None,
        last_change_us: 500,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    // Labelled 3: the server labels an older generation with an older frame.
    let out = apply_cdf53_arrival(Some(current), 0, 12, 3, 900, true, None);
    assert_eq!(
        out.entry, current,
        "a stale generation-0 pass must not touch a generation-1 entry"
    );
    assert!(out.nack_passes.is_empty(), "and must not provoke a NACK");
}

#[test]
fn a_pass_from_a_newer_generation_starts_over() {
    let current = CoverageEntry {
        generation: 1,
        frame_seq: 10,
        pass_mask: 0b11,
        nacked_mask: 0,
        present_passes: None,
        last_change_us: 500,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    let out = apply_cdf53_arrival(Some(current), 2, 0, 11, 900, true, None);
    assert_eq!(out.entry.generation, 2);
    assert_eq!(
        out.entry.pass_mask, 0b1,
        "a newer generation starts from scratch with only its own pass"
    );
}

// ---------------------------------------------------------------------------
// `present_passes` bitmap plumbing (sparse CDF53 encoding).
// ---------------------------------------------------------------------------

#[test]
fn present_passes_is_none_until_pass_zero_arrives() {
    let out = apply_cdf53_arrival(None, 0, 6, 0, 0, true, None);
    assert_eq!(
        out.entry.present_passes, None,
        "a non-pass-0 arrival carries no bitmap of its own"
    );
}

#[test]
fn present_passes_is_stored_from_pass_zero() {
    let out = apply_cdf53_arrival(None, 0, 0, 0, 0, true, Some(0x0041));
    assert_eq!(out.entry.present_passes, Some(0x0041));
}

#[test]
fn present_passes_survives_later_passes_that_carry_no_bitmap() {
    let out = apply_cdf53_arrival(None, 0, 0, 0, 0, true, Some(0x0041));
    let out = apply_cdf53_arrival(Some(out.entry), 0, 6, 0, 10, true, None);
    assert_eq!(
        out.entry.present_passes,
        Some(0x0041),
        "a later pass's None must not clobber what pass 0 already taught the tile"
    );
}

#[test]
fn present_passes_resets_to_none_on_a_new_generation() {
    let out = apply_cdf53_arrival(None, 0, 0, 0, 0, true, Some(0x0041));
    let out = apply_cdf53_arrival(Some(out.entry), 1, 0, 0, 10, true, None);
    assert_eq!(
        out.entry.present_passes, None,
        "a new generation starts fresh until its own pass 0 arrives"
    );
}

/// Generations are 16 bits and wrap at 65536, so "newer" cannot be a plain
/// `>`. Two arrivals that share a label are ordered by generation alone.
#[test]
fn generation_wrap_keeps_newer() {
    let label = 7;
    let held = apply_cdf53_arrival(None, 0xFFFF, 0, label, 0, true, Some(0x0001)).entry;
    let wrapped = apply_cdf53_arrival(Some(held), 0x0000, 0, label, 10, true, Some(0x0001));
    assert!(wrapped.new_generation, "0x0000 follows 0xFFFF: accepted");
    assert_eq!(wrapped.entry.generation, 0x0000);
    let stale = apply_cdf53_arrival(Some(wrapped.entry), 0xFFFE, 1, label, 20, true, None);
    assert!(!stale.new_generation, "0xFFFE after 0x0000 is stale");
    assert_eq!(
        stale.entry.generation, 0x0000,
        "a stale pass leaves the held generation alone"
    );
    assert!(!stale.committed);
}

/// A tile that moved 40 generations on is not mistaken for a generation 16
/// back that aliased under the old 4-bit counter.
#[test]
fn generation_survives_more_than_16_bumps() {
    let label = 7;
    for ahead in 1..=40u16 {
        let held = apply_cdf53_arrival(None, 100 + ahead, 0, label, 0, true, Some(1)).entry;
        let old = apply_cdf53_arrival(Some(held), 100, 1, label, 10, true, None);
        assert!(
            !old.new_generation && old.entry.generation == 100 + ahead,
            "a pass {ahead} generations late was accepted"
        );
    }
}

/// Gap detection must respect the tile's own pass set.
///
/// Regression guard for the defect that a static 16-tile lossless scene
/// surfaced as 80 NACKs, every one a miss: gap detection treated every lower
/// index as expected, but sparse encoding skips bit-planes that are entirely
/// zero, and passes 1-5 are empty for essentially all content. The server
/// holds no cache entry for a pass it never sent, so each request could only
/// ever miss.
#[test]
fn gap_detection_skips_passes_the_tile_never_had() {
    // Bitmap says: passes 0, 6 and 7 exist. Passes 1-5 were never sent.
    let present = 0b1100_0001u16;
    let e = CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask: 0b0000_0001, // pass 0 landed
        nacked_mask: 0,
        present_passes: Some(present),
        last_change_us: 0,
        sweep_attempts: 0,
        highest_pass_seen: None,
    };
    // Pass 7 arrives; pass 6 is a real gap, 1-5 are not gaps at all.
    let out = apply_cdf53_arrival(Some(e), 1, 7, 0, 10, true, Some(present));
    assert_eq!(
        out.nack_passes,
        vec![6],
        "only pass 6 is genuinely missing; 1-5 were never sent"
    );
    assert_eq!(out.entry.nacked_mask, 1 << 6);
}

// ---------------------------------------------------------------------------
// The coverage diagnostic itself.
//
// This is what a live session is asked to trust when deciding whether tiles
// are stuck. A diagnostic that miscounts is worse than none: the previous
// one reported `tiles=0 refined=0` on a session that had decoded 1300 tiles
// and sent a debugging session down the wrong path for hours.
// ---------------------------------------------------------------------------

use ghostframe_client_core::cdf53_coverage::{Cdf53CoverageSummary, summarize};

fn entry(pass_mask: u16, present: Option<u16>, sweeps: u8) -> CoverageEntry {
    CoverageEntry {
        generation: 1,
        frame_seq: 0,
        pass_mask,
        nacked_mask: 0,
        present_passes: present,
        last_change_us: 0,
        sweep_attempts: sweeps,
        highest_pass_seen: None,
    }
}

#[test]
fn summarize_counts_an_empty_map_as_nothing() {
    let s = summarize(std::iter::empty(), 6);
    assert_eq!(s, Cdf53CoverageSummary::default());
    assert!(s.to_log_line().contains("tiles=0"));
}

#[test]
fn a_tile_is_complete_when_it_has_every_present_pass_and_no_more() {
    // Sparse set {0, 8}: holding exactly those two bits is complete, even
    // though 1..7 and 9..13 were never received -- they were never sent.
    let present = (1 << 0) | (1 << 8);
    let s = summarize([entry(present, Some(present), 0)].iter(), 6);
    assert_eq!((s.tiles, s.complete, s.partial), (1, 1, 0));
    // Histogram is keyed on *received* passes, which is 2 here, not 14.
    assert_eq!(s.pass_hist[2], 1);
}

#[test]
fn a_tile_missing_a_present_pass_is_partial() {
    let present = (1 << 0) | (1 << 8) | (1 << 9);
    let received = (1 << 0) | (1 << 8);
    let s = summarize([entry(received, Some(present), 0)].iter(), 6);
    assert_eq!((s.tiles, s.complete, s.partial), (1, 0, 1));
}

#[test]
fn extra_bits_beyond_the_present_set_do_not_make_a_tile_incomplete() {
    // A tile holding bits the bitmap does not name is still complete: the
    // test is `pass_mask & present == present`, not equality. Guards against
    // a stray bit flipping a healthy tile to "partial" and triggering a
    // false stuck-tile report.
    let present = (1 << 0) | (1 << 8);
    let s = summarize([entry(present | (1 << 12), Some(present), 0)].iter(), 6);
    assert_eq!((s.complete, s.partial), (1, 0));
}

#[test]
fn a_tile_without_a_bitmap_is_neither_complete_nor_partial() {
    // Pass 0 has not arrived, so the tile's real pass set is unknown and it
    // cannot be judged either way. Counting it as "partial" would inflate
    // the stuck-tile signal on a session that is merely still starting up.
    let s = summarize([entry(1 << 8, None, 0)].iter(), 6);
    assert_eq!(
        (s.tiles, s.complete, s.partial, s.bitmap_unknown),
        (1, 0, 0, 1)
    );
}

#[test]
fn gave_up_counts_only_tiles_at_or_past_the_sweep_limit() {
    let present = (1 << 0) | (1 << 8);
    let partial = 1 << 0;
    let entries = [
        entry(partial, Some(present), 5), // one short of the limit
        entry(partial, Some(present), 6), // at the limit
        entry(partial, Some(present), 9), // past it
    ];
    let s = summarize(entries.iter(), 6);
    assert_eq!(s.gave_up, 2, "5 sweeps has budget left; 6 and 9 do not");
    assert_eq!(s.partial, 3);
}

#[test]
fn the_log_line_reports_every_field_and_omits_empty_histogram_buckets() {
    let present = (1 << 0) | (1 << 8);
    let entries = [
        entry(present, Some(present), 0),
        entry(1 << 0, Some(present), 6),
        entry(1 << 8, None, 0),
    ];
    let line = summarize(entries.iter(), 6).to_log_line();
    for expected in [
        "tiles=3",
        "complete=1",
        "partial=1",
        "bitmap_unknown=1",
        "gave_up=1",
    ] {
        assert!(line.contains(expected), "missing {expected:?} in {line:?}");
    }
    // Two entries hold one pass, one holds two.
    assert!(line.contains("1:2"), "expected bucket 1:2 in {line:?}");
    assert!(line.contains("2:1"), "expected bucket 2:1 in {line:?}");
    assert!(
        !line.contains("0:0"),
        "empty buckets must be omitted: {line:?}"
    );
}

// ---------------------------------------------------------------------------
// `cdf53_incomplete_tiles` — the list that names a stuck tile.
// ---------------------------------------------------------------------------

use ghostframe_client_core::{ClientConfig, ClientCore, TileDelivery};
use ghostframe_protocol::codec::cdf53;
use ghostframe_protocol::protocol::Codec;
use ghostframe_protocol::record::TileRecord;

/// Drive a real `ClientCore` with a partial sparse pass set and check the
/// diagnostic names the right tile with the right missing mask.
///
/// Built through `handle_datagram` rather than by poking the coverage map,
/// so this exercises the path a live session actually takes.
#[test]
#[cfg_attr(miri, ignore = "over two minutes under Miri")]
fn incomplete_tiles_names_the_tile_and_the_passes_it_is_owed() {
    const TX: u16 = 4;
    const TY: u16 = 6;

    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            tile_delivery: TileDelivery::Decoded,
            cdf53_wire: false,
            display: None,
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}

    let bgra: Vec<u8> = (0..4096).map(|i| ((i * 7) % 251) as u8).collect();
    let coeffs = cdf53::forward(&bgra);
    let (present, passes) = cdf53::encode_passes_sparse(&coeffs);

    // Deliver pass 0 (which carries the bitmap) plus all but the last pass,
    // so exactly one present pass is outstanding.
    let (last_idx, _) = *passes.last().expect("sparse set is non-empty");
    for (i, (pass_idx, payload)) in passes.iter().enumerate() {
        if *pass_idx == last_idx {
            continue;
        }
        {
            let dg = TileRecord {
                codec: Codec::Cdf53,
                repaint: false,
                pass: *pass_idx,
                frame_seq: 1,
                tile_x: TX,
                tile_y: TY,
                generation: 1,
                payload,
            }
            .encode();
            core.handle_datagram(&ghostframe_client_core::frame_one(&dg), i as u64 * 1000);
        }
    }

    let summary = core.cdf53_coverage_summary();
    assert_eq!(
        (summary.tiles, summary.complete, summary.partial),
        (1, 0, 1),
        "one tile, owed one pass: {}",
        summary.to_log_line()
    );

    let incomplete = core.cdf53_incomplete_tiles(8);
    assert_eq!(incomplete.len(), 1, "exactly one tile is incomplete");
    let (x, y, mask, reported_present, _sweeps) = incomplete[0];
    assert_eq!((x, y), (TX, TY), "the diagnostic must name the right tile");
    assert_eq!(
        reported_present, present,
        "reported bitmap must be the wire's"
    );
    assert_eq!(
        reported_present & !mask,
        1u16 << last_idx,
        "the missing mask must name exactly the pass that was withheld"
    );
}

/// A complete tile must not appear in the incomplete list at all -- a false
/// positive here would report a healthy session as stuck.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn incomplete_tiles_is_empty_when_every_present_pass_arrived() {
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            tile_delivery: TileDelivery::Decoded,
            cdf53_wire: false,
            display: None,
        },
        0,
    );
    while core.poll_transmit(0).is_some() {}

    let bgra: Vec<u8> = (0..4096).map(|i| ((i * 11) % 251) as u8).collect();
    let (_present, passes) = cdf53::encode_passes_sparse(&cdf53::forward(&bgra));
    for (i, (pass_idx, payload)) in passes.iter().enumerate() {
        {
            let dg = TileRecord {
                codec: Codec::Cdf53,
                repaint: false,
                pass: *pass_idx,
                frame_seq: 1,
                tile_x: 0,
                tile_y: 0,
                generation: 1,
                payload,
            }
            .encode();
            core.handle_datagram(&ghostframe_client_core::frame_one(&dg), i as u64 * 1000);
        }
    }

    let summary = core.cdf53_coverage_summary();
    assert_eq!(
        (summary.complete, summary.partial, summary.gave_up),
        (1, 0, 0),
        "{}",
        summary.to_log_line()
    );
    assert!(core.cdf53_incomplete_tiles(8).is_empty());
}

// ---------------------------------------------------------------------------
// Ordering by `frame_seq`.
// ---------------------------------------------------------------------------

#[test]
fn arrival_order_follows_the_label_not_the_four_bit_generation() {
    use ghostframe_client_core::cdf53_coverage::arrival_is_stale;
    // Held generation 0 (label 10). A generation-9 pass labelled 5 is an old
    // pass: 9 is 9 ahead of 0 and the 4-bit compare calls it "newer".
    assert!(arrival_is_stale(0, 10, 9, 5));
    // Held generation 9 (label 50), gen 0 labelled 10 is older too, though 0
    // is 7 "ahead" of 9.
    assert!(arrival_is_stale(9, 50, 0, 10));
    // A newer label wins whatever the 4 bits say.
    assert!(!arrival_is_stale(9, 50, 0, 60));
    // The same generation with the same label is more of the same content.
    assert!(!arrival_is_stale(4, 50, 4, 50));
    // The same generation with a different label is different content:
    // newer is a new generation (see `classify_arrival`), older is stale.
    assert!(!arrival_is_stale(4, 50, 4, 60));
    assert!(arrival_is_stale(4, 50, 4, 10));
    // Same label, different generation: the generation compare decides.
    assert!(!arrival_is_stale(4, 50, 5, 50));
    assert!(arrival_is_stale(5, 50, 4, 50));
}

#[test]
fn labels_compare_across_the_32_bit_wrap() {
    use ghostframe_client_core::cdf53_coverage::{arrival_is_stale, frame_seq_is_newer};
    assert!(frame_seq_is_newer(0, 0xFFFF_FFFF));
    assert!(!frame_seq_is_newer(0xFFFF_FFFF, 0));
    assert!(!frame_seq_is_newer(5, 5));
    // Bit 31 is part of the label: 0x8000_0001 is newer than 0x7FFF_FFFF.
    assert!(frame_seq_is_newer(0x8000_0001, 0x7FFF_FFFF));
    assert!(arrival_is_stale(1, 0xFFFF_FFF0, 2, 0xFFFF_FFE0));
    assert!(!arrival_is_stale(1, 0xFFFF_FFF0, 2, 3));
}

#[test]
fn a_retransmission_of_the_held_generation_is_accepted_under_its_label() {
    let held = CoverageEntry {
        generation: 4,
        frame_seq: 50,
        pass_mask: 1,
        ..Default::default()
    };
    let out = apply_cdf53_arrival(Some(held), 4, 2, 50, 10, true, None);
    assert_eq!(out.entry.frame_seq, 50);
    assert_eq!(out.entry.pass_mask, 0b101, "and the pass is accepted");
    assert!(out.committed && !out.new_generation);
}

#[test]
fn a_label_is_plausible_only_within_the_window_of_the_newest_received() {
    use ghostframe_client_core::cdf53_coverage::{LABEL_WINDOW, label_runs_ahead};
    // Nothing received: nothing to judge by.
    assert!(!label_runs_ahead(1_000_000, None));
    assert!(!label_runs_ahead(100 + LABEL_WINDOW, Some(100)));
    assert!(label_runs_ahead(100 + LABEL_WINDOW + 1, Some(100)));
    // Behind, however far, is not "ahead" (the held-label rule judges it).
    assert!(!label_runs_ahead(5, Some(100)));
    assert!(!label_runs_ahead(0xFFFF_FFF0, Some(100)));
    // Across the 32-bit wrap.
    assert!(!label_runs_ahead(10, Some(0xFFFF_FFF0)));
}

#[test]
fn a_held_label_expires_before_serial_comparison_inverts() {
    use ghostframe_client_core::cdf53_coverage::{LABEL_EXPIRY, LABEL_WINDOW, label_expired};
    assert!(!label_expired(100, None));
    assert!(!label_expired(100, Some(100 + LABEL_EXPIRY)));
    assert!(label_expired(100, Some(100 + LABEL_EXPIRY + 1)));
    // Past the inversion point the held label reads as ahead; still expired.
    assert!(label_expired(100, Some(100 + (1 << 31) + 5)));
    // A label slightly ahead of the newest (a legitimate rebuild) is not.
    assert!(!label_expired(110, Some(100)));
    assert!(!label_expired(100 + LABEL_WINDOW, Some(100)));
}

#[test]
fn a_new_generation_that_fails_prevalidation_is_not_committed() {
    let held = CoverageEntry {
        generation: 1,
        frame_seq: 100,
        pass_mask: 1,
        ..Default::default()
    };
    let out = apply_cdf53_arrival(Some(held), 2, 0, 1_000_100, 10, false, None);
    assert!(!out.committed && !out.new_generation);
    assert_eq!(out.entry, held, "the held entry is what comes back");
    // A failing pass of the generation held is bookkeeping as before.
    let out = apply_cdf53_arrival(Some(held), 1, 3, 100, 10, false, None);
    assert!(out.committed && !out.new_generation);
}

#[test]
fn the_same_number_with_a_newer_label_starts_a_new_generation() {
    let held = CoverageEntry {
        generation: 5,
        frame_seq: 100,
        pass_mask: 0b111,
        ..Default::default()
    };
    let out = apply_cdf53_arrival(Some(held), 5, 0, 200, 10, true, None);
    assert!(out.new_generation && out.committed);
    assert_eq!((out.entry.frame_seq, out.entry.pass_mask), (200, 1));
}

// ---- gap evidence ----

fn evidence_entry(highest: Option<u8>) -> CoverageEntry {
    CoverageEntry {
        highest_pass_seen: highest,
        ..Default::default()
    }
}

#[test]
fn gap_evidence_mask_admits_passes_up_to_and_including_the_highest_seen() {
    let all: u16 = 0x3FFF;
    // No arrival, no evidence.
    assert_eq!(evidence_entry(None).gap_evidence_mask(all), 0);
    // h = 0: pass 0 itself is admitted (a failed pass 0), nothing above.
    assert_eq!(evidence_entry(Some(0)).gap_evidence_mask(all), 0b1);
    assert_eq!(evidence_entry(Some(0)).gap_evidence_mask(0b10), 0);
    // h = 5: passes 0..=5, not 6.
    assert_eq!(evidence_entry(Some(5)).gap_evidence_mask(all), 0b11_1111);
    // h = 13: every real pass.
    assert_eq!(evidence_entry(Some(13)).gap_evidence_mask(all), all);
    // h = 14 or 15 (not reachable through `apply_cdf53_arrival`) must not
    // shift out of range or admit a bit above the 14 real passes.
    assert_eq!(evidence_entry(Some(14)).gap_evidence_mask(all), all);
    assert_eq!(evidence_entry(Some(15)).gap_evidence_mask(all), all);
}

#[test]
fn a_failed_prevalidation_arrival_is_evidence_for_itself_and_lower_passes() {
    let out = apply_cdf53_arrival(None, 1, 3, 7, 100, false, None);
    assert_eq!(out.entry.highest_pass_seen, Some(3));
    assert_eq!(out.entry.pass_mask, 0, "the pass did not validate");
    // Pass 3 is missing (failed) and is admitted; pass 4 is not.
    assert_eq!(out.entry.gap_evidence_mask(0b1_1000), 0b0_1000);
}

#[test]
fn a_corrupt_pass_index_is_not_evidence() {
    for bad in [14u8, 15] {
        let out = apply_cdf53_arrival(None, 1, bad, 7, 100, false, None);
        assert_eq!(out.entry.highest_pass_seen, None, "pass_idx {bad}");
        let e = out.entry;
        let held = apply_cdf53_arrival(Some(e), 1, 2, 7, 101, true, None).entry;
        let after = apply_cdf53_arrival(Some(held), 1, bad, 7, 102, false, None).entry;
        assert_eq!(after.highest_pass_seen, Some(2), "pass_idx {bad}");
        assert_eq!(after.gap_evidence_mask(0x3FFF) & !0b111, 0);
    }
}
