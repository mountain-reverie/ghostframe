// SPDX-License-Identifier: MIT OR Apache-2.0
//! Port of `ghostframe-web-client/tests/prevalidate.test.ts` (11 cases),
//! plus one RGBA pixel test for `decode_pal_rle_tile`.

use ghostframe_client_core::pal_rle_decode::{
    decode_pal_rle_tile, prevalidate_pal_rle, PalRleVariant,
};
use ghostframe_client_core::palette_shadow::PaletteShadow;
use ghostframe_client_core::DecodeErrorCode;

fn bundled_payload(palette_id: u8, count: u8, rle_bytes: &[u8]) -> Vec<u8> {
    let mut palette = Vec::new();
    for _ in 0..count {
        palette.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // bgra red
    }
    let mut out = vec![0x01u8, palette_id, count];
    out.extend(palette);
    out.extend_from_slice(rle_bytes);
    out
}

fn thin_payload(palette_id: u8, rle_bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0x00u8, palette_id];
    out.extend_from_slice(rle_bytes);
    out
}

fn indices_raw_payload(palette_id: u8, indices512: &[u8]) -> Vec<u8> {
    let mut out = vec![0x02u8, palette_id];
    out.extend_from_slice(indices512);
    out
}

// --- error paths ---

#[test]
fn reports_payload_too_short() {
    let shadow = PaletteShadow::new();
    let r = prevalidate_pal_rle(&[0x00], &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::PayloadTooShort)));
}

#[test]
fn reports_bundled_count_0() {
    let shadow = PaletteShadow::new();
    let r = prevalidate_pal_rle(&bundled_payload(5, 0, &[0x00]), &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::CountOutOfRange)));
}

#[test]
fn reports_bundled_count_17() {
    let shadow = PaletteShadow::new();
    let payload = vec![0x01u8, 5, 17];
    let r = prevalidate_pal_rle(&payload, &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::CountOutOfRange)));
}

#[test]
fn reports_bundled_truncated_palette() {
    let shadow = PaletteShadow::new();
    // count=2 means 8 bytes of palette expected; supply only 4.
    let payload = vec![0x01u8, 5, 2, 0xFF, 0, 0, 0xFF];
    let r = prevalidate_pal_rle(&payload, &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::BundledTruncated)));
}

#[test]
fn reports_thin_uncached_palette() {
    let shadow = PaletteShadow::new(); // shadow empty
    let r = prevalidate_pal_rle(&thin_payload(99, &[0x0F]), &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::ThinUncachedPalette)));
}

#[test]
fn reports_indices_raw_too_short() {
    let mut shadow = PaletteShadow::new();
    shadow.put(5, 1);
    let payload = {
        let mut v = vec![0x02u8, 5];
        v.extend(std::iter::repeat_n(0u8, 500)); // 502 bytes, not 514
        v
    };
    let r = prevalidate_pal_rle(&payload, &shadow);
    assert!(matches!(r, Err(DecodeErrorCode::PayloadTooShort)));
}

// --- success paths ---

#[test]
fn bundled_with_1_color_tile_expands_all_same_indices() {
    let shadow = PaletteShadow::new();
    let rle = vec![0x0Fu8; 64]; // (0 << 4) | (16-1) = 0x0F repeated
    let v = prevalidate_pal_rle(&bundled_payload(5, 1, &rle), &shadow).unwrap();
    assert_eq!(v.variant, PalRleVariant::Bundled);
    assert_eq!(v.palette_id, 5);
    assert_eq!(v.count, 1);
    assert_eq!(v.indices.len(), 512);
    for i in 0..512 {
        assert_eq!(v.indices[i], 0);
    }
}

#[test]
fn thin_against_pre_populated_shadow() {
    let mut shadow = PaletteShadow::new();
    shadow.put(7, 4);
    let rle = vec![0x0Fu8; 64];
    let v = prevalidate_pal_rle(&thin_payload(7, &rle), &shadow).unwrap();
    assert_eq!(v.variant, PalRleVariant::Thin);
    assert_eq!(v.palette_id, 7);
    assert_eq!(v.count, 4);
}

