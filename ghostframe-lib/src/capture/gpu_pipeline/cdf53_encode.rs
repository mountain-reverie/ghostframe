// SPDX-License-Identifier: AGPL-3.0-or-later
//! CDF 5/3 tile encode on the GPU: what the host reads back, and how it is
//! checked before anything is sent.
//!
//! `cdf53_encode.comp` writes, per list slot, a record of [`RECORD_WORDS`]
//! `u32` and the tile's payload: the concatenation of the passes
//! `cdf53::encode_passes_sparse` returns, in ascending pass order, at a 4-byte
//! aligned offset of one payload buffer. Record words:
//!
//! ```text
//! 0       byte offset of the payload       1  byte length
//! 2       present_passes (low 16) | status << 16   (0 ok, 1 no room)
//! 3..=9   per-pass byte lengths, u16 x 14, pass 0 in the low half of word 3
//! 10      the tile index the slot encoded (what the shader read from its list)
//! 11      zero
//! ```
//!
//! The record is GPU-written memory: [`decode_record`] checks all of it and
//! never reads past what the shader reports as used.

use crate::encoder::cdf53::{self, CDF53_PASS_COUNT, MAX_PASS_PAYLOAD};

/// One CDF 5/3 tile's passes, encoded: what `cdf53::encode_passes_sparse`
/// returns. `passes` is sorted by pass index; pass 0 is always present and its
/// payload starts with the 2-byte big-endian `present_passes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cdf53Encoded {
    pub present_passes: u16,
    pub passes: Vec<(u8, Vec<u8>)>,
}

impl Cdf53Encoded {
    /// The CPU encoder's result for a 32x32 BGRA tile: the oracle the GPU
    /// encode is held to, byte for byte (the start-up self-test and the tests).
    pub(crate) fn of_tile(tile_bgra: &[u8]) -> Self {
        let (present_passes, passes) = cdf53::encode_passes_sparse(&cdf53::forward(tile_bgra));
        Self {
            present_passes,
            passes,
        }
    }
}

/// `u32` words per list slot in a records buffer.
pub(crate) const RECORD_WORDS: usize = 12;

/// The most payload bytes one tile can take: every pass at its ceiling.
pub(crate) const MAX_TILE_PAYLOAD: usize = CDF53_PASS_COUNT * MAX_PASS_PAYLOAD;

/// Why a record was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum RecordError {
    /// The shader reported a status; 1 is "no room in the payload buffer".
    #[error("the shader reported status {0}")]
    Status(u32),
    /// The offset is not a multiple of 4.
    #[error("the payload offset is not 4-byte aligned")]
    Misaligned,
    /// The payload runs past what the shader reports as used.
    #[error("the payload runs past the bytes the shader handed out")]
    OutOfRange,
    /// The reserved word is not zero.
    #[error("the reserved record word is not zero")]
    Reserved,
    /// The record names another tile than the one the slot was listed for.
    #[error("the record is for tile {found}, not tile {expected}")]
    WrongTile { expected: u32, found: u32 },
    /// Pass 0, which carries `present_passes`, is not marked present.
    #[error("pass 0 is not marked present")]
    Pass0Missing,
    /// A bit at or above `CDF53_PASS_COUNT` is set in `present_passes`.
    #[error("present_passes has a bit past the last pass")]
    UnknownPass,
    /// The per-pass lengths do not add up to the record's length.
    #[error("the per-pass lengths do not add up to the payload length")]
    LengthsDisagree,
    /// A pass not marked present has bytes.
    #[error("a pass that is not present has bytes")]
    AbsentPassHasBytes,
    /// A pass marked present has no bytes.
    #[error("a pass that is present has no bytes")]
    PresentPassEmpty,
    /// Pass 0 does not start with the big-endian `present_passes`.
    #[error("pass 0 does not start with present_passes")]
    PrefixMismatch,
    /// A pass's three channel streams do not add up to its length.
    #[error("a pass's three channel streams do not add up to its length")]
    StreamLengths,
    /// A channel stream does not RLE-decode to exactly one 128-byte bit-plane.
    #[error("a channel stream does not expand to 128 bytes")]
    StreamExpansion,
}

/// Slot `slot` of a mapped output set: its record, from `records`, checked
/// against `payload` and the shader's byte counter `used`, and against `tile`,
/// the flat index of the tile the slot was listed for, then cut into passes.
/// `None` when the slot's record is not inside `records`.
pub(crate) fn decode_slot(
    records: &[u32],
    payload: &[u8],
    used: u32,
    slot: usize,
    tile: u32,
) -> Option<Result<Cdf53Encoded, RecordError>> {
    let from = slot.checked_mul(RECORD_WORDS)?;
    let rec: &[u32; RECORD_WORDS] = records
        .get(from..from.checked_add(RECORD_WORDS)?)?
        .try_into()
        .ok()?;
    Some(decode_record(rec, payload, used as usize, tile))
}

