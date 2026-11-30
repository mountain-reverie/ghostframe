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
//!    rewrite below needs fields at its far end. The parser is
//!    `ghostframe-h264-syntax`'s, shared with the server; this module maps its
//!    errors to `None`.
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

use ghostframe_h264_syntax::{
    escape_rbsp, parse_sps_rbsp, unescape_nal, BitReader, BitWriter, NAL_SPS,
};
pub use ghostframe_h264_syntax::{nal_spans, BitstreamRestriction, NalSpan, Sps};

/// Parse an SPS NAL (header byte included, still escaped).
pub fn parse_sps(nal: &[u8]) -> Option<Sps> {
    ghostframe_h264_syntax::parse_sps(nal).ok()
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
        let rbsp = unescape_nal(&nal[1..]);
        let Ok(sps) = parse_sps_rbsp(&rbsp) else {
            continue;
        };
        let Some(dpb) = low_latency_dpb(&sps) else {
            continue;
        };
        let mdfb_bit = sps.restriction.expect("low_latency_dpb checked").mdfb_bit;
        let mut w = BitWriter::default();
        let mut r = BitReader::new(&rbsp);
        for _ in 0..mdfb_bit {
            w.put_bit(r.bit().expect("bits before an already-parsed field"));
        }
        w.put_ue(dpb);
        let mut new_nal = vec![nal[0]];
        new_nal.extend_from_slice(&escape_rbsp(&w.finish_rbsp()));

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
    use ghostframe_h264_syntax::escape_rbsp as escape;

    /// The writer's old shape, so the SPS builders below read as they did
    /// when this module had a writer of its own.
    trait BitWriterExt {
        fn bit(&mut self, b: u32);
        fn ue(&mut self, v: u32);
        fn finish(self) -> Vec<u8>;
    }

    impl BitWriterExt for BitWriter {
        fn bit(&mut self, b: u32) {
            self.put_bit(b != 0);
        }
        fn ue(&mut self, v: u32) {
            self.put_ue(v);
        }
        fn finish(self) -> Vec<u8> {
            self.finish_rbsp()
        }
    }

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
        let mut w = BitWriter::default();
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
        let mut w = BitWriter::default();
        w.ue(0);
        w.ue(0);
        w.finish()
    }

    /// A slice's RBSP: only the first few fields.
    fn slice_rbsp(frame_num: u32, log2: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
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
                    ..after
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