#[test]
fn indices_raw_passes_512_bytes_verbatim() {
    let mut shadow = PaletteShadow::new();
    shadow.put(9, 8);
    let mut indices = vec![0u8; 512];
    for (i, slot) in indices.iter_mut().enumerate() {
        *slot = (i as u8) & 0x77;
    }
    let v = prevalidate_pal_rle(&indices_raw_payload(9, &indices), &shadow).unwrap();
    assert_eq!(v.variant, PalRleVariant::IndicesRaw);
    assert_eq!(v.palette_id, 9);
    assert_eq!(v.indices, indices);
}

#[test]
fn bundled_returns_palette_upsert_with_the_colors() {
    let shadow = PaletteShadow::new();
    let rle = vec![0x0Fu8; 64];
    let v = prevalidate_pal_rle(&bundled_payload(11, 2, &rle), &shadow).unwrap();
    let upsert = v.palette_upsert.unwrap();
    assert_eq!(upsert.len(), 8); // 2 x 4 bytes
    assert_eq!(upsert[0], 0xFF); // B
}

// --- expandRleToIndices: adversarial patterns ---

#[test]
fn alternating_index_sequence_packs_correctly() {
    let shadow = PaletteShadow::new();
    // index 0 run-1, index 1 run-1, index 0 run-1, ... 1024 times -> 1024 RLE bytes
    let mut rle = Vec::with_capacity(1024);
    for i in 0..1024u32 {
        let idx = (i & 1) as u8;
        rle.push(idx << 4);
    }
    let v = prevalidate_pal_rle(&bundled_payload(3, 2, &rle), &shadow).unwrap();
    for i in 0..512 {
        assert_eq!(v.indices[i], 0x10);
    }
}

// --- decode_pal_rle_tile RGBA pixel test ---

#[test]
fn decode_pal_rle_tile_bundled_two_color_pixel0_matches_palette_color0_swizzled() {
    let mut shadow = PaletteShadow::new();
    let mut palettes = [[[0u8; 4]; 16]; 256];

    // Bundled payload with 2 colors: color0 = BGRA(0x11,0x22,0x33,0x44), color1 = BGRA(0x55,0x66,0x77,0x88).
    let mut payload = vec![0x01u8, 5, 2];
    payload.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]); // color 0 BGRA
    payload.extend_from_slice(&[0x55, 0x66, 0x77, 0x88]); // color 1 BGRA
                                                          // All 1024 pixels index 0.
    payload.extend(std::iter::repeat_n(0x0Fu8, 64));

    let rgba = decode_pal_rle_tile(&payload, &mut shadow, &mut palettes).unwrap();
    assert_eq!(rgba.len(), 4096);
    // pixel0 should be RGBA swizzled from BGRA(0x11,0x22,0x33,0x44) -> R=0x33,G=0x22,B=0x11,A=255
    assert_eq!(&rgba[0..4], &[0x33, 0x22, 0x11, 0xFF]);

    // shadow + palettes table should now be populated.
    assert!(shadow.has(5));
    assert_eq!(shadow.count(5), 2);
    assert_eq!(palettes[5][0], [0x11, 0x22, 0x33, 0x44]);
}

// ── wire_flags: forwarded verbatim, never re-derived ─────────────────────────

/// `wire_flags` must be byte-identical to the payload's first byte for every
/// variant.
///
/// `e2e_indices_raw_handshake` reads this value out through the wasm boundary
/// and tests bit 1 to prove the indices-raw capability was exercised on the
/// wire. Before this field existed, `main.ts` recorded `palette_id` in its
/// place, so the assertion passed or failed on whether a palette id happened
/// to have bit 1 set -- a gate that looked green for the wrong reason.
///
/// The test asserts equality with the whole byte rather than the one bit it
/// cares about. Re-deriving the flags from `variant` downstream (returning
/// `0x02` for IndicesRaw, `0x01` for Bundled, `0x00` for Thin) would satisfy
/// a bit-1 check while silently dropping every other bit, including any the
/// protocol gains later.
#[test]
fn wire_flags_is_the_payloads_first_byte_for_every_variant() {
    let mut shadow = PaletteShadow::new();
    shadow.put(7, 1);

    let rle = vec![0x0Fu8; 64]; // 64 runs of 16 => 512 indices, all index 0
    let bundled = bundled_payload(7, 1, &rle);
    let v = prevalidate_pal_rle(&bundled, &shadow).expect("bundled prevalidates");
    assert_eq!(v.variant, PalRleVariant::Bundled);
    assert_eq!(
        v.wire_flags, bundled[0],
        "bundled: wire_flags must be the payload's flags byte"
    );

    let thin = thin_payload(7, &rle);
    let v = prevalidate_pal_rle(&thin, &shadow).expect("thin prevalidates");
    assert_eq!(v.variant, PalRleVariant::Thin);
    assert_eq!(
        v.wire_flags, thin[0],
        "thin: wire_flags must be the payload's flags byte"
    );

    let raw = indices_raw_payload(7, &[0u8; 512]);
    let v = prevalidate_pal_rle(&raw, &shadow).expect("indices_raw prevalidates");
    assert_eq!(v.variant, PalRleVariant::IndicesRaw);
    assert_eq!(
        v.wire_flags, raw[0],
        "indices_raw: wire_flags must be the payload's flags byte"
    );
    assert_ne!(
        v.wire_flags & 0x02,
        0,
        "bit 1 is what e2e_indices_raw_handshake tests"
    );
}

