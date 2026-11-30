// SPDX-License-Identifier: MIT OR Apache-2.0
//! Just enough H.264 bitstream reading to answer one question the decoders
//! cannot answer for us, plus one rewrite. Backend-independent and pure: no
//! decoder, and no allocation beyond the NAL being looked at and the list of
//! NAL spans.
//!
//! Loss detection is not done from the bitstream. Whether a reference picture
//! was lost is the acked-reference gate's job
//! (`ghostframe_client_core::h264_gate`), which works from the frame headers
//! the server sent and what this client holds in its reference slots.
//!
//! 1. **What does the SPS say?** [`Sps`], parsed through the VUI, because the
//!    rewrite below needs fields at its far end.
//!
//! 2. **[`low_latency_sps`]**: raise the VUI's `max_dec_frame_buffering` to
//!    `max_num_ref_frames + 1` on a stream that already declares
//!    `max_num_reorder_frames == 0`. GStreamer's H.264 base class only bumps a
//!    picture out early (its low-latency path) while the DPB has an empty slot,
//!    and it counts reference pictures that were already output as occupying
//!    one. A no-reorder stream whose SPS says `max_dec_frame_buffering ==
//!    max_num_ref_frames` -- what `h264_vaapi` emits -- therefore always holds
//!    its newest picture until the next access unit arrives. One extra slot is
//!    what the low-latency path needs, and it changes no decoded pixel: the
//!    stream promises no reordering, so the extra slot never holds anything the
//!    decoder would not have output anyway.
//!
//! Every parser returns `None` on anything it does not understand rather than
//! guessing, and callers treat `None` as "no opinion".

/// NAL unit types this module looks at (Table 7-1).
const NAL_SPS: u8 = 7;

/// `profile_idc` values whose SPS carries the chroma/bit-depth/scaling block
/// (7.3.2.1.1).
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// One NAL unit of an Annex-B access unit: its byte range in the access unit,
/// header byte included, start code and trailing zero bytes excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalSpan {
    pub start: usize,
    pub end: usize,
}

impl NalSpan {
    fn nal_type(&self, au: &[u8]) -> u8 {
        au[self.start] & 0x1F
    }
}

/// Split an Annex-B access unit into its NAL units.
pub fn nal_spans(au: &[u8]) -> Vec<NalSpan> {
    // Payload starts: the byte after every `00 00 01`.
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut spans = Vec::with_capacity(starts.len());
    for (k, &start) in starts.iter().enumerate() {
        // Up to the next start code, then back over the zeros before it: the
        // leading zero of a 4-byte start code, or trailing_zero_8bits. Neither
        // is NAL content.
        let mut end = starts.get(k + 1).map_or(au.len(), |&next| next - 3);
        while end > start && au[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            spans.push(NalSpan { start, end });
        }
    }
    spans
}

/// Strip emulation-prevention bytes: every `00 00 03` becomes `00 00`.
fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Insert emulation-prevention bytes so no `00 00 0x` (x <= 3) appears.
fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 1);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(u32::from(b))
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        debug_assert!(n <= 32);
        let mut v: u64 = 0;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        u32::try_from(v).ok()
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bit()? == 1)
    }

    /// ue(v). Refuses codes longer than 32 bits: no syntax element read here
    /// can legally be that large, so one is corruption.
    fn ue(&mut self) -> Option<u32> {
        let mut leading = 0;
        while self.bit()? == 0 {
            leading += 1;
            if leading > 31 {
                return None;
            }
        }
        let rest = self.bits(leading)?;
        u32::try_from((1u64 << leading) - 1 + u64::from(rest)).ok()
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        let mag = i32::try_from(k.div_ceil(2)).ok()?;
        Some(if k % 2 == 1 { mag } else { -mag })
    }
}