/// Check one slot's record against the payload buffer and cut the payload into
/// passes. `used` is the shader's byte counter; nothing at or past
/// `min(used, payload.len())` is read. `tile` is the flat index of the tile
/// the slot was listed for: the record must name it (word 10), so a record
/// written for, or left over from, another tile is not sent as this one.
pub(crate) fn decode_record(
    rec: &[u32; RECORD_WORDS],
    payload: &[u8],
    used: usize,
    tile: u32,
) -> Result<Cdf53Encoded, RecordError> {
    let status = rec[2] >> 16;
    if status != 0 {
        return Err(RecordError::Status(status));
    }
    // The low 16 bits, so the cast loses nothing.
    let present = (rec[2] & 0xFFFF) as u16;
    let (off, len) = (rec[0] as usize, rec[1] as usize);
    if !off.is_multiple_of(4) {
        return Err(RecordError::Misaligned);
    }
    match off.checked_add(len) {
        Some(end) if end <= used.min(payload.len()) => {}
        _ => return Err(RecordError::OutOfRange),
    }
    if rec[11] != 0 {
        return Err(RecordError::Reserved);
    }
    if rec[10] != tile {
        return Err(RecordError::WrongTile {
            expected: tile,
            found: rec[10],
        });
    }
    if present & 1 == 0 {
        return Err(RecordError::Pass0Missing);
    }
    if u32::from(present) >> CDF53_PASS_COUNT != 0 {
        return Err(RecordError::UnknownPass);
    }
    let lens: Vec<usize> = (0..CDF53_PASS_COUNT)
        .map(|p| ((rec[3 + p / 2] >> (16 * (p % 2))) & 0xFFFF) as usize)
        .collect();
    if lens.iter().sum::<usize>() != len {
        return Err(RecordError::LengthsDisagree);
    }
    let mut passes = Vec::with_capacity(present.count_ones() as usize);
    let mut at = off;
    for (p, &l) in lens.iter().enumerate() {
        if present & (1 << p) == 0 {
            if l != 0 {
                return Err(RecordError::AbsentPassHasBytes);
            }
            continue;
        }
        if l == 0 {
            return Err(RecordError::PresentPassEmpty);
        }
        let bytes = &payload[at..at + l];
        if p == 0 && bytes.get(..2) != Some(&present.to_be_bytes()[..]) {
            return Err(RecordError::PrefixMismatch);
        }
        check_streams(bytes, p == 0)?;
        passes.push((p as u8, bytes.to_vec()));
        at += l;
    }
    Ok(Cdf53Encoded {
        present_passes: present,
        passes,
    })
}

/// The bytes of one channel's bit-plane (1024 coefficient bits).
const PLANE_BYTES: usize = 128;

/// `cdf53::rle_expanded_len` of three streams at once. One scan is a chain of
/// dependent loads (the next token's place depends on this token), which on a
/// payload of tens of megabytes a second is the whole cost of the check;
/// three independent chains in one loop overlap. The same arithmetic, so the
/// same counts, to the quirk of a lone trailing escape (a test pins it).
fn expanded_len_3(s: [&[u8]; 3]) -> [usize; 3] {
    let step = |t: u8, n: &mut usize, i: &mut usize| {
        let t = usize::from(t);
        *n += 1 + (t >> 7) * (t & 0x7F);
        *i += 1 + usize::from(t == 0x7F);
    };
    let (mut n, mut i) = ([0usize; 3], [0usize; 3]);
    while i[0] < s[0].len() && i[1] < s[1].len() && i[2] < s[2].len() {
        for k in 0..3 {
            step(s[k][i[k]], &mut n[k], &mut i[k]);
        }
    }
    for k in 0..3 {
        while i[k] < s[k].len() {
            step(s[k][i[k]], &mut n[k], &mut i[k]);
        }
        // An escape with nothing after it ends the stream without a byte.
        if i[k] > s[k].len() {
            n[k] -= 1;
        }
        n[k] = n[k].min(PLANE_BYTES + 1);
    }
    n
}

/// Check that `pass` is laid out as `encode_passes_sparse` writes it: the
/// 2-byte `present_passes` prefix when `has_prefix` (pass 0), then three channel
/// streams, each a 2-byte big-endian length and that many bytes, ending exactly
/// at the end of the pass; and that each stream RLE-decodes to exactly one
/// 128-byte bit-plane (the count of `cdf53::rle_expanded_len`, which the
/// client's prevalidation uses too), so a short or long stream cannot reach the
/// client's decoder.
fn check_streams(pass: &[u8], has_prefix: bool) -> Result<(), RecordError> {
    let mut at = if has_prefix { 2usize } else { 0 };
    let mut streams: [&[u8]; 3] = [&[]; 3];
    for stream in &mut streams {
        let Some(head) = pass.get(at..).and_then(|r| r.get(..2)) else {
            return Err(RecordError::StreamLengths);
        };
        let n = usize::from(u16::from_be_bytes([head[0], head[1]]));
        let end = match at.checked_add(2).and_then(|a| a.checked_add(n)) {
            Some(end) if end <= pass.len() => end,
            _ => return Err(RecordError::StreamLengths),
        };
        *stream = &pass[at + 2..end];
        at = end;
    }
    if at != pass.len() {
        return Err(RecordError::StreamLengths);
    }
    if expanded_len_3(streams) != [PLANE_BYTES; 3] {
        return Err(RecordError::StreamExpansion);
    }
    Ok(())
}