/// Bits the client does not interpret must still survive into `wire_flags`.
///
/// This is the case a `variant`-derived reconstruction cannot pass, and it is
/// the reason the field is forwarded rather than rebuilt: a diagnostic that
/// quietly normalises the wire byte stops being evidence of what the server
/// sent.
#[test]
fn wire_flags_preserves_bits_the_client_does_not_interpret() {
    let mut shadow = PaletteShadow::new();
    shadow.put(3, 1);

    // indices_raw (bit 1) plus a reserved bit the decoder ignores.
    let mut raw = indices_raw_payload(3, &[0u8; 512]);
    raw[0] |= 0x80;

    let v = prevalidate_pal_rle(&raw, &shadow).expect("prevalidates: bit 7 is ignored");
    assert_eq!(v.variant, PalRleVariant::IndicesRaw);
    assert_eq!(
        v.wire_flags, 0x82,
        "the reserved bit must survive; a flags byte rebuilt from `variant` would read 0x02"
    );
}

// ── WP-2: every expanded index must name a colour the palette holds ──────────

/// `n` RLE bytes of run 16 (`(idx << 4) | 0x0F`), i.e. `16 * n` pixels of `idx`.
fn runs_of(idx: u8, n: usize) -> Vec<u8> {
    vec![(idx << 4) | 0x0F; n]
}

/// A full tile (64 runs of 16) of `fill`, except RLE byte `at` which is `idx`.
fn tile_runs_with(fill: u8, at: usize, idx: u8) -> Vec<u8> {
    let mut rle = runs_of(fill, 64);
    rle[at] = (idx << 4) | 0x0F;
    rle
}

#[test]
fn bundled_rle_index_at_or_past_count_is_index_oob() {
    let shadow = PaletteShadow::new();
    // count = 3, one run of index 5 (0x5F) among otherwise valid runs.
    let r = prevalidate_pal_rle(&bundled_payload(5, 3, &tile_runs_with(0, 10, 5)), &shadow);
    assert_eq!(r.unwrap_err(), DecodeErrorCode::IndexOob);
    // The boundary: index == count is out, index == count - 1 is in.
    let r = prevalidate_pal_rle(&bundled_payload(5, 3, &tile_runs_with(0, 63, 3)), &shadow);
    assert_eq!(r.unwrap_err(), DecodeErrorCode::IndexOob);
    let ok = prevalidate_pal_rle(&bundled_payload(5, 3, &tile_runs_with(0, 63, 2)), &shadow);
    assert!(ok.is_ok(), "index count-1 must pass: {ok:?}");
}

#[test]
fn thin_rle_index_at_or_past_the_shadow_count_is_index_oob() {
    let mut shadow = PaletteShadow::new();
    shadow.put(7, 2);
    let r = prevalidate_pal_rle(&thin_payload(7, &tile_runs_with(0, 0, 2)), &shadow);
    assert_eq!(r.unwrap_err(), DecodeErrorCode::IndexOob);
    let ok = prevalidate_pal_rle(&thin_payload(7, &tile_runs_with(0, 0, 1)), &shadow);
    assert!(ok.is_ok(), "index count-1 must pass: {ok:?}");
}

