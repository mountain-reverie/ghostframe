#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fuzzes the tile decoders directly, with attacker-controlled payload bytes.
//!
//! `handle_udp` is the other target here, but it fuzzes an unconnected
//! `ClientNet`: with no established connection, quinn-proto discards packets
//! during header parsing, so tile payloads are never reached (measured
//! `cov: 674` after 20k runs, all of it in packet-header territory). quinn is
//! also already fuzzed heavily upstream.
//!
//! These decoders are the interesting surface for *this* protocol: they take
//! bytes straight off the wire and do index arithmetic, run-length expansion
//! and palette lookups against them. They are also pure functions, so unlike
//! a browserless scene a crash found here reproduces exactly from its input.
//!
//! It also holds the client's PalRle prevalidation to the server's parity
//! decoder (`decode_pal_rle`) on flags 0 and 1: the same payloads are
//! accepted and rejected, the same picture comes out, and each rejection
//! carries the code that matches the protocol error (review 2026-11-25, WP-2
//! and WP-5).

use ghostframe_client_core::cdf53_prevalidate::{
    decode_cdf53_wire, prevalidate_cdf53, validate_cdf53,
};
use ghostframe_client_core::pal_rle_decode::{decode_pal_rle_tile, prevalidate_pal_rle};
use ghostframe_client_core::palette_shadow::PaletteShadow;
use ghostframe_client_core::DecodeErrorCode;
use ghostframe_protocol::codec::pal_rle::{
    decode_pal_rle, PalRleDecodeError, PaletteEntry, MAX_PALETTE_COUNT,
};
use ghostframe_protocol::codec::solid::decode_solid;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Input layout: byte 0 and 1 steer the CDF53 header fields (generation and
    // pass), byte 2 says what palette the differential's cache holds, and the
    // rest is the payload. A short input still exercises the "too short" paths,
    // which is why this does not bail out on len < 3.
    let (generation, pass_idx) = match data {
        [a, b, ..] => (*a & 0x0F, *b & 0x0F),
        _ => (0, 0),
    };
    let cached_count = data.get(2).copied().unwrap_or(0);
    let payload = data.get(3..).unwrap_or(&[]);

    // None of these may panic on any input.
    let _ = decode_solid(payload);
    let pre = prevalidate_cdf53(payload, generation, pass_idx);

    // The validate-only route the native net thread uses must agree with the
    // expanding one on every input: same verdict, same error, and the planes
    // the decode thread later expands must be the planes prevalidation made.
    let val = validate_cdf53(payload, pass_idx);
    match (&pre, &val) {
        (Ok(pre), Ok(info)) => {
            assert_eq!(pre.present_passes, info.present_passes);
            let mut planes = [0u8; 384];
            decode_cdf53_wire(&payload[info.streams.clone()], &mut planes)
                .expect("validated streams expand");
            assert_eq!(&planes[..], &pre.bit_planes[..]);
        }
        (Err(a), Err(b)) => assert_eq!(a, b),
        _ => panic!("validate_cdf53 and prevalidate_cdf53 disagree"),
    }

    let shadow = PaletteShadow::new();
    let _ = prevalidate_pal_rle(payload, &shadow);

    // The full decode mutates palette state, so it gets its own shadow and
    // table; a 16 KiB table on the stack would risk overflow, hence the box.
    let mut shadow = PaletteShadow::new();
    let mut palettes = Box::new([[[0u8; 4]; 16]; 256]);
    let _ = decode_pal_rle_tile(payload, &mut shadow, &mut palettes);

    differential(cached_count, payload);
});

/// Colour of palette entry `i`: distinct per index, alpha opaque, so a wrong
/// index in the expansion shows up as a wrong pixel.
fn colour(i: usize) -> [u8; 4] {
    [i as u8 + 1, 0x10 + i as u8, 0x20 + i as u8, 0xFF]
}

/// The client's PalRle prevalidation against the protocol crate's decoder.
fn differential(cached_count: u8, payload: &[u8]) {
    // The differential covers the thin (flags 0) and bundled (flags 1) forms;
    // `indices_raw` (flags 2) has no protocol decoder to compare with.
    if payload.len() < 2 || payload[0] > 1 {
        return;
    }
    // The input's third byte picks the palette the cache holds for the
    // payload's id: 0 or 17+ means "nothing cached".
    let count = cached_count % 20;
    let mut shadow = PaletteShadow::new();
    let mut cached = None;
    if (1..=16).contains(&count) {
        shadow.put(payload[1], count);
        let mut entry = PaletteEntry {
            count,
            ..Default::default()
        };
        for i in 0..MAX_PALETTE_COUNT {
            entry.colors[i] = colour(i);
        }
        cached = Some(entry);
    }

    let client = prevalidate_pal_rle(payload, &shadow);
    let proto = decode_pal_rle(payload, cached.as_ref());
    match (&client, &proto) {
        (Ok(v), Ok(d)) => {
            assert_eq!(v.palette_upsert.is_some(), d.updated_palette.is_some());
            let colours: Vec<[u8; 4]> = match (&v.palette_upsert, &cached) {
                (Some(up), _) => up
                    .chunks_exact(4)
                    .map(|c| [c[0], c[1], c[2], c[3]])
                    .collect(),
                (None, Some(e)) => e.colors.to_vec(),
                (None, None) => unreachable!("an Ok thin payload had a cached palette"),
            };
            for px in 0..1024usize {
                let byte = v.indices[px >> 1];
                let idx = if px & 1 == 0 { byte & 0x0F } else { byte >> 4 };
                // A bundled palette carries whatever alpha byte the payload
                // has; the protocol decoder maps alpha 0 to opaque (the BGRX
                // quirk, design section 7) and keeps any other value.
                let c = colours[idx as usize];
                let alpha = if c[3] == 0 { 0xFF } else { c[3] };
                assert_eq!(&d.pixels[px * 4..px * 4 + 4], &[c[0], c[1], c[2], alpha]);
            }
        }
        (Err(c), Err(p)) => {
            let agrees = match p {
                PalRleDecodeError::IndexOutOfRange { .. } => *c == DecodeErrorCode::IndexOob,
                PalRleDecodeError::PixelCountMismatch { decoded } => {
                    if *decoded > 1024 {
                        *c == DecodeErrorCode::RleOvershoot
                    } else {
                        *c == DecodeErrorCode::RleUndershoot
                    }
                }
                PalRleDecodeError::PaletteCountOutOfRange(_) => {
                    *c == DecodeErrorCode::CountOutOfRange
                }
                PalRleDecodeError::UncachedPalette(_) => *c == DecodeErrorCode::ThinUncachedPalette,
                PalRleDecodeError::Truncated { offset, .. } => {
                    if *offset == 0 {
                        *c == DecodeErrorCode::PayloadTooShort
                    } else {
                        *c == DecodeErrorCode::BundledTruncated
                    }
                }
            };
            assert!(agrees, "client {c:?} vs protocol {p:?}");
        }
        _ => panic!(
            "accept sets differ: client {:?} vs protocol {:?}",
            client.as_ref().map(|_| ()),
            proto.as_ref().map(|_| ())
        ),
    }
}