/// One 32x32 BGRA tile of pattern `kind` (0..=7); `seed` varies the noise, the
/// impulse's corner and the gradient's phase (the flat and striped patterns do
/// not depend on it).
/// The patterns hit the transform's edges: flat extremes, maximal
/// high-pass energy (checkerboard, stripes), a lone corner impulse
/// (mirror boundary), full-range noise and a gradient.
pub(crate) fn fixture_tile(kind: u32, seed: u64) -> Vec<u8> {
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
            t[i * 4 + c] = match kind {
                0 => 0,
                1 => 255,
                2 => {
                    if (x + y + c) % 2 == 0 {
                        255
                    } else {
                        0
                    }
                }
                3 => {
                    if x % 2 == 0 {
                        255
                    } else {
                        0
                    }
                }
                4 => {
                    if y % 2 == 0 {
                        255
                    } else {
                        0
                    }
                }
                5 => {
                    // A lone impulse in one corner per seed: both mirror ends.
                    let (cx, cy) = [(0, 0), (31, 0), (0, 31), (31, 31)][(seed % 4) as usize];
                    if x == cx && y == cy { 255 } else { 0 }
                }
                6 => rnd() as u8,
                // A checkerboard of 2x2 blocks: the largest coefficient the 3-level
                // lift reaches here (645, past 512), so pass 4 is present.
                8 => {
                    if ((x / 2 + y / 2) as u64 + seed).is_multiple_of(2) {
                        255
                    } else {
                        0
                    }
                }
                _ => ((x * 8 + y * 3 + c * 40 + seed as usize * 17) % 256) as u8,
            };
        }
        t[i * 4 + 3] = 255;
    }
    t
}

/// What the start-up self-test and the gate encode: every fixture kind (flat
/// extremes, maximal high-pass energy, a corner impulse, noise, a gradient, a
/// 2x2-block checkerboard) at four seeds. 36 tiles, one chunk.
pub(crate) fn self_test_tiles() -> Vec<Vec<u8>> {
    (0..9u32)
        .flat_map(|k| (0..4u64).map(move |s| fixture_tile(k, s)))
        .collect()
}

/// Which encode pipeline a processor uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cdf53Encoder {
    /// RLE scans with subgroup shuffles in 32-lane clusters (`cdf53_encode_sg.spv`).
    Subgroup,
    /// RLE scans in workgroup memory, basic compute only (`cdf53_encode_wg.spv`).
    Workgroup,
}

/// What the device says about subgroups, as far as the encode cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubgroupCaps {
    /// `VkPhysicalDeviceSubgroupProperties::subgroupSize`.
    pub(crate) size: u32,
    /// The compute stage has the BASIC, BALLOT, SHUFFLE and SHUFFLE_RELATIVE operations.
    pub(crate) compute_ops: bool,
    /// `VK_EXT_subgroup_size_control`, when present with `subgroupSizeControl` on.
    pub(crate) size_control: Option<SizeControl>,
}

/// `VkPhysicalDeviceSubgroupSizeControlProperties`, the parts used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SizeControl {
    pub(crate) min: u32,
    pub(crate) max: u32,
    /// `requiredSubgroupSizeStages` includes compute.
    pub(crate) compute: bool,
    /// `computeFullSubgroups`: the stage may demand full subgroups, which a
    /// pinned 96-invocation workgroup (3 x 32) needs.
    pub(crate) full_subgroups: bool,
    pub(crate) max_compute_workgroup_subgroups: u32,
}

/// How the subgroup pipeline is created, when it can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubgroupPlan {
    /// The device's own subgroup size is a multiple of 32.
    Native,
    /// Pin the pipeline to 32 lanes with `VK_EXT_subgroup_size_control`.
    Pinned32,
}

/// Whether the subgroup variant can run here, and how. Its RLE scans need the
/// 32 roles of a channel in one aligned 32-lane cluster: a subgroup size that
/// is a multiple of 32, the device's own or pinned.
pub(crate) fn plan_subgroups(c: &SubgroupCaps) -> Option<SubgroupPlan> {
    if !c.compute_ops {
        return None;
    }
    if c.size >= 32 && c.size.is_multiple_of(32) {
        return Some(SubgroupPlan::Native);
    }
    match c.size_control {
        // 96 invocations in 32-lane subgroups is 3 of them.
        Some(s)
            if s.compute
                && s.full_subgroups
                && s.min <= 32
                && 32 <= s.max
                && s.max_compute_workgroup_subgroups >= 3 =>
        {
            Some(SubgroupPlan::Pinned32)
        }
        _ => None,
    }
}

/// Workgroup memory, in 32-bit words, of the arrays both encode variants
/// declare: the tile (`A`, 3 channels x 32 rows x 33), the plane words (`P`),
/// `present_bits`, `slen`, `soff`, `tile_len`, `tile_base`. The test in
/// `cdf53_shader_gen.rs` pins these declarations in `cdf53_encode.comp`.
const SHARED_WORDS_COMMON: u32 = 3 * 32 * 33 + 42 * 32 + 1 + 42 + 42 + 1 + 1;

/// What the workgroup variant adds: the per-word cost and next-non-zero arrays
/// (`S` and `N`, 42 x 32 each).
const SHARED_WORDS_WG_EXTRA: u32 = 2 * 42 * 32;

/// `shared` bytes the subgroup variant declares (18,396); documentation, the
/// check below uses the larger figure.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "documents the figure; asserted by a test")
)]
pub(crate) const SHARED_BYTES_SG: u32 = 4 * SHARED_WORDS_COMMON;

