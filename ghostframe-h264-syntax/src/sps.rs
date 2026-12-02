// SPDX-License-Identifier: MIT OR Apache-2.0
//! SPS and PPS parsing (7.3.2.1.1, 7.3.2.2, E.1.1).
//!
//! The parsers read syntax and apply no policy. In particular an SPS for
//! interlaced coding, POC type 1, 4:2:2 or separate colour planes parses: the
//! server refuses those itself, from the fields below, and the client does
//! not care.

use crate::bits::{BitReader, ParseError};
use crate::nal::{NAL_PPS, NAL_SPS, unescape_nal};

/// `profile_idc` values whose SPS carries the chroma/bit-depth/scaling block
/// (7.3.2.1.1).
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// `seq_parameter_set_id` is 0..=31 (7.4.2.1.1).
pub const MAX_SPS_ID: u32 = 31;

/// `frame_crop_*_offset`, in crop units (7.4.2.1.1); all zero when the SPS
/// has no `frame_cropping_flag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Crop {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

/// The SPS fields the server's slice-header syntax and DPB model and the
/// client's SPS rewrite depend on, plus what a test or a log line wants to
/// know about the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub level_idc: u8,
    /// `seq_parameter_set_id`.
    pub id: u32,
    /// 0..=3; 1 (4:2:0) when the profile carries no chroma block.
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    /// `log2_max_frame_num_minus4 + 4`.
    pub log2_max_frame_num: u32,
    /// `pic_order_cnt_type`: 0, 1 or 2.
    pub poc_type: u8,
    /// `log2_max_pic_order_cnt_lsb_minus4 + 4`: meaningful for POC type 0
    /// only, 0 otherwise.
    pub log2_max_poc_lsb: u32,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_allowed: bool,
    /// `pic_width_in_mbs_minus1 + 1` (saturating).
    pub pic_width_in_mbs: u32,
    /// `pic_height_in_map_units_minus1 + 1` (saturating).
    pub pic_height_in_map_units: u32,
    pub frame_mbs_only: bool,
    /// `mb_adaptive_frame_field_flag`; false when `frame_mbs_only`.
    pub mb_adaptive_frame_field: bool,
    pub crop: Crop,
    /// VUI `bitstream_restriction`, when present.
    pub restriction: Option<BitstreamRestriction>,
}

/// The VUI `bitstream_restriction` fields (E.1.1) the client rewrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitstreamRestriction {
    pub max_num_reorder_frames: u32,
    pub max_dec_frame_buffering: u32,
    /// Bit offset, in the RBSP, of the `max_dec_frame_buffering` code.
    /// Nothing but rbsp_trailing_bits follows it, which is what makes
    /// rewriting it a prefix copy.
    pub mdfb_bit: usize,
}

impl Sps {
    /// The visible picture size in luma samples, after cropping (7.4.2.1.1:
    /// `CropUnitX`, `CropUnitY`). `None` when the size overflows or the crop
    /// leaves nothing of the picture.
    pub fn visible_size(&self) -> Option<(u32, u32)> {
        let chroma_array_type = if self.separate_colour_plane {
            0
        } else {
            self.chroma_format_idc
        };
        let map_unit_rows = if self.frame_mbs_only { 1 } else { 2 };
        let (unit_x, unit_y) = match chroma_array_type {
            0 => (1, map_unit_rows),
            1 => (2, 2 * map_unit_rows),
            2 => (2, map_unit_rows),
            _ => (1, map_unit_rows),
        };
        let width = self.pic_width_in_mbs.checked_mul(16)?;
        let height = self
            .pic_height_in_map_units
            .checked_mul(16)?
            .checked_mul(map_unit_rows)?;
        let crop = |lo: u32, hi: u32, unit: u32, total: u32| {
            lo.checked_add(hi)?
                .checked_mul(unit)
                .and_then(|c| total.checked_sub(c))
                .filter(|&v| v > 0)
        };
        Some((
            crop(self.crop.left, self.crop.right, unit_x, width)?,
            crop(self.crop.top, self.crop.bottom, unit_y, height)?,
        ))
    }
}

/// Skip one `scaling_list()` of `size` entries (7.3.2.1.1.1).
fn skip_scaling_list(r: &mut BitReader<'_>, size: usize) -> Result<(), ParseError> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            // delta_scale is -128..=127 (7.4.2.1.1.1). Checking it first also
            // keeps the sum below in range: `se(v)` reaches +-2^31.
            if !(-128..=127).contains(&delta) {
                return Err(ParseError::Unsupported("scaling list delta_scale"));
            }
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Ok(())
}

