// SPDX-License-Identifier: MIT OR Apache-2.0
//! Annex-B framing and emulation prevention (7.4.1, B.1).

/// `nal_unit_type` of a non-IDR coded slice (Table 7-1).
pub const NAL_SLICE: u8 = 1;
/// `nal_unit_type` of an IDR slice.
pub const NAL_IDR: u8 = 5;
/// `nal_unit_type` of a sequence parameter set.
pub const NAL_SPS: u8 = 7;
/// `nal_unit_type` of a picture parameter set.
pub const NAL_PPS: u8 = 8;

/// One NAL unit of an Annex-B stream: its byte range in the stream, header
/// byte included, start code and trailing zero bytes excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NalSpan {
    pub start: usize,
    pub end: usize,
}

impl NalSpan {
    /// The `nal_unit_type` of this unit in `au`, the stream it was cut from.
    ///
    /// # Panics
    /// When `au` is not that stream (the span is out of its range).
    pub fn nal_type(&self, au: &[u8]) -> u8 {
        au[self.start] & 0x1F
    }
}

/// Split an Annex-B stream into its NAL units.
pub fn nal_spans(data: &[u8]) -> Vec<NalSpan> {
    // Payload starts: the byte after every `00 00 01`.
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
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
        let mut end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            spans.push(NalSpan { start, end });
        }
    }
    spans
}

/// [`nal_spans`], as slices: start codes removed, trailing zero bytes of a
/// unit trimmed.
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    nal_spans(data)
        .into_iter()
        .map(|s| &data[s.start..s.end])
        .collect()
}

/// Insert emulation-prevention bytes into an RBSP: no `00 00 0x` (x <= 3)
/// survives.
///
/// This does not append `03` after an RBSP that ends in `00` (7.4.1 asks for
/// one). The NALs written here end in `rbsp_trailing_bits`, whose last byte is
/// never zero, so the case does not arise; the behaviour is kept, and pinned
/// by a test, rather than changed under callers that rely on a prefix copy.
pub fn escape_rbsp(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + rbsp.len() / 64 + 1);
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// Remove emulation-prevention bytes: every `00 00 03` becomes `00 00`.
pub fn unescape_nal(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn escape_round_trip(data in proptest::collection::vec(prop_oneof![Just(0u8), Just(1u8), Just(3u8), any::<u8>()], 0..64)) {
            let esc = escape_rbsp(&data);
            // No start-code emulation survives.
            prop_assert!(!esc.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
            prop_assert_eq!(unescape_nal(&esc), data);
        }
    }

    #[test]
    fn escape_known_vector() {
        assert_eq!(escape_rbsp(&[0, 0, 1]), vec![0, 0, 3, 1]);
        assert_eq!(escape_rbsp(&[0, 0, 0]), vec![0, 0, 3, 0]);
        assert_eq!(escape_rbsp(&[0, 0, 4]), vec![0, 0, 4]);
        assert_eq!(
            escape_rbsp(&[0, 0, 0, 0, 0, 1]),
            vec![0, 0, 3, 0, 0, 3, 0, 1]
        );
        assert_eq!(unescape_nal(&[0, 0, 3, 1]), vec![0, 0, 1]);
    }

    /// 7.4.1 asks for a `03` after an RBSP that ends in `00`. Neither encoder
    /// ever did (an RBSP ends in its stop bit), and a caller copies a prefix of
    /// an escaped NAL on that basis: pinned so a change is deliberate.
    #[test]
    fn a_trailing_zero_run_gets_no_closing_03() {
        assert_eq!(escape_rbsp(&[1, 0, 0]), vec![1, 0, 0]);
        assert_eq!(unescape_nal(&[1, 0, 0]), vec![1, 0, 0]);
    }

    #[test]
    fn spans_handle_three_and_four_byte_start_codes() {
        let data = [
            0, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 8, 0, 0, 0, 0, 1, 0x65, 7,
        ];
        let spans = nal_spans(&data);
        let bodies: Vec<&[u8]> = spans.iter().map(|s| &data[s.start..s.end]).collect();
        assert_eq!(bodies, [&[0x67, 9][..], &[0x68, 8], &[0x65, 7]]);
        assert_eq!(split_annexb(&data), bodies);
        assert_eq!(
            spans.iter().map(|s| s.nal_type(&data)).collect::<Vec<_>>(),
            [NAL_SPS, NAL_PPS, NAL_IDR]
        );
    }

    #[test]
    fn empty_and_start_code_only_streams_have_no_units() {
        assert!(nal_spans(&[]).is_empty());
        assert!(nal_spans(&[0, 0, 1]).is_empty());
        assert!(nal_spans(&[0, 0, 0, 1, 0, 0, 1]).is_empty());
        assert!(split_annexb(&[1, 2, 3]).is_empty());
    }
}