/// `shared` bytes the workgroup variant declares (29,148). It is the variant
/// every device must be able to run (the subgroup one is an optimisation), so
/// this is what a device must offer.
pub(crate) const SHARED_BYTES_WG: u32 = 4 * (SHARED_WORDS_COMMON + SHARED_WORDS_WG_EXTRA);

/// Whether the device's compute limits admit the workgroup variant: a
/// 96-invocation workgroup and `SHARED_BYTES_WG` of workgroup memory. Every
/// Vulkan version (1.0 to 1.4) guarantees only 16 KB of the latter (32 KB is
/// the Roadmap 2026 profile), so this is a real check.
pub(crate) fn device_can_run_encode(
    max_shared_bytes: u32,
    max_invocations: u32,
    max_size_x: u32,
) -> bool {
    max_invocations >= 96 && max_size_x >= 96 && max_shared_bytes >= SHARED_BYTES_WG
}

/// Run the start-up self-test in the order the policy needs and return the
/// variant to use, with the reason when it is not the subgroup one.
///
/// `self_test` runs one variant against the CPU oracle. `have_subgroup` says
/// whether a subgroup pipeline was built. Both failing is `Err` with both
/// reasons: the daemon refuses to start.
pub(crate) fn choose_encoder(
    have_subgroup: bool,
    mut self_test: impl FnMut(Cdf53Encoder) -> Result<(), String>,
) -> Result<(Cdf53Encoder, &'static str), String> {
    let mut sg_failure = None;
    if have_subgroup {
        match self_test(Cdf53Encoder::Subgroup) {
            Ok(()) => return Ok((Cdf53Encoder::Subgroup, "subgroup variant passed")),
            Err(e) => sg_failure = Some(e),
        }
    }
    match self_test(Cdf53Encoder::Workgroup) {
        Ok(()) => Ok((
            Cdf53Encoder::Workgroup,
            if sg_failure.is_some() {
                "the subgroup variant failed its self-test"
            } else {
                "no usable subgroup variant on this device, or GHOSTFRAME_CDF53_RLE=wg"
            },
        )),
        Err(wg) => Err(match sg_failure {
            Some(sg) => format!("subgroup variant: {sg}; workgroup variant: {wg}"),
            None => format!("workgroup variant: {wg}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tile the fixtures' records are for (not 0, which an unwritten word is).
    const TILE: u32 = 7;

    /// The record and payload buffer a correct shader would write for `enc`
    /// at byte offset `off`, for tile [`TILE`].
    fn pack(enc: &Cdf53Encoded, off: usize) -> ([u32; RECORD_WORDS], Vec<u8>) {
        let mut payload = vec![0u8; off];
        let mut rec = [0u32; RECORD_WORDS];
        let mut len = 0usize;
        for (p, bytes) in &enc.passes {
            let p = usize::from(*p);
            rec[3 + p / 2] |= (bytes.len() as u32) << (16 * (p % 2));
            payload.extend_from_slice(bytes);
            len += bytes.len();
        }
        rec[0] = off as u32;
        rec[1] = len as u32;
        rec[2] = u32::from(enc.present_passes);
        rec[10] = TILE;
        (rec, payload)
    }

    /// A valid channel stream of `n` bytes (1 to 3) that RLE-decodes to one
    /// 128-byte plane: a 128-zero run; two runs of 64; a literal and runs of
    /// 63 and 64.
    fn stream(n: usize) -> Vec<u8> {
        let tokens: &[u8] = match n {
            1 => &[0xFF],
            2 => &[0xBF, 0xBF],
            3 => &[0x01, 0xBE, 0xBF],
            _ => panic!("no stream of {n} bytes"),
        };
        tokens.to_vec()
    }

    /// Three streams, each with its 2-byte big-endian length.
    fn body(streams: [Vec<u8>; 3]) -> Vec<u8> {
        let mut v = Vec::new();
        for s in streams {
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend(s);
        }
        v
    }

    /// A tile with passes 0, 1 and 3 present and 2 absent, so absent-pass
    /// tests have a hole to put bytes in. Pass 0 carries its prefix. Every
    /// stream is a valid plane, except that pass 3's first one is `p3_first`.
    fn sample_with(p3_first: Vec<u8>) -> Cdf53Encoded {
        let mut p0 = vec![0, 0b1011];
        p0.extend(body([stream(2), stream(2), stream(2)]));
        Cdf53Encoded {
            present_passes: 0b1011,
            passes: vec![
                (0, p0),
                (1, body([stream(3), stream(3), stream(3)])),
                (3, body([p3_first, stream(1), stream(1)])),
            ],
        }
    }

    fn sample() -> Cdf53Encoded {
        sample_with(stream(1))
    }

    fn decode(rec: &[u32; RECORD_WORDS], payload: &[u8]) -> Result<Cdf53Encoded, RecordError> {
        decode_record(rec, payload, payload.len(), TILE)
    }

    #[test]
    fn a_correct_record_decodes_to_what_was_packed() {
        let enc = sample();
        let (rec, payload) = pack(&enc, 8);
        assert_eq!(decode(&rec, &payload), Ok(enc));
    }

    #[test]
    fn a_status_is_refused() {
        let (mut rec, payload) = pack(&sample(), 0);
        rec[2] |= 1 << 16;
        assert_eq!(decode(&rec, &payload), Err(RecordError::Status(1)));
    }

    #[test]
    fn a_misaligned_offset_is_refused() {
        let (mut rec, mut payload) = pack(&sample(), 4);
        payload.insert(0, 0);
        rec[0] = 2;
        assert_eq!(decode(&rec, &payload), Err(RecordError::Misaligned));
    }

    #[test]
    fn bytes_past_the_used_counter_are_never_read() {
        let (rec, payload) = pack(&sample(), 4);
        assert_eq!(
            decode_record(&rec, &payload, payload.len() - 1, TILE),
            Err(RecordError::OutOfRange)
        );
        let mut huge = rec;
        huge[1] = u32::MAX;
        assert_eq!(
            decode_record(&huge, &payload, usize::MAX, TILE),
            Err(RecordError::OutOfRange)
        );
        let mut wrapping = rec;
        wrapping[0] = u32::MAX - 3;
        assert_eq!(
            decode_record(&wrapping, &payload, usize::MAX, TILE),
            Err(RecordError::OutOfRange)
        );
    }

    #[test]
    fn a_reserved_word_must_be_zero() {
        let (mut rec, payload) = pack(&sample(), 0);
        rec[11] = 1;
        assert_eq!(decode(&rec, &payload), Err(RecordError::Reserved));
    }

    /// A record that names another tile than the slot was listed for, or none
    /// (word 10 still zero, as an unwritten record is), is refused.
    #[test]
    fn a_record_for_another_tile_is_refused() {
        for found in [0, TILE + 1, TILE ^ 0x8000_0000, u32::MAX] {
            let (mut rec, payload) = pack(&sample(), 0);
            rec[10] = found;
            assert_eq!(
                decode(&rec, &payload),
                Err(RecordError::WrongTile {
                    expected: TILE,
                    found
                })
            );
        }
        // The same record is right for the tile it names.
        let (rec, payload) = pack(&sample(), 0);
        assert_eq!(
            decode_record(&rec, &payload, payload.len(), TILE + 1),
            Err(RecordError::WrongTile {
                expected: TILE + 1,
                found: TILE
            })
        );
        assert_eq!(
            decode_record(&rec, &payload, payload.len(), TILE),
            Ok(sample())
        );
    }

    #[test]
    fn pass_zero_must_be_present() {
        let (mut rec, payload) = pack(&sample(), 0);
        rec[2] &= !1;
        assert_eq!(decode(&rec, &payload), Err(RecordError::Pass0Missing));
    }

    #[test]
    fn a_bit_past_the_last_pass_is_refused() {
        let (mut rec, payload) = pack(&sample(), 0);
        rec[2] |= 1 << 14;
        assert_eq!(decode(&rec, &payload), Err(RecordError::UnknownPass));
    }

    #[test]
    fn lengths_that_do_not_add_up_are_refused() {
        let (mut rec, mut payload) = pack(&sample(), 0);
        rec[1] += 1;
        payload.push(0);
        assert_eq!(decode(&rec, &payload), Err(RecordError::LengthsDisagree));
    }

    #[test]
    fn an_absent_pass_with_bytes_is_refused() {
        let enc = sample();
        assert_eq!(enc.present_passes & (1 << 2), 0, "fixture: pass 2 absent");
        let (mut rec, mut payload) = pack(&enc, 0);
        rec[3 + 1] |= 1; // pass 2: the low half of word 4
        rec[1] += 1;
        payload.push(0);
        assert_eq!(decode(&rec, &payload), Err(RecordError::AbsentPassHasBytes));
    }

    #[test]
    fn a_present_pass_without_bytes_is_refused() {
        let enc = sample();
        let (mut rec, mut payload) = pack(&enc, 0);
        rec[2] |= 1 << 2; // pass 2 marked present, still zero bytes
        payload[1] |= 1 << 2; // and in pass 0's own prefix, which is checked first
        assert_eq!(decode(&rec, &payload), Err(RecordError::PresentPassEmpty));
    }

    #[test]
    fn a_pass_whose_streams_disagree_with_its_length_is_refused() {
        let enc = sample();
        let (rec, payload) = pack(&enc, 0);
        let p0 = enc.passes[0].1.len();
        // The last stream of pass 1 (three 5-byte streams; its length is at
        // bytes 10 and 11) claims one byte more than the pass has.
        let mut bad = payload.clone();
        bad[p0 + 11] += 1;
        assert_eq!(decode(&rec, &bad), Err(RecordError::StreamLengths));
        // The streams end before the pass does: a trailing byte.
        let mut long = enc.clone();
        long.passes[1].1.push(0);
        let (rec, payload) = pack(&long, 0);
        assert_eq!(decode(&rec, &payload), Err(RecordError::StreamLengths));
        // A pass truncated to one byte (the record's lengths follow).
        let mut short = enc.clone();
        short.passes[1].1.truncate(1);
        let (rec, payload) = pack(&short, 0);
        assert_eq!(decode(&rec, &payload), Err(RecordError::StreamLengths));
        // Pass 0, stream 0 claims one byte more: it swallows the next stream's
        // length byte, and the streams that follow no longer line up.
        let (rec, payload) = pack(&enc, 0);
        let mut bad = payload.clone();
        bad[3] += 1;
        assert_eq!(decode(&rec, &bad), Err(RecordError::StreamLengths));
    }

    /// `expanded_len_3` counts what `cdf53::rle_expanded_len` counts, on
    /// streams of every shape: random bytes (so escapes, runs and a lone
    /// trailing escape all occur), of unequal lengths, empty ones included.
    #[test]
    fn three_streams_scanned_together_count_as_one_at_a_time() {
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut lone_escape, mut capped) = (0, 0);
        for _ in 0..20_000 {
            let streams: Vec<Vec<u8>> = (0..3)
                .map(|_| {
                    let n = (next() % 40) as usize;
                    // Mostly tokens that keep the count near 128, so the exact
                    // and the capped cases both occur.
                    (0..n)
                        .map(|_| match next() % 6 {
                            0 => 0x7F,
                            1 => 0x80 | (next() % 128) as u8,
                            _ => (next() % 0x7F) as u8,
                        })
                        .collect()
                })
                .collect();
            let want: Vec<usize> = streams.iter().map(|x| cdf53::rle_expanded_len(x)).collect();
            let got = expanded_len_3([&streams[0], &streams[1], &streams[2]]);
            assert_eq!(got.to_vec(), want, "{streams:02x?}");
            lone_escape += streams.iter().filter(|x| x.last() == Some(&0x7F)).count();
            capped += want.iter().filter(|&&n| n == 129).count();
        }
        assert!(lone_escape > 100 && capped > 100, "{lone_escape} {capped}");
    }

    /// A stream whose lengths are right but whose tokens expand to 127 or 129
    /// bytes would reach the client's decoder as a malformed plane. 128 passes,
    /// by any tokens.
    #[test]
    fn a_stream_that_does_not_expand_to_128_bytes_is_refused() {
        // Premise: the fixture decodes as it stands, and a different tokenisation
        // of 128 bytes is fine too.
        for ok in [
            vec![0xFF],
            vec![0xBF, 0xBF],
            vec![0xFE, 0x01],
            vec![0x7F, 0x80, 0xFE],
        ] {
            let (rec, payload) = pack(&sample_with(ok.clone()), 0);
            assert!(
                decode(&rec, &payload).is_ok(),
                "{ok:02x?} expands to 128 bytes and is accepted"
            );
        }
        for (name, bad) in [
            ("127", vec![0xFE]),
            ("129", vec![0xFF, 0x01]),
            ("129 by literals", vec![0xFE, 0x01, 0x01]),
            ("127 and a lone escape", vec![0xFE, 0x7F]),
            ("0", vec![]),
        ] {
            let (rec, payload) = pack(&sample_with(bad.clone()), 0);
            assert_eq!(
                decode(&rec, &payload),
                Err(RecordError::StreamExpansion),
                "a stream of {name} bytes ({bad:02x?})"
            );
        }
    }

    #[test]
    fn pass_zero_must_start_with_present_passes() {
        let (rec, mut payload) = pack(&sample(), 0);
        payload[1] ^= 0x01;
        assert_eq!(decode(&rec, &payload), Err(RecordError::PrefixMismatch));
    }

    /// Whatever the GPU wrote, decoding never panics, and what it accepts
    /// stays inside the bytes the shader says it handed out. Half the records
    /// are made nearly valid (consistent lengths, a correct pass-0 prefix, structurally valid passes of streams that expand to 128 bytes), so
    /// the later checks run and some are accepted: the count is asserted.
    #[test]
    fn hostile_records_never_panic_and_accepted_ones_stay_in_bounds() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut accepted, mut refused) = (0usize, 0usize);
        for i in 0..50_000usize {
            let mut payload: Vec<u8> = (0..1024).map(|_| next() as u8).collect();
            let tile = next() as u32;
            let mut rec = [0u32; RECORD_WORDS];
            for w in &mut rec {
                *w = next() as u32;
            }
            if i % 2 == 0 {
                let off = (next() % 100) as usize * 4;
                let mut present = 1u32;
                let mut lens = [0u32; CDF53_PASS_COUNT];
                let mut at = off;
                for (p, l) in lens.iter_mut().enumerate() {
                    if p == 0 || next() % 3 == 0 {
                        present |= 1 << p;
                    } else {
                        continue;
                    }
                    // A structurally valid pass: (prefix for pass 0), then three
                    // length-prefixed streams, each expanding to 128 bytes.
                    let start = at;
                    if p == 0 {
                        at += 2;
                    }
                    for _ in 0..3 {
                        let n = (next() % 3) as usize + 1;
                        payload[at..at + 2].copy_from_slice(&(n as u16).to_be_bytes());
                        payload[at + 2..at + 2 + n].copy_from_slice(&stream(n));
                        at += 2 + n;
                    }
                    *l = (at - start) as u32;
                }
                rec[0] = off as u32;
                rec[1] = lens.iter().sum();
                rec[2] = present;
                rec[3..10].fill(0);
                for (p, l) in lens.iter().enumerate() {
                    rec[3 + p / 2] |= l << (16 * (p % 2));
                }
                rec[10] = tile;
                rec[11] = 0;
                payload[off..off + 2].copy_from_slice(&(present as u16).to_be_bytes());
            }
            let used = (next() % 1100) as usize;
            // Half the unstructured records are decoded for the tile they name,
            // so the checks after the tile check run on them too.
            let expected = if i % 4 == 1 { rec[10] } else { tile };
            match decode_record(&rec, &payload, used, expected) {
                Ok(enc) => {
                    accepted += 1;
                    let total: usize = enc.passes.iter().map(|(_, b)| b.len()).sum();
                    assert!(rec[0] as usize + total <= used.min(payload.len()));
                }
                Err(_) => refused += 1,
            }
        }
        assert!(
            accepted > 1_000,
            "only {accepted} accepted: the test is not reaching the checks"
        );
        assert!(refused > 1_000, "only {refused} refused");
    }

    /// `decode_record` holds the GPU to the layout the CPU encoder writes; pin
    /// the layout it relies on in the CPU encoder itself: ascending passes,
    /// pass 0 first, and pass 0's payload starting with `present_passes`.
    #[test]
    fn the_cpu_encoder_writes_the_layout_the_decoder_checks() {
        let tile: Vec<u8> = (0..32 * 32 * 4).map(|i| (i * 7 % 251) as u8).collect();
        let enc = Cdf53Encoded::of_tile(&tile);
        assert_eq!(enc.present_passes & 1, 1);
        assert_eq!(enc.passes[0].0, 0);
        assert_eq!(enc.passes[0].1[..2], enc.present_passes.to_be_bytes());
        assert!(enc.passes.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(enc.passes.len(), enc.present_passes.count_ones() as usize);
    }

    /// The channel planes of every present pass of `enc`, decoded from its own
    /// RLE streams: `(pass, plane bytes)`.
    fn planes_of(enc: &Cdf53Encoded) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        for (p, bytes) in &enc.passes {
            let mut at = if *p == 0 { 2 } else { 0 };
            for _ in 0..3 {
                let n = usize::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]));
                out.push((*p, cdf53::rle_decode(&bytes[at + 2..at + 2 + n])));
                at += 2 + n;
            }
        }
        out
    }

    /// The fixtures the start-up self-test runs must reach the encoder's
    /// special cases, or a shader that gets one wrong passes the self-test.
    #[test]
    fn self_test_tiles_exercise_the_encoder_paths() {
        let encoded: Vec<Cdf53Encoded> = self_test_tiles()
            .iter()
            .map(|t| Cdf53Encoded::of_tile(t))
            .collect();
        let planes: Vec<Vec<u8>> = encoded
            .iter()
            .flat_map(planes_of)
            .map(|(_, plane)| plane)
            .collect();
        assert!(
            planes.iter().all(|p| p.len() == 128),
            "premise: 128-byte planes"
        );
        let has = |f: &dyn Fn(u8) -> bool| planes.iter().flatten().any(|&b| f(b));
        // (a) the RLE literal / escape boundary.
        assert!(has(&|b| b == 0x7E), "no plane byte 0x7E");
        assert!(has(&|b| b == 0x7F), "no plane byte 0x7F");
        assert!(has(&|b| b >= 0x80), "no plane byte >= 0x80");
        // (b) a full 128-byte zero run, and a zero run that starts off a word
        // boundary and crosses one.
        assert!(
            planes.iter().any(|p| p.iter().all(|&b| b == 0)),
            "no all-zero plane (a 128-byte run)"
        );
        let crosses = |p: &Vec<u8>| {
            let mut i = 0;
            while i < p.len() {
                if p[i] != 0 {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < p.len() && p[i] == 0 {
                    i += 1;
                }
                if start % 4 != 0 && (start / 4) != ((i - 1) / 4) {
                    return true;
                }
            }
            false
        };
        assert!(
            planes.iter().any(crosses),
            "no zero run crossing a word boundary"
        );
        // (c) every pass 8-bit pixels can reach. The coefficients stay under
        // 1024 in magnitude (the largest found by search is 753), so passes 1-3
        // (bits 12-10) can never be present; passes 4 to 13 must all be.
        let seen = encoded.iter().fold(0u16, |m, e| m | e.present_passes);
        assert_eq!(
            seen & 0x3FF1,
            0x3FF1,
            "passes 4..=13 and 0 must each be present in some tile: {seen:014b}"
        );
        assert!(
            encoded.iter().all(|e| e.present_passes & 0b1110 == 0),
            "premise: no 8-bit tile reaches passes 1-3; if one does, extend this test"
        );
        // (d) an absent pass between present ones.
        assert!(
            encoded.iter().any(|e| {
                let top = 15 - e.present_passes.leading_zeros();
                (0..top).any(|p| e.present_passes & (1 << p) == 0)
            }),
            "no tile with a hole between present passes"
        );
    }

    #[test]
    fn a_slot_is_read_from_its_own_twelve_words() {
        let enc = sample();
        let (rec, payload) = pack(&enc, 0);
        // Slot 1 holds the record; slot 0 holds a refused one.
        let mut records = [0u32; 2 * RECORD_WORDS];
        records[0] = 1; // slot 0: an offset that is not a multiple of 4
        records[RECORD_WORDS..].copy_from_slice(&rec);
        let used = payload.len() as u32;
        assert_eq!(
            decode_slot(&records, &payload, used, 0, TILE),
            Some(Err(RecordError::Misaligned))
        );
        assert_eq!(
            decode_slot(&records, &payload, used, 1, TILE),
            Some(Ok(enc))
        );
        // Past the records, and an index that would overflow: no slot.
        assert_eq!(decode_slot(&records, &payload, used, 2, TILE), None);
        assert_eq!(
            decode_slot(&records, &payload, used, usize::MAX, TILE),
            None
        );
    }

    #[test]
    fn max_tiles_above_the_frame_ceiling_is_refused() {
        use super::super::{GpuError, GpuFrameProcessor, MAX_FRAME_TILES};
        assert!(GpuFrameProcessor::check_max_tiles(MAX_FRAME_TILES).is_ok());
        assert!(GpuFrameProcessor::check_max_tiles(0).is_ok());
        assert!(matches!(
            GpuFrameProcessor::check_max_tiles(MAX_FRAME_TILES + 1),
            Err(GpuError::Geometry(_))
        ));
    }

    #[test]
    fn the_staging_area_holds_the_largest_tile() {
        assert_eq!(MAX_TILE_PAYLOAD, 14 * 776);
        assert_eq!(MAX_TILE_PAYLOAD % 4, 0);
    }

    fn caps(size: u32, ops: bool, ctl: Option<(u32, u32, bool, u32, bool)>) -> SubgroupCaps {
        SubgroupCaps {
            size,
            compute_ops: ops,
            size_control: ctl.map(|(min, max, compute, n, full)| SizeControl {
                min,
                max,
                compute,
                full_subgroups: full,
                max_compute_workgroup_subgroups: n,
            }),
        }
    }

    #[test]
    fn subgroup_plans_for_known_devices() {
        // RADV GCN (RX 480): wave64 fixed.
        assert_eq!(
            plan_subgroups(&caps(64, true, Some((64, 64, true, 16, true)))),
            Some(SubgroupPlan::Native)
        );
        // NVIDIA: 32.
        assert_eq!(
            plan_subgroups(&caps(32, true, None)),
            Some(SubgroupPlan::Native)
        );
        // Intel: reports 16, can be pinned anywhere in 8..=32.
        assert_eq!(
            plan_subgroups(&caps(16, true, Some((8, 32, true, 64, true)))),
            Some(SubgroupPlan::Pinned32)
        );
        // The same without computeFullSubgroups: the workgroup variant serves.
        assert_eq!(
            plan_subgroups(&caps(16, true, Some((8, 32, true, 64, false)))),
            None
        );
        // Intel without the extension: no subgroup variant.
        assert_eq!(plan_subgroups(&caps(16, true, None)), None);
        // Missing operations.
        assert_eq!(plan_subgroups(&caps(64, false, None)), None);
        // Size control that cannot reach 32, or not for compute, or too few subgroups.
        assert_eq!(
            plan_subgroups(&caps(16, true, Some((8, 16, true, 64, true)))),
            None
        );
        assert_eq!(
            plan_subgroups(&caps(16, true, Some((8, 32, false, 64, true)))),
            None
        );
        assert_eq!(
            plan_subgroups(&caps(16, true, Some((8, 32, true, 2, true)))),
            None
        );
        // A size that is not a multiple of 32 is not native (48 is not a real
        // size; the point is the arithmetic, not the table).
        assert_eq!(plan_subgroups(&caps(48, true, None)), None);
    }

    #[test]
    fn the_device_limits_decide_whether_the_encode_can_run() {
        assert_eq!((SHARED_BYTES_SG, SHARED_BYTES_WG), (18_396, 29_148));
        // A shader change that outgrows the common 32 KB fails here, on CPU.
        const { assert!(SHARED_BYTES_WG <= 32_768) };
        // The Vulkan core minimum (16 KB, every version) does not fit.
        assert!(!device_can_run_encode(16_384, 128, 128));
        // One word short, and exactly enough.
        assert!(!device_can_run_encode(SHARED_BYTES_WG - 4, 1024, 1024));
        assert!(device_can_run_encode(SHARED_BYTES_WG, 1024, 1024));
        // The common desktop sizes.
        assert!(device_can_run_encode(32_768, 1024, 1024));
        assert!(device_can_run_encode(65_536, 1024, 1024));
        // A workgroup of 96 must be allowed in both dimensions that matter.
        assert!(!device_can_run_encode(65_536, 64, 1024));
        assert!(!device_can_run_encode(65_536, 1024, 64));
    }

    #[test]
    fn the_variant_choice_follows_the_self_test() {
        use Cdf53Encoder::{Subgroup, Workgroup};
        let ok = |_| Ok(());
        assert_eq!(choose_encoder(true, ok).map(|c| c.0), Ok(Subgroup));
        assert_eq!(choose_encoder(false, ok).map(|c| c.0), Ok(Workgroup));
        // The subgroup variant fails, the workgroup one passes.
        let sg_bad = |e| match e {
            Subgroup => Err("sg wrong".to_string()),
            Workgroup => Ok(()),
        };
        let (enc, why) = choose_encoder(true, sg_bad).expect("falls back");
        assert_eq!(enc, Workgroup);
        assert!(why.contains("subgroup variant failed"), "{why}");
        // Both fail: no encoder, and both reasons are said.
        let both_bad = |e| Err(format!("{e:?} wrong"));
        let err = choose_encoder(true, both_bad).unwrap_err();
        assert!(
            err.contains("Subgroup wrong") && err.contains("Workgroup wrong"),
            "{err}"
        );
        // No subgroup pipeline: the subgroup variant is never run.
        let mut ran = Vec::new();
        let _ = choose_encoder(false, |e| {
            ran.push(e);
            Ok(())
        });
        assert_eq!(ran, vec![Workgroup]);
    }
}