/// Skip one `hrd_parameters()` (E.1.2).
fn skip_hrd(r: &mut BitReader<'_>) -> Result<(), ParseError> {
    let cpb_cnt = r
        .ue()?
        .checked_add(1)
        .filter(|&n| n <= 32)
        .ok_or(ParseError::Unsupported("hrd cpb_cnt_minus1"))?;
    r.bits(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..cpb_cnt {
        r.ue()?;
        r.ue()?;
        r.flag()?;
    }
    r.bits(20)?; // four 5-bit length fields
    Ok(())
}

/// Parse an SPS NAL unit (header byte, escaped RBSP, no start code).
pub fn parse_sps(nal: &[u8]) -> Result<Sps, ParseError> {
    match nal.first() {
        None => return Err(ParseError::Truncated),
        Some(b) if b & 0x1f != NAL_SPS => return Err(ParseError::Unsupported("not an SPS")),
        Some(_) => {}
    }
    parse_sps_rbsp(&unescape_nal(&nal[1..]))
}

/// Parse an SPS from its RBSP (header byte stripped, emulation prevention
/// removed).
pub fn parse_sps_rbsp(rbsp: &[u8]) -> Result<Sps, ParseError> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.bits_u32(8)? as u8;
    r.bits(8)?; // constraint flags and reserved bits
    let level_idc = r.bits_u32(8)? as u8;
    let id = r.ue()?;
    if id > MAX_SPS_ID {
        return Err(ParseError::Unsupported("seq_parameter_set_id"));
    }
    let mut chroma_format_idc = 1;
    let mut separate_colour_plane = false;
    if HIGH_PROFILES.contains(&profile_idc) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc > 3 {
            return Err(ParseError::Unsupported("chroma_format_idc"));
        }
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
    let log2_max_frame_num = r
        .ue()?
        .checked_add(4)
        .filter(|&n| n <= 16)
        .ok_or(ParseError::Unsupported("log2_max_frame_num_minus4"))?;
    let mut log2_max_poc_lsb = 0;
    let poc_type = match r.ue()? {
        0 => {
            log2_max_poc_lsb = r
                .ue()?
                .checked_add(4)
                .filter(|&n| n <= 16)
                .ok_or(ParseError::Unsupported("log2_max_pic_order_cnt_lsb_minus4"))?;
            0
        }
        1 => {
            r.flag()?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            let cycle = r.ue()?; // num_ref_frames_in_pic_order_cnt_cycle
            if cycle > 255 {
                return Err(ParseError::Unsupported(
                    "num_ref_frames_in_pic_order_cnt_cycle",
                ));
            }
            for _ in 0..cycle {
                r.se()?; // offset_for_ref_frame
            }
            1
        }
        2 => 2,
        _ => return Err(ParseError::Unsupported("pic_order_cnt_type")),
    };
    let max_num_ref_frames = r.ue()?;
    let gaps_in_frame_num_allowed = r.flag()?;
    let pic_width_in_mbs = r.ue()?.saturating_add(1);
    let pic_height_in_map_units = r.ue()?.saturating_add(1);
    let frame_mbs_only = r.flag()?;
    let mb_adaptive_frame_field = !frame_mbs_only && r.flag()?;
    r.flag()?; // direct_8x8_inference_flag
    let mut crop = Crop::default();
    if r.flag()? {
        crop = Crop {
            left: r.ue()?,
            right: r.ue()?,
            top: r.ue()?,
            bottom: r.ue()?,
        };
    }
    // The VUI is advisory: a VUI that cannot be read (cut short, an HRD count
    // or an Exp-Golomb code out of range) leaves `restriction` unknown and
    // does not fail the SPS. The server never read the VUI, so an SPS with a
    // VUI this parser cannot follow must keep parsing there; the client treats
    // an unknown restriction as "no rewrite".
    let restriction = if r.flag()? {
        parse_vui(&mut r).unwrap_or(None)
    } else {
        None
    };
    Ok(Sps {
        profile_idc,
        level_idc,
        id,
        chroma_format_idc,
        separate_colour_plane,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        max_num_ref_frames,
        gaps_in_frame_num_allowed,
        pic_width_in_mbs,
        pic_height_in_map_units,
        frame_mbs_only,
        mb_adaptive_frame_field,
        crop,
        restriction,
    })
}