struct BitWriter {
    out: Vec<u8>,
    used: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            used: 0,
        }
    }

    fn bit(&mut self, b: u32) {
        if self.used.is_multiple_of(8) {
            self.out.push(0);
        }
        if b != 0 {
            let last = self.out.len() - 1;
            self.out[last] |= 1 << (7 - self.used % 8);
        }
        self.used += 1;
    }

    fn ue(&mut self, v: u32) {
        let v1 = u64::from(v) + 1;
        let len = 64 - v1.leading_zeros();
        for _ in 1..len {
            self.bit(0);
        }
        for i in (0..len).rev() {
            self.bit(((v1 >> i) & 1) as u32);
        }
    }

    /// rbsp_trailing_bits: a stop bit, then zeros to the byte boundary.
    fn finish(mut self) -> Vec<u8> {
        self.bit(1);
        self.out
    }
}

/// The SPS fields this crate needs (7.3.2.1.1 and E.1.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub id: u32,
    pub separate_colour_plane: bool,
    pub log2_max_frame_num: u32,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_allowed: bool,
    /// VUI `bitstream_restriction`, when present.
    pub restriction: Option<BitstreamRestriction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitstreamRestriction {
    pub max_num_reorder_frames: u32,
    pub max_dec_frame_buffering: u32,
    /// Bit offset, in the RBSP, of the `max_dec_frame_buffering` code.
    /// Nothing but rbsp_trailing_bits follows it, which is what makes
    /// rewriting it a prefix copy.
    mdfb_bit: usize,
}

fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn skip_hrd(r: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt = r.ue()? + 1;
    if cpb_cnt > 32 {
        return None;
    }
    r.bits(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..cpb_cnt {
        r.ue()?;
        r.ue()?;
        r.flag()?;
    }
    r.bits(20)?; // four 5-bit length fields
    Some(())
}

/// Parse an SPS NAL (header byte included, still escaped).
pub fn parse_sps(nal: &[u8]) -> Option<Sps> {
    parse_sps_rbsp(&unescape(nal.get(1..)?))
}

fn parse_sps_rbsp(rbsp: &[u8]) -> Option<Sps> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.bits(8)? as u8;
    r.bits(16)?; // constraint flags + reserved, level_idc
    let id = r.ue()?;
    // seq_parameter_set_id is 0..=31 (7.4.2.1.1); anything else is not an SPS
    // this module understands, and `low_latency_sps` parses untrusted ones.
    if id > 31 {
        return None;
    }
    let mut separate_colour_plane = false;
    if HIGH_PROFILES.contains(&profile_idc) {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane = r.flag()?;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.flag()?; // qpprime_y_zero_transform_bypass_flag
        if r.flag()? {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let log2_max_frame_num = r.ue()? + 4;
    if log2_max_frame_num > 16 {
        return None;
    }
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.flag()?;
            r.se()?;
            r.se()?;
            let cycle = r.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                r.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    let max_num_ref_frames = r.ue()?;
    let gaps_in_frame_num_allowed = r.flag()?;
    r.ue()?; // pic_width_in_mbs_minus1
    r.ue()?; // pic_height_in_map_units_minus1
    if !r.flag()? {
        r.flag()?; // mb_adaptive_frame_field_flag
    }
    r.flag()?; // direct_8x8_inference_flag
    if r.flag()? {
        for _ in 0..4 {
            r.ue()?;
        }
    }
    let mut restriction = None;
    if r.flag()? {
        // vui_parameters()
        if r.flag()? && r.bits(8)? == 255 {
            r.bits(32)?; // sar_width, sar_height
        }
        if r.flag()? {
            r.flag()?;
        }
        if r.flag()? {
            r.bits(4)?; // video_format, video_full_range_flag
            if r.flag()? {
                r.bits(24)?;
            }
        }
        if r.flag()? {
            r.ue()?;
            r.ue()?;
        }
        if r.flag()? {
            r.bits(32)?;
            r.bits(32)?;
            r.flag()?;
        }
        let nal_hrd = r.flag()?;
        if nal_hrd {
            skip_hrd(&mut r)?;
        }
        let vcl_hrd = r.flag()?;
        if vcl_hrd {
            skip_hrd(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            r.flag()?; // low_delay_hrd_flag
        }
        r.flag()?; // pic_struct_present_flag
        if r.flag()? {
            r.flag()?; // motion_vectors_over_pic_boundaries_flag
            for _ in 0..4 {
                r.ue()?;
            }
            let max_num_reorder_frames = r.ue()?;
            let mdfb_bit = r.pos;
            let max_dec_frame_buffering = r.ue()?;
            restriction = Some(BitstreamRestriction {
                max_num_reorder_frames,
                max_dec_frame_buffering,
                mdfb_bit,
            });
        }
    }
    Some(Sps {
        id,
        separate_colour_plane,
        log2_max_frame_num,
        max_num_ref_frames,
        gaps_in_frame_num_allowed,
        restriction,
    })
}

/// The DPB size [`low_latency_sps`] raises a stream to, or `None` when the
/// stream should be left alone: no VUI restriction, a stream that reorders,
/// or a DPB that already has the spare slot.
fn low_latency_dpb(sps: &Sps) -> Option<u32> {
    let r = sps.restriction?;
    let want = sps.max_num_ref_frames + 1;
    // 16 is the largest DPB any level allows (A.3.1, item h).
    (r.max_num_reorder_frames == 0 && r.max_dec_frame_buffering < want && want <= 16)
        .then_some(want)
}

/// Rewrite every SPS in `au` so a no-reorder stream gets one spare DPB slot
/// (see the module docs). `None` when nothing needed changing, so the common
/// case -- an access unit with no SPS -- costs one scan and no copy.
pub fn low_latency_sps(au: &[u8]) -> Option<Vec<u8>> {
    let spans = nal_spans(au);
    let mut out: Option<Vec<u8>> = None;
    let mut copied_to = 0;
    for span in spans {
        if span.nal_type(au) != NAL_SPS {
            continue;
        }
        let nal = &au[span.start..span.end];
        let rbsp = unescape(&nal[1..]);
        let Some(sps) = parse_sps_rbsp(&rbsp) else {
            continue;
        };
        let Some(dpb) = low_latency_dpb(&sps) else {
            continue;
        };
        let mdfb_bit = sps.restriction.expect("low_latency_dpb checked").mdfb_bit;
        let mut w = BitWriter::new();
        let mut r = BitReader::new(&rbsp);
        for _ in 0..mdfb_bit {
            w.bit(r.bit().expect("bits before an already-parsed field"));
        }
        w.ue(dpb);
        let mut new_nal = vec![nal[0]];
        new_nal.extend_from_slice(&escape(&w.finish()));

        let buf = out.get_or_insert_with(|| Vec::with_capacity(au.len() + 4));
        buf.extend_from_slice(&au[copied_to..span.start]);
        buf.extend_from_slice(&new_nal);
        copied_to = span.end;
    }
    let mut buf = out?;
    buf.extend_from_slice(&au[copied_to..]);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an Annex-B access unit from RBSPs, each with its NAL header byte.
    fn au(nals: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (header, rbsp) in nals {
            out.extend_from_slice(&[0, 0, 0, 1, *header]);
            out.extend_from_slice(&escape(rbsp));
        }
        out
    }

    /// A Main-profile SPS RBSP with a VUI ending in a bitstream restriction.
    /// `pad_zeros` inserts runs of zero bits (a large `max_bytes_per_pic_denom`
    /// code) so the escaped form contains emulation-prevention bytes.
    fn sps_rbsp(
        log2_max_frame_num: u32,
        refs: u32,
        reorder: u32,
        mdfb: u32,
        gaps: bool,
        pad_zeros: bool,
    ) -> Vec<u8> {
        sps_rbsp_with_id(0, log2_max_frame_num, refs, reorder, mdfb, gaps, pad_zeros)
    }

    fn sps_rbsp_with_id(
        id: u32,
        log2_max_frame_num: u32,
        refs: u32,
        reorder: u32,
        mdfb: u32,
        gaps: bool,
        pad_zeros: bool,
    ) -> Vec<u8> {
        let mut w = BitWriter::new();
        for b in [0, 1, 0, 0, 1, 1, 0, 1] {
            w.bit(b); // profile_idc 77
        }
        for _ in 0..8 {
            w.bit(0); // constraint flags
        }
        for b in [0, 0, 1, 0, 1, 0, 0, 0] {
            w.bit(b); // level_idc 40
        }
        w.ue(id); // sps id
        w.ue(log2_max_frame_num - 4);
        w.ue(2); // poc type 2
        w.ue(refs);
        w.bit(u32::from(gaps));
        w.ue(119); // width in mbs - 1
        w.ue(67); // height in map units - 1
        w.bit(1); // frame_mbs_only
        w.bit(1); // direct_8x8
        w.bit(1); // frame_cropping
        for v in [0, 0, 0, 4] {
            w.ue(v);
        }
        w.bit(1); // vui present
        w.bit(0); // aspect
        w.bit(0); // overscan
        w.bit(0); // video signal
        w.bit(0); // chroma loc
                  // timing_info: its two mostly-zero 32-bit fields escape, so only the
                  // `pad_zeros` variant carries them.
        w.bit(u32::from(pad_zeros));
        if pad_zeros {
            for i in 0..64 {
                w.bit(u32::from(i == 31 || i == 62));
            }
            w.bit(0); // fixed frame rate
        }
        w.bit(0); // nal hrd
        w.bit(0); // vcl hrd
        w.bit(0); // pic struct
        w.bit(1); // bitstream_restriction
        w.bit(1);
        w.ue(if pad_zeros { (1 << 30) - 1 } else { 2 });
        w.ue(1);
        w.ue(16);
        w.ue(16);
        w.ue(reorder);
        w.ue(mdfb);
        w.finish()
    }

    fn pps_rbsp() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0);
        w.ue(0);
        w.finish()
    }

    /// A slice's RBSP: only the first few fields.
    fn slice_rbsp(frame_num: u32, log2: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.ue(0); // first_mb
        w.ue(0); // slice_type
        w.ue(0); // pps id
        for i in (0..log2).rev() {
            w.bit((frame_num >> i) & 1);
        }
        w.finish()
    }

    const SPS_H: u8 = 0x67;
    const PPS_H: u8 = 0x68;
    const IDR_H: u8 = 0x65;
    const P_REF_H: u8 = 0x41;

    fn idr_au(log2: u32) -> Vec<u8> {
        idr_au_with(sps_rbsp(log2, 1, 0, 1, false, false))
    }

    fn p_au(frame_num: u32, log2: u32) -> Vec<u8> {
        au(&[(P_REF_H, slice_rbsp(frame_num, log2))])
    }

    fn idr_au_with(sps: Vec<u8>) -> Vec<u8> {
        au(&[(SPS_H, sps), (PPS_H, pps_rbsp()), (IDR_H, slice_rbsp(0, 8))])
    }

    #[test]
    fn escape_round_trips_and_removes_start_code_emulation() {
        let raw = [0, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 7];
        let esc = escape(&raw);
        assert!(
            !esc.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2),
            "escaped stream still emulates a start code: {esc:?}"
        );
        assert_eq!(unescape(&esc), raw);
    }

    #[test]
    fn nal_spans_handles_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 8, 0, 0, 0, 0, 1, 0x65, 7,
        ];
        let spans = nal_spans(&data);
        let bodies: Vec<&[u8]> = spans.iter().map(|s| &data[s.start..s.end]).collect();
        assert_eq!(bodies, [&[0x67, 9][..], &[0x68, 8], &[0x65, 7]]);
    }

    #[test]
    fn sps_fields_parse_including_the_vui_restriction() {
        let sps =
            parse_sps(&au(&[(SPS_H, sps_rbsp(8, 1, 0, 1, false, true))])[4..]).expect("parse");
        assert_eq!(sps.log2_max_frame_num, 8);
        assert_eq!(sps.max_num_ref_frames, 1);
        assert!(!sps.gaps_in_frame_num_allowed);
        let r = sps.restriction.expect("restriction");
        assert_eq!(
            (r.max_num_reorder_frames, r.max_dec_frame_buffering),
            (0, 1)
        );
    }

    #[test]
    fn low_latency_sps_adds_exactly_one_spare_slot_and_keeps_everything_else() {
        for pad in [false, true] {
            let original = idr_au_with(sps_rbsp(8, 1, 0, 1, false, pad));
            let has_epb = |a: &[u8]| {
                let s = nal_spans(a)[0];
                a[s.start..s.end].windows(3).any(|w| w == [0, 0, 3])
            };
            assert_eq!(
                has_epb(&original),
                pad,
                "premise: pad={pad} controls escaping"
            );
            let rewritten = low_latency_sps(&original).expect("needs rewriting");
            assert_eq!(has_epb(&rewritten), pad, "escaping lost or invented");
            let before = parse_sps(&original[4..nal_spans(&original)[0].end]).expect("before");
            let spans = nal_spans(&rewritten);
            let after = parse_sps(&rewritten[spans[0].start..spans[0].end]).expect("after");
            assert_eq!(after.restriction.expect("r").max_dec_frame_buffering, 2);
            assert_eq!(
                Sps {
                    restriction: None,
                    ..after.clone()
                },
                Sps {
                    restriction: None,
                    ..before
                },
                "pad={pad}: a field other than max_dec_frame_buffering changed"
            );
            assert_eq!(after.restriction.expect("r").max_num_reorder_frames, 0);
            // The NALs after the SPS are carried over byte for byte.
            let tail = |a: &[u8]| a[nal_spans(a)[1].start - 4..].to_vec();
            assert_eq!(tail(&rewritten), tail(&original), "pad={pad}");
        }
    }

    #[test]
    fn low_latency_sps_leaves_reordering_and_already_spare_streams_alone() {
        assert_eq!(
            low_latency_sps(&idr_au_with(sps_rbsp(8, 1, 1, 2, false, false))),
            None
        );
        assert_eq!(
            low_latency_sps(&idr_au_with(sps_rbsp(8, 1, 0, 2, false, false))),
            None
        );
        assert_eq!(low_latency_sps(&p_au(1, 8)), None, "no SPS, no copy");
    }

    #[test]
    fn truncated_input_is_no_opinion_not_a_panic() {
        let full = idr_au(4);
        for cut in 0..full.len() {
            let _ = low_latency_sps(&full[..cut]);
            for span in nal_spans(&full[..cut]) {
                let _ = parse_sps(&full[span.start..span.end]);
            }
        }
    }

    /// `seq_parameter_set_id` is 0..=31. The parser is handed untrusted SPS
    /// NALs (`low_latency_sps` on the GStreamer path), so an id outside the
    /// range is not an SPS it understands: no `Sps`, and no rewrite.
    ///
    /// Id 31 is the control: with everything else equal it parses, and the
    /// stream (no reorder, no spare DPB slot) is rewritten, so the `None`s
    /// for id 32 and beyond cannot be "this SPS never parsed".
    #[test]
    fn parse_sps_rejects_out_of_range_id() {
        let nal = |id: u32| {
            let a = au(&[(SPS_H, sps_rbsp_with_id(id, 8, 1, 0, 1, false, false))]);
            (a.clone(), a[4..].to_vec())
        };
        let (au31, nal31) = nal(31);
        assert_eq!(parse_sps(&nal31).expect("id 31 is valid").id, 31);
        assert!(
            low_latency_sps(&au31).is_some(),
            "control: id 31 is rewritten"
        );
        for id in [32, 33, 255, 1 << 20] {
            let (a, n) = nal(id);
            assert_eq!(parse_sps(&n), None, "id {id}");
            assert_eq!(low_latency_sps(&a), None, "id {id}");
        }
    }
}