#[test]
fn indices_raw_either_nibble_at_or_past_count_is_index_oob() {
    let mut shadow = PaletteShadow::new();
    shadow.put(9, 4);
    // Every position, both nibbles: a check that scans only one nibble, or
    // only part of the buffer, misses one of these.
    for pos in [0usize, 1, 255, 510, 511] {
        for byte in [0xF0u8, 0x0F, 0x40, 0x04] {
            let mut indices = vec![0x33u8; 512]; // index 3 = count-1: valid
            indices[pos] = byte;
            let r = prevalidate_pal_rle(&indices_raw_payload(9, &indices), &shadow);
            assert_eq!(
                r.unwrap_err(),
                DecodeErrorCode::IndexOob,
                "byte {byte:#04x} at {pos}"
            );
        }
    }
    let ok = prevalidate_pal_rle(&indices_raw_payload(9, &[0x33u8; 512]), &shadow);
    assert!(
        ok.is_ok(),
        "index count-1 in both nibbles must pass: {ok:?}"
    );
}

#[test]
fn rle_past_1024_pixels_is_overshoot_and_short_of_it_is_undershoot() {
    let shadow = PaletteShadow::new();
    // 1025 pixels: 64 full runs, then one run of 1.
    let mut over = runs_of(0, 64);
    over.push(0x00);
    assert_eq!(
        prevalidate_pal_rle(&bundled_payload(1, 1, &over), &shadow).unwrap_err(),
        DecodeErrorCode::RleOvershoot
    );
    // 1023 pixels: 63 full runs, then one run of 15.
    let mut under = runs_of(0, 63);
    under.push(0x0E);
    assert_eq!(
        prevalidate_pal_rle(&bundled_payload(1, 1, &under), &shadow).unwrap_err(),
        DecodeErrorCode::RleUndershoot
    );
    // Control: exactly 1024 passes.
    assert!(prevalidate_pal_rle(&bundled_payload(1, 1, &runs_of(0, 64)), &shadow).is_ok());
    // No RLE bytes at all is also short.
    assert_eq!(
        prevalidate_pal_rle(&bundled_payload(1, 1, &[]), &shadow).unwrap_err(),
        DecodeErrorCode::RleUndershoot
    );
}

#[test]
fn rejected_bundled_payload_does_not_populate_the_palette() {
    // `decode_pal_rle_tile` applies the upsert only after prevalidation, so an
    // out-of-range tile leaves neither the shadow nor the table touched.
    let mut shadow = PaletteShadow::new();
    let mut palettes = [[[0u8; 4]; 16]; 256];
    let r = decode_pal_rle_tile(
        &bundled_payload(5, 3, &tile_runs_with(0, 10, 5)),
        &mut shadow,
        &mut palettes,
    );
    assert_eq!(r.unwrap_err(), DecodeErrorCode::IndexOob);
    assert!(!shadow.has(5));
    assert_eq!(palettes[5][0], [0u8; 4]);
}

// ── Differential: the client's accept set equals protocol's decode_pal_rle ───

mod differential {
    use super::*;
    use ghostframe_protocol::codec::pal_rle::{
        decode_pal_rle, PalRleDecodeError, PaletteEntry, MAX_PALETTE_COUNT,
    };
    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
    use std::cell::RefCell;