/// `vui_parameters()` (E.1.1), read through `bitstream_restriction`. `Ok(None)`
/// when the VUI has no restriction.
fn parse_vui(r: &mut BitReader<'_>) -> Result<Option<BitstreamRestriction>, ParseError> {
    if r.flag()? && r.bits(8)? == 255 {
        r.bits(32)?; // sar_width, sar_height
    }
    if r.flag()? {
        r.flag()?; // overscan_appropriate_flag
    }
    if r.flag()? {
        r.bits(4)?; // video_format, video_full_range_flag
        if r.flag()? {
            r.bits(24)?; // colour_primaries, transfer, matrix
        }
    }
    if r.flag()? {
        r.ue()?; // chroma_sample_loc_type_top_field
        r.ue()?; // chroma_sample_loc_type_bottom_field
    }
    if r.flag()? {
        r.bits(32)?; // num_units_in_tick
        r.bits(32)?; // time_scale
        r.flag()?; // fixed_frame_rate_flag
    }
    let nal_hrd = r.flag()?;
    if nal_hrd {
        skip_hrd(r)?;
    }
    let vcl_hrd = r.flag()?;
    if vcl_hrd {
        skip_hrd(r)?;
    }
    if nal_hrd || vcl_hrd {
        r.flag()?; // low_delay_hrd_flag
    }
    r.flag()?; // pic_struct_present_flag
    if !r.flag()? {
        return Ok(None);
    }
    r.flag()?; // motion_vectors_over_pic_boundaries_flag
    for _ in 0..4 {
        r.ue()?; // max_bytes_per_pic_denom .. log2_max_mv_length_vertical
    }
    let max_num_reorder_frames = r.ue()?;
    let mdfb_bit = r.bit_pos();
    let max_dec_frame_buffering = r.ue()?;
    Ok(Some(BitstreamRestriction {
        max_num_reorder_frames,
        max_dec_frame_buffering,
        mdfb_bit,
    }))
}

/// The PPS fields the slice-header syntax depends on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pps {
    pub pps_id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_ref_idx_l0_default: u32,
    pub weighted_pred: bool,
    pub deblocking_control_present: bool,
    pub redundant_pic_cnt_present: bool,
}