    /// The class a payload was built to land in. Seven, drawn uniformly, so the
    /// generator reaches each outcome in about 1/7 of the cases rather than
    /// almost always producing `Truncated` or `PixelCountMismatch`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Aim {
        Ok,
        IndexOob,
        Overshoot,
        Undershoot,
        CountRange,
        Uncached,
        Truncated,
    }
    const AIMS: [Aim; 7] = [
        Aim::Ok,
        Aim::IndexOob,
        Aim::Overshoot,
        Aim::Undershoot,
        Aim::CountRange,
        Aim::Uncached,
        Aim::Truncated,
    ];

    #[derive(Debug, Clone)]
    struct Case {
        aim: Aim,
        palette_id: u8,
        /// Palette size for the bundled header, or the cached size for thin.
        count: u8,
        /// Source of run lengths and indices.
        runs: Vec<(u8, u8)>,
        /// Extra random bytes to append (stress the "anything after" paths).
        junk: Vec<u8>,
        /// Which RLE byte to corrupt, where the aim needs one.
        at: usize,
        bundled: bool,
    }

    fn case_strategy() -> impl Strategy<Value = Case> {
        (
            0usize..AIMS.len(),
            any::<u8>(),
            1u8..=16,
            proptest::collection::vec(any::<(u8, u8)>(), 0..40),
            proptest::collection::vec(any::<u8>(), 0..6),
            any::<usize>(),
            any::<bool>(),
        )
            .prop_map(|(aim, palette_id, count, runs, junk, at, bundled)| Case {
                aim: AIMS[aim],
                palette_id,
                count,
                runs,
                junk,
                at,
                bundled,
            })
    }

    /// RLE bytes covering exactly 1024 pixels, every index `< count`.
    fn valid_rle(runs: &[(u8, u8)], count: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let mut left = 1024usize;
        let mut i = 0;
        while left > 0 {
            let (a, b) = if runs.is_empty() {
                (0, 15)
            } else {
                runs[i % runs.len()]
            };
            i += 1;
            let run = (((b & 0x0F) as usize) + 1).min(left);
            out.push(((a % count) << 4) | (run as u8 - 1));
            left -= run;
        }
        out
    }

    /// Colour of palette entry `i`: distinct per index, so a wrong index in
    /// the expansion shows up as a wrong pixel. Every fourth entry has alpha 0
    /// (what a BGRX capture leaves in the X byte), the rest are opaque: the
    /// alpha-0 entries are where the protocol decoder's pixel differs from the
    /// palette's own bytes (see `expected_pixel`).
    fn colour(i: usize) -> [u8; 4] {
        let alpha = if i % 4 == 3 { 0x00 } else { 0xFF };
        [i as u8 + 1, 0x10 + i as u8, 0x20 + i as u8, alpha]
    }

    /// The pixel `decode_pal_rle` writes for a palette entry's raw bytes: the
    /// entry itself, except that alpha 0 (a BGRX capture's unused byte) becomes
    /// 255 (design section 7). The oracle must apply the same rule, or every
    /// accepted payload that uses an alpha-0 entry reads as a mismatch.
    fn expected_pixel(mut raw: [u8; 4]) -> [u8; 4] {
        if raw[3] == 0 {
            raw[3] = 255;
        }
        raw
    }

    /// Build the wire payload and the shadow it is validated against.
    fn build(c: &Case) -> (Vec<u8>, PaletteShadow, Option<PaletteEntry>) {
        let mut shadow = PaletteShadow::new();
        let mut cached = None;
        // Thin cases need a cache; the Uncached aim leaves it empty.
        let bundled = match c.aim {
            Aim::CountRange => true,
            Aim::Uncached => false,
            _ => c.bundled,
        };
        if !bundled && c.aim != Aim::Uncached {
            shadow.put(c.palette_id, c.count);
            let mut entry = PaletteEntry {
                count: c.count,
                ..Default::default()
            };
            for i in 0..MAX_PALETTE_COUNT {
                entry.colors[i] = colour(i);
            }
            cached = Some(entry);
        }
        let mut rle = valid_rle(&c.runs, c.count);
        match c.aim {
            Aim::IndexOob if c.count < 16 => {
                let at = c.at % rle.len();
                // idx in [count, 15]
                let bad = c.count + (c.junk.first().copied().unwrap_or(0) % (16 - c.count));
                rle[at] = (bad << 4) | (rle[at] & 0x0F);
            }
            Aim::IndexOob => {
                // count == 16 cannot be exceeded by a nibble: shrink the
                // palette instead so the same RLE is out of range.
                return build(&Case {
                    count: 8,
                    ..c.clone()
                });
            }
            Aim::Overshoot => rle.push((c.junk.first().copied().unwrap_or(0) % c.count) << 4),
            Aim::Undershoot => {
                let drop = 1 + c.at % 3.min(rle.len());
                rle.truncate(rle.len() - drop);
            }
            _ => {}
        }

        let mut p = vec![if bundled { 0x01 } else { 0x00 }, c.palette_id];
        match c.aim {
            Aim::CountRange => {
                let bad = [0u8, 17, 18, 100, 255][c.at % 5];
                p.push(bad);
                p.extend(std::iter::repeat_n(0xAB, 4 * 16));
            }
            Aim::Truncated => {
                // Header cut short in one of the places it can be.
                match c.at % 3 {
                    0 => p.truncate(c.at % 2),         // 0 or 1 bytes: no flags/id
                    1 => p = vec![0x01, c.palette_id], // bundled, no count byte
                    _ => {
                        // bundled, count byte, palette one byte short
                        p = vec![0x01, c.palette_id, c.count];
                        p.extend(std::iter::repeat_n(0xCD, 4 * c.count as usize - 1));
                    }
                }
                return (p, shadow, cached);
            }
            _ if bundled => {
                p.push(c.count);
                for i in 0..c.count as usize {
                    p.extend_from_slice(&colour(i));
                }
            }
            _ => {}
        }
        p.extend_from_slice(&rle);
        (p, shadow, cached)
    }

    #[derive(Debug, Default)]
    struct Hits {
        total: usize,
        ok: usize,
        oob: usize,
        over: usize,
        under: usize,
        count_range: usize,
        uncached: usize,
        truncated: usize,
        /// Accepted cases that painted a palette entry with alpha 0.
        alpha0: usize,
    }

    fn check(payload: &[u8], shadow: &PaletteShadow, cached: Option<&PaletteEntry>, h: &mut Hits) {
        let client = prevalidate_pal_rle(payload, shadow);
        let proto = decode_pal_rle(payload, cached);
        h.total += 1;
        match (&client, &proto) {
            (Ok(v), Ok(d)) => {
                h.ok += 1;
                // Same palette upserted, or none.
                assert_eq!(
                    v.palette_upsert.is_some(),
                    d.updated_palette.is_some(),
                    "{payload:02x?}"
                );
                // Same picture: the client's packed indices, looked up in the
                // palette the payload used, are protocol's pixels. A nibble
                // order or run-length slip in the expansion fails here.
                let colours: Vec<[u8; 4]> = match (&v.palette_upsert, cached) {
                    (Some(up), _) => up
                        .chunks_exact(4)
                        .map(|c| [c[0], c[1], c[2], c[3]])
                        .collect(),
                    (None, Some(e)) => e.colors.to_vec(),
                    (None, None) => unreachable!("an Ok thin payload had a cached palette"),
                };
                let mut painted_alpha0 = false;
                for px in 0..1024usize {
                    let byte = v.indices[px >> 1];
                    let idx = if px & 1 == 0 { byte & 0x0F } else { byte >> 4 };
                    painted_alpha0 |= colours[idx as usize][3] == 0;
                    assert_eq!(
                        &d.pixels[px * 4..px * 4 + 4],
                        &expected_pixel(colours[idx as usize]),
                        "pixel {px}: {payload:02x?}"
                    );
                }
                h.alpha0 += usize::from(painted_alpha0);
            }
            (Err(c), Err(p)) => {
                let want_ok = match p {
                    PalRleDecodeError::IndexOutOfRange { .. } => {
                        h.oob += 1;
                        *c == DecodeErrorCode::IndexOob
                    }
                    PalRleDecodeError::PixelCountMismatch { decoded } => {
                        if *decoded > 1024 {
                            h.over += 1;
                            *c == DecodeErrorCode::RleOvershoot
                        } else {
                            h.under += 1;
                            *c == DecodeErrorCode::RleUndershoot
                        }
                    }
                    PalRleDecodeError::PaletteCountOutOfRange(_) => {
                        h.count_range += 1;
                        *c == DecodeErrorCode::CountOutOfRange
                    }
                    PalRleDecodeError::UncachedPalette(_) => {
                        h.uncached += 1;
                        *c == DecodeErrorCode::ThinUncachedPalette
                    }
                    // Short of the 2-byte header: PayloadTooShort. Short inside a
                    // bundled palette (offset >= 2): BundledTruncated.
                    PalRleDecodeError::Truncated { offset, .. } => {
                        h.truncated += 1;
                        if *offset == 0 {
                            *c == DecodeErrorCode::PayloadTooShort
                        } else {
                            *c == DecodeErrorCode::BundledTruncated
                        }
                    }
                };
                assert!(want_ok, "client {c:?} vs protocol {p:?} on {payload:02x?}");
            }
            _ => panic!(
                "accept sets differ: client {:?} vs protocol {:?} on {payload:02x?}",
                client.as_ref().map(|_| ()),
                proto.as_ref().map(|_| ())
            ),
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
    )]
    fn client_and_protocol_decoders_agree_on_flags_0_and_1() {
        let hits = RefCell::new(Hits::default());
        // Fixed seed: the class shares below are a property of the generator,
        // and a CI run must not be the one that finds them low.
        let mut runner = TestRunner::new_with_rng(
            Config {
                cases: 4000,
                ..Config::default()
            },
            TestRng::from_seed(RngAlgorithm::ChaCha, &[0x5A; 32]),
        );
        runner
            .run(&case_strategy(), |c| {
                let (payload, shadow, cached) = build(&c);
                check(&payload, &shadow, cached.as_ref(), &mut hits.borrow_mut());
                Ok(())
            })
            .unwrap();
        let h = hits.into_inner();
        for (name, n) in [
            ("ok", h.ok),
            ("index oob", h.oob),
            ("overshoot", h.over),
            ("undershoot", h.under),
            ("count out of range", h.count_range),
            ("uncached", h.uncached),
            ("truncated", h.truncated),
        ] {
            assert!(
                n * 10 >= h.total,
                "the generator reached `{name}` in {n} of {} cases (< 10%): {h:?}",
                h.total
            );
        }
        // The alpha-0 rule is exercised, not just present: `colour()` gives every
        // fourth entry alpha 0, and an accepted case must have painted one.
        assert!(
            h.alpha0 > 0,
            "no accepted case painted an alpha-0 entry: {h:?}"
        );
        // Flags 0x00 / 0x01 only: MAX_PALETTE_COUNT is the palette's own bound.
        assert_eq!(MAX_PALETTE_COUNT, 16);
    }

    /// Regression for the `random_payloads_agree` flake (PR #406's CI): a
    /// palette entry with alpha 0 reads back from `decode_pal_rle` as alpha 255,
    /// and the oracle compared it with the entry's raw bytes. The proptest hit
    /// it whenever a random body happened to decode (about 0.5% of cases, so
    /// about 70% of runs of 256), because its cached palette was all zeros.
    /// Fixed payloads here, so the accepted path with an alpha-0 entry is
    /// reached every run.
    #[test]
    fn alpha_zero_palette_entry_reads_opaque_in_both_decoders() {
        let rle = vec![0x0Fu8; 64]; // 64 x (index 0, run 16) = 1024 pixels

        // Thin: a cached palette whose only entry is [0, 0, 0, 0].
        let mut shadow = PaletteShadow::new();
        shadow.put(7, 1);
        let cached = PaletteEntry {
            count: 1,
            ..Default::default()
        };
        let thin = thin_payload(7, &rle);
        let mut h = Hits::default();
        check(&thin, &shadow, Some(&cached), &mut h);
        assert_eq!(h.ok, 1, "the thin payload must be accepted: {h:?}");
        let d = decode_pal_rle(&thin, Some(&cached)).unwrap();
        assert_eq!(
            &d.pixels[..4],
            &[0, 0, 0, 255],
            "protocol forces alpha 0 to 255"
        );

        // Bundled: the same entry arrives in the payload, with non-zero colour.
        let mut bundled = vec![0x01u8, 9, 1, 0x12, 0x34, 0x56, 0x00];
        bundled.extend_from_slice(&rle);
        let mut h = Hits::default();
        check(&bundled, &PaletteShadow::new(), None, &mut h);
        assert_eq!(h.ok, 1, "the bundled payload must be accepted: {h:?}");
        let d = decode_pal_rle(&bundled, None).unwrap();
        assert_eq!(&d.pixels[..4], &[0x12, 0x34, 0x56, 255]);
    }

    proptest! {
        /// Unstructured bytes against any cached count: accept sets still agree.
        #[test]
        fn random_payloads_agree(
            flag in 0u8..=1,
            id in any::<u8>(),
            cached in 0u8..=16,
            body in proptest::collection::vec(any::<u8>(), 0..200),
        ) {
            let mut payload = vec![flag, id];
            payload.extend(body);
            let mut shadow = PaletteShadow::new();
            let mut entry = None;
            if cached > 0 {
                shadow.put(id, cached);
                // Distinct colours, not the all-zero default: with every entry
                // equal, a wrong index in the expansion compares equal.
                let mut e = PaletteEntry { count: cached, ..Default::default() };
                for (i, slot) in e.colors.iter_mut().enumerate() {
                    *slot = colour(i);
                }
                entry = Some(e);
            }
            check(&payload, &shadow, entry.as_ref(), &mut Hits::default());
        }
    }
}