/// Parse a PPS NAL unit (header byte, escaped RBSP, no start code).
///
/// Slice groups (FMO) are refused: they change slice-header syntax, and no
/// encoder here uses them.
pub fn parse_pps(nal: &[u8]) -> Result<Pps, ParseError> {
    match nal.first() {
        None => return Err(ParseError::Truncated),
        Some(b) if b & 0x1f != NAL_PPS => return Err(ParseError::Unsupported("not a PPS")),
        Some(_) => {}
    }
    let rbsp = unescape_nal(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let pps_id = r.ue()?;
    let sps_id = r.ue()?;
    let cabac = r.flag()?;
    let bottom_field_pic_order_in_frame_present = r.flag()?;
    if r.ue()? != 0 {
        return Err(ParseError::Unsupported("slice groups"));
    }
    let num_ref_idx_l0_default = r
        .ue()?
        .checked_add(1)
        .ok_or(ParseError::Unsupported("num_ref_idx_l0_default_active"))?;
    r.ue()?; // num_ref_idx_l1_default_active_minus1
    let weighted_pred = r.flag()?;
    r.bits(2)?; // weighted_bipred_idc
    r.se()?; // pic_init_qp_minus26
    r.se()?; // pic_init_qs_minus26
    r.se()?; // chroma_qp_index_offset
    let deblocking_control_present = r.flag()?;
    r.flag()?; // constrained_intra_pred_flag
    let redundant_pic_cnt_present = r.flag()?;
    Ok(Pps {
        pps_id,
        sps_id,
        cabac,
        bottom_field_pic_order_in_frame_present,
        num_ref_idx_l0_default,
        weighted_pred,
        deblocking_control_present,
        redundant_pic_cnt_present,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bits::BitWriter;
    use crate::nal::escape_rbsp;

    /// What a test SPS says; `Default` is a Main-profile 1920x1088 stream,
    /// frame coding, POC type 2, with a VUI that ends in a bitstream
    /// restriction.
    #[derive(Clone)]
    struct Spec {
        profile: u8,
        id: u32,
        chroma_format_idc: u32,
        separate_colour_plane: bool,
        /// The raw `ue(v)`, so a test can write one no encoder would.
        log2_max_frame_num_minus4: u32,
        /// `Some(delta_scale)`: list 0 is present with this one delta, which
        /// ends the list early when it makes `nextScale` zero.
        scaling_list_delta: Option<i32>,
        poc_type: u32,
        refs: u32,
        gaps: bool,
        frame_mbs_only: bool,
        mbaff: bool,
        crop: Option<[u32; 4]>,
        /// `(reorder, max_dec_frame_buffering)`.
        restriction: Option<(u32, u32)>,
        vui: bool,
        /// Zero bits in timing_info, so the escaped form has `00 00 03`.
        pad_zeros: bool,
    }

    impl Default for Spec {
        fn default() -> Self {
            Self {
                profile: 77,
                id: 0,
                chroma_format_idc: 1,
                separate_colour_plane: false,
                log2_max_frame_num_minus4: 4,
                scaling_list_delta: None,
                poc_type: 2,
                refs: 1,
                gaps: false,
                frame_mbs_only: true,
                mbaff: false,
                crop: Some([0, 0, 0, 4]),
                restriction: Some((0, 1)),
                vui: true,
                pad_zeros: false,
            }
        }
    }

    fn put(w: &mut BitWriter, bits: &[bool]) {
        for &b in bits {
            w.put_bit(b);
        }
    }

    /// The SPS RBSP (no NAL header byte) for `s`.
    fn sps_rbsp(s: &Spec) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put_bits(u64::from(s.profile), 8);
        w.put_bits(0, 8); // constraint flags
        w.put_bits(40, 8); // level_idc
        w.put_ue(s.id);
        if HIGH_PROFILES.contains(&s.profile) {
            w.put_ue(s.chroma_format_idc);
            if s.chroma_format_idc == 3 {
                w.put_bit(s.separate_colour_plane);
            }
            w.put_ue(0); // bit_depth_luma_minus8
            w.put_ue(0); // bit_depth_chroma_minus8
            w.put_bit(false); // qpprime_y_zero_transform_bypass_flag
            w.put_bit(s.scaling_list_delta.is_some());
            if let Some(delta) = s.scaling_list_delta {
                let lists = if s.chroma_format_idc == 3 { 12 } else { 8 };
                for i in 0..lists {
                    w.put_bit(i == 0);
                    if i == 0 {
                        w.put_se(delta);
                        // A delta that zeroes nextScale ends the list; the
                        // other deltas leave 15 more entries to code.
                        if (8 + i64::from(delta) + 256).rem_euclid(256) != 0 {
                            for _ in 0..15 {
                                w.put_se(0);
                            }
                        }
                    }
                }
            }
        }
        w.put_ue(s.log2_max_frame_num_minus4);
        w.put_ue(s.poc_type);
        match s.poc_type {
            0 => w.put_ue(4), // log2_max_pic_order_cnt_lsb_minus4
            1 => {
                w.put_bit(false);
                w.put_se(-2);
                w.put_se(3);
                w.put_ue(2); // two cycle entries
                w.put_se(1);
                w.put_se(-1);
            }
            _ => {}
        }
        w.put_ue(s.refs);
        w.put_bit(s.gaps);
        w.put_ue(119); // 1920 / 16 - 1
        w.put_ue(33); // 34 map units: 544 rows, 1088 when interlaced
        w.put_bit(s.frame_mbs_only);
        if !s.frame_mbs_only {
            w.put_bit(s.mbaff);
        }
        w.put_bit(true); // direct_8x8_inference_flag
        w.put_bit(s.crop.is_some());
        if let Some(crop) = s.crop {
            for v in crop {
                w.put_ue(v);
            }
        }
        w.put_bit(s.vui);
        if s.vui {
            put(&mut w, &[false, false, false, false]); // aspect, overscan, signal, chroma loc
            w.put_bit(s.pad_zeros); // timing_info_present_flag
            if s.pad_zeros {
                for i in 0..64 {
                    w.put_bit(i == 31 || i == 62);
                }
                w.put_bit(false); // fixed_frame_rate_flag
            }
            put(&mut w, &[false, false, false]); // nal hrd, vcl hrd, pic_struct
            w.put_bit(s.restriction.is_some());
            if let Some((reorder, mdfb)) = s.restriction {
                w.put_bit(true); // motion_vectors_over_pic_boundaries_flag
                w.put_ue(if s.pad_zeros { (1 << 30) - 1 } else { 2 });
                w.put_ue(1);
                w.put_ue(16);
                w.put_ue(16);
                w.put_ue(reorder);
                w.put_ue(mdfb);
            }
        }
        w.finish_rbsp()
    }

    fn sps_nal(s: &Spec) -> Vec<u8> {
        let mut nal = vec![0x67];
        nal.extend(escape_rbsp(&sps_rbsp(s)));
        nal
    }

    /// The SPS of `testdata`'s real openh264 2.6 stream (High, level 1.1,
    /// 128x128, POC type 2, three reference frames): a stream not produced by
    /// this module's own writer.
    const OPENH264_SPS: [u8; 14] = [
        0x67, 0x64, 0x0c, 0x0b, 0xac, 0x18, 0xc9, 0x10, 0x22, 0x40, 0x3c, 0x22, 0x11, 0x92,
    ];

    #[test]
    fn a_real_openh264_sps_parses_to_what_the_stream_says() {
        let s = parse_sps(&OPENH264_SPS).expect("parse");
        assert_eq!((s.profile_idc, s.level_idc, s.id), (100, 11, 0));
        assert_eq!(s.chroma_format_idc, 1);
        assert_eq!(s.log2_max_frame_num, 15);
        assert_eq!((s.poc_type, s.log2_max_poc_lsb), (2, 0));
        assert_eq!(s.max_num_ref_frames, 3);
        assert!(s.gaps_in_frame_num_allowed);
        assert!(s.frame_mbs_only);
        assert_eq!(s.visible_size(), Some((128, 128)));
    }

    #[test]
    fn fields_parse_including_the_vui_restriction() {
        for pad in [false, true] {
            let spec = Spec {
                restriction: Some((0, 1)),
                pad_zeros: pad,
                refs: 3,
                gaps: true,
                ..Spec::default()
            };
            let nal = sps_nal(&spec);
            assert_eq!(
                nal.windows(3).any(|w| w == [0, 0, 3]),
                pad,
                "premise: pad={pad} controls escaping"
            );
            let s = parse_sps(&nal).expect("parse");
            assert_eq!(s.log2_max_frame_num, 8);
            assert_eq!((s.poc_type, s.log2_max_poc_lsb), (2, 0));
            assert_eq!(
                (s.max_num_ref_frames, s.gaps_in_frame_num_allowed),
                (3, true)
            );
            assert_eq!((s.pic_width_in_mbs, s.pic_height_in_map_units), (120, 34));
            let r = s.restriction.expect("restriction");
            assert_eq!(
                (r.max_num_reorder_frames, r.max_dec_frame_buffering),
                (0, 1)
            );
            // The recorded bit offset is where max_dec_frame_buffering's code
            // starts: ue(1) is `010`, and rbsp_trailing_bits (`1` and a pad)
            // follow it.
            let rbsp = unescape_nal(&nal[1..]);
            let mut at = BitReader::new(&rbsp);
            for _ in 0..r.mdfb_bit {
                at.bit().expect("bit");
            }
            assert_eq!(at.ue(), Ok(1));
            assert_eq!(at.bit(), Ok(true), "the stop bit follows the code");
        }
    }

    #[test]
    fn no_vui_and_no_restriction_leave_it_none() {
        let no_vui = Spec {
            vui: false,
            ..Spec::default()
        };
        assert_eq!(
            parse_sps(&sps_nal(&no_vui)).expect("parse").restriction,
            None
        );
        let no_r = Spec {
            restriction: None,
            ..Spec::default()
        };
        assert_eq!(parse_sps(&sps_nal(&no_r)).expect("parse").restriction, None);
    }

    #[test]
    fn nal_type_and_empty_input_are_checked() {
        assert_eq!(parse_sps(&[]), Err(ParseError::Truncated));
        let mut pps_header = sps_nal(&Spec::default());
        pps_header[0] = 0x68;
        assert_eq!(
            parse_sps(&pps_header),
            Err(ParseError::Unsupported("not an SPS"))
        );
    }

    /// `seq_parameter_set_id` is 0..=31. Id 31 is the control: with
    /// everything else equal it parses, so the errors for 32 and beyond
    /// cannot be "this SPS never parsed".
    #[test]
    fn out_of_range_id_is_refused() {
        let with_id = |id| {
            sps_nal(&Spec {
                id,
                ..Spec::default()
            })
        };
        assert_eq!(parse_sps(&with_id(31)).expect("id 31 is valid").id, 31);
        for id in [32, 33, 255, 1 << 20] {
            assert_eq!(
                parse_sps(&with_id(id)),
                Err(ParseError::Unsupported("seq_parameter_set_id")),
                "id {id}"
            );
        }
    }

    /// `log2_max_frame_num_minus4 + 4` overflowed a u32 for a code near
    /// `u32::MAX` (a debug-build panic; in release it wrapped to a small value
    /// that passed the `<= 16` check). The code `u32::MAX - 1` is the largest
    /// a `ue(v)` here can carry.
    #[test]
    fn log2_max_frame_num_overflow_is_an_error_not_a_panic() {
        for minus4 in [u32::MAX - 1, u32::MAX - 4, u32::MAX - 5, 13] {
            let r = parse_sps(&sps_nal(&Spec {
                log2_max_frame_num_minus4: minus4,
                ..Spec::default()
            }));
            assert_eq!(
                r,
                Err(ParseError::Unsupported("log2_max_frame_num_minus4")),
                "minus4 = {minus4}"
            );
        }
        // The control: 12 is the largest legal code (16 bits).
        let ok = parse_sps(&sps_nal(&Spec {
            log2_max_frame_num_minus4: 12,
            ..Spec::default()
        }))
        .expect("log2_max_frame_num 16");
        assert_eq!(ok.log2_max_frame_num, 16);
    }

    /// `last + delta_scale + 256` overflowed an i32 for a hostile delta, and
    /// a negative remainder was possible. delta_scale is -128..=127.
    #[test]
    fn scaling_list_delta_out_of_range_is_an_error_not_a_panic() {
        let high = |delta| Spec {
            profile: 100,
            scaling_list_delta: Some(delta),
            ..Spec::default()
        };
        for delta in [128, -129, i32::MAX, i32::MIN + 1] {
            assert_eq!(
                parse_sps(&sps_nal(&high(delta))),
                Err(ParseError::Unsupported("scaling list delta_scale")),
                "delta {delta}"
            );
        }
        // The control: both ends of the range parse. -8 zeroes nextScale, which
        // ends the list early (the builder knows).
        for delta in [127, -128, -8, 0] {
            parse_sps(&sps_nal(&high(delta))).unwrap_or_else(|e| panic!("delta {delta}: {e}"));
        }
    }

    #[test]
    fn poc_type_1_parses_with_its_offset_cycle() {
        let s = parse_sps(&sps_nal(&Spec {
            poc_type: 1,
            ..Spec::default()
        }))
        .expect("parse");
        assert_eq!((s.poc_type, s.log2_max_poc_lsb), (1, 0));
        // Everything after the cycle was read from the right place.
        assert_eq!(s.max_num_ref_frames, 1);
        assert_eq!(
            s.restriction.expect("restriction").max_dec_frame_buffering,
            1
        );
        let bad = Spec {
            poc_type: 3,
            ..Spec::default()
        };
        assert_eq!(
            parse_sps(&sps_nal(&bad)),
            Err(ParseError::Unsupported("pic_order_cnt_type"))
        );
    }

    #[test]
    fn poc_type_0_carries_its_lsb_width() {
        let s = parse_sps(&sps_nal(&Spec {
            poc_type: 0,
            ..Spec::default()
        }))
        .expect("parse");
        assert_eq!(s.log2_max_poc_lsb, 8);
    }

    #[test]
    fn interlaced_coding_parses_and_changes_the_size() {
        let s = parse_sps(&sps_nal(&Spec {
            frame_mbs_only: false,
            mbaff: true,
            crop: None,
            ..Spec::default()
        }))
        .expect("parse");
        assert!(!s.frame_mbs_only && s.mb_adaptive_frame_field);
        assert_eq!(
            s.visible_size(),
            Some((1920, 1088)),
            "34 map units of 32 rows"
        );
        let frame = parse_sps(&sps_nal(&Spec {
            crop: None,
            ..Spec::default()
        }))
        .expect("parse");
        assert!(frame.frame_mbs_only && !frame.mb_adaptive_frame_field);
        assert_eq!(frame.visible_size(), Some((1920, 544)));
    }

    #[test]
    fn chroma_format_and_separate_planes_parse() {
        for (idc, separate) in [(0, false), (2, false), (3, false), (3, true)] {
            let s = parse_sps(&sps_nal(&Spec {
                profile: 100,
                chroma_format_idc: idc,
                separate_colour_plane: separate,
                ..Spec::default()
            }))
            .expect("parse");
            assert_eq!(
                (s.chroma_format_idc, s.separate_colour_plane),
                (idc, separate)
            );
            assert_eq!(
                s.restriction.expect("restriction").max_dec_frame_buffering,
                1
            );
        }
        let bad = Spec {
            profile: 100,
            chroma_format_idc: 4,
            ..Spec::default()
        };
        assert_eq!(
            parse_sps(&sps_nal(&bad)),
            Err(ParseError::Unsupported("chroma_format_idc"))
        );
    }

    #[test]
    fn crop_units_follow_the_chroma_format() {
        let size = |idc, crop: [u32; 4], frame_mbs_only| {
            parse_sps(&sps_nal(&Spec {
                profile: 100,
                chroma_format_idc: idc,
                crop: Some(crop),
                frame_mbs_only,
                ..Spec::default()
            }))
            .expect("parse")
            .visible_size()
        };
        // 4:2:0 frame: 2 x 2. 4:2:2: 2 x 1. 4:4:4 and 4:0:0: 1 x 1.
        assert_eq!(size(1, [1, 2, 3, 4], true), Some((1920 - 6, 544 - 14)));
        assert_eq!(size(2, [1, 2, 3, 4], true), Some((1920 - 6, 544 - 7)));
        assert_eq!(size(3, [1, 2, 3, 4], true), Some((1920 - 3, 544 - 7)));
        assert_eq!(size(0, [1, 2, 3, 4], true), Some((1920 - 3, 544 - 7)));
        // Interlaced doubles CropUnitY.
        assert_eq!(size(1, [0, 0, 0, 4], false), Some((1920, 1088 - 16)));
    }

    #[test]
    fn a_crop_that_removes_the_picture_has_no_size() {
        let s = parse_sps(&sps_nal(&Spec {
            crop: Some([0, 0, 0, 1 << 20]),
            ..Spec::default()
        }))
        .expect("the syntax is fine");
        assert_eq!(s.visible_size(), None);
        let huge = parse_sps(&sps_nal(&Spec {
            crop: Some([u32::MAX - 1, u32::MAX - 1, 0, 0]),
            ..Spec::default()
        }))
        .expect("parse");
        assert_eq!(huge.visible_size(), None, "no overflow panic either");
    }

    #[test]
    fn hrd_parameters_are_skipped_and_a_hostile_cpb_count_is_refused() {
        let hrd = |cpb_cnt_minus1: u32| {
            let mut w = BitWriter::default();
            w.put_bits(77, 8);
            w.put_bits(0, 8);
            w.put_bits(40, 8);
            w.put_ue(0);
            w.put_ue(4);
            w.put_ue(2);
            w.put_ue(1);
            w.put_bit(false);
            w.put_ue(119);
            w.put_ue(67);
            w.put_bit(true);
            w.put_bit(true);
            w.put_bit(false); // no cropping
            w.put_bit(true); // vui
            put(&mut w, &[false, false, false, false, false]);
            w.put_bit(true); // nal_hrd_parameters_present_flag
            w.put_ue(cpb_cnt_minus1);
            w.put_bits(0, 8);
            for _ in 0..=cpb_cnt_minus1.min(40) {
                w.put_ue(0);
                w.put_ue(0);
                w.put_bit(false);
            }
            w.put_bits(0, 20);
            w.put_bit(false); // vcl hrd
            w.put_bit(false); // low_delay_hrd_flag
            w.put_bit(false); // pic_struct
            w.put_bit(true); // bitstream_restriction
            w.put_bit(true);
            for _ in 0..4 {
                w.put_ue(1);
            }
            w.put_ue(0);
            w.put_ue(1);
            let mut nal = vec![0x67];
            nal.extend(escape_rbsp(&w.finish_rbsp()));
            parse_sps(&nal)
        };
        let ok = hrd(1).expect("two cpb entries");
        assert_eq!(ok.restriction.expect("r").max_dec_frame_buffering, 1);
        // A hostile count makes the VUI unreadable, not the SPS: the fields
        // before it still parse, and the restriction is unknown.
        for hostile in [32, u32::MAX - 1] {
            let s = hrd(hostile).expect("the SPS itself is fine");
            assert_eq!(s.restriction, None, "cpb_cnt_minus1 = {hostile}");
            assert_eq!((s.id, s.max_num_ref_frames), (0, 1));
        }
    }

    /// An SPS cut off inside its VUI keeps everything before it.
    #[test]
    fn a_vui_cut_short_leaves_the_restriction_unknown() {
        let nal = sps_nal(&Spec::default());
        let full = parse_sps(&nal).expect("parse");
        assert!(full.restriction.is_some(), "premise");
        // The restriction is the last thing in the SPS: dropping the final
        // bytes cuts it, never the fields before the VUI.
        let cut = parse_sps(&nal[..nal.len() - 2]).expect("the SPS before the VUI is intact");
        assert_eq!(cut.restriction, None);
        assert_eq!(
            Sps {
                restriction: None,
                ..full
            },
            cut
        );
    }

    /// Cut an SPS short at every byte, and flip every bit of it: an error or
    /// a parse, never a panic.
    #[test]
    fn hostile_bytes_never_panic() {
        for spec in [
            Spec::default(),
            Spec {
                profile: 100,
                scaling_list_delta: Some(5),
                poc_type: 1,
                frame_mbs_only: false,
                ..Spec::default()
            },
        ] {
            let nal = sps_nal(&spec);
            for cut in 0..nal.len() {
                let _ = parse_sps(&nal[..cut]);
            }
            for byte in 0..nal.len() {
                for bit in 0..8 {
                    let mut flipped = nal.clone();
                    flipped[byte] ^= 1 << bit;
                    let _ = parse_sps(&flipped);
                }
            }
        }
        // A run of zeros longer than any code: the prefix limit stops it.
        for len in [4, 8, 64, 1024] {
            let mut nal = vec![0x67, 77, 0, 40];
            nal.extend(vec![0u8; len]);
            let _ = parse_sps(&nal);
        }
    }

    proptest::proptest! {
        /// Arbitrary bytes after a plausible header never panic either parser.
        #[test]
        fn arbitrary_bytes_never_panic(
            data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
            profile in proptest::prelude::prop_oneof![
                proptest::prelude::Just(77u8),
                proptest::prelude::Just(100u8),
                proptest::prelude::any::<u8>()
            ],
        ) {
            let mut sps = vec![0x67, profile];
            sps.extend(&data);
            let _ = parse_sps(&sps);
            let mut pps = vec![0x68];
            pps.extend(&data);
            let _ = parse_pps(&pps);
        }
    }

    /// A PPS: `pic_parameter_set_id`, `seq_parameter_set_id`, CABAC, and the
    /// flags the slice-header syntax depends on.
    fn pps_nal(cabac: bool, deblock: bool, redundant: bool, slice_groups: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put_ue(3); // pic_parameter_set_id
        w.put_ue(2); // seq_parameter_set_id
        w.put_bit(cabac);
        w.put_bit(false); // bottom_field_pic_order_in_frame_present_flag
        w.put_ue(slice_groups);
        w.put_ue(2); // num_ref_idx_l0_default_active_minus1
        w.put_ue(0);
        w.put_bit(true); // weighted_pred_flag
        w.put_bits(0, 2);
        for _ in 0..3 {
            w.put_se(0);
        }
        w.put_bit(deblock);
        w.put_bit(false);
        w.put_bit(redundant);
        let mut nal = vec![0x68];
        nal.extend(escape_rbsp(&w.finish_rbsp()));
        nal
    }

    #[test]
    fn pps_fields_parse() {
        let p = parse_pps(&pps_nal(true, true, false, 0)).expect("parse");
        assert_eq!((p.pps_id, p.sps_id), (3, 2));
        assert!(p.cabac && p.deblocking_control_present && !p.redundant_pic_cnt_present);
        assert!(p.weighted_pred && !p.bottom_field_pic_order_in_frame_present);
        assert_eq!(p.num_ref_idx_l0_default, 3);
        let q = parse_pps(&pps_nal(false, false, true, 0)).expect("parse");
        assert!(!q.cabac && !q.deblocking_control_present && q.redundant_pic_cnt_present);
    }

    #[test]
    fn pps_refuses_slice_groups_and_foreign_nals() {
        assert_eq!(
            parse_pps(&pps_nal(true, true, false, 1)),
            Err(ParseError::Unsupported("slice groups"))
        );
        assert_eq!(parse_pps(&[]), Err(ParseError::Truncated));
        let mut sps_header = pps_nal(true, true, false, 0);
        sps_header[0] = 0x67;
        assert_eq!(
            parse_pps(&sps_header),
            Err(ParseError::Unsupported("not a PPS"))
        );
        let ok = pps_nal(true, true, false, 0);
        for cut in 1..ok.len() - 1 {
            assert!(parse_pps(&ok[..cut]).is_err(), "cut {cut}");
        }
    }
}
