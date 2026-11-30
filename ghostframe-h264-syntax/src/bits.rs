// SPDX-License-Identifier: MIT OR Apache-2.0
//! MSB-first bit reader and writer with the Exp-Golomb codes of 9.1.

use thiserror::Error;

/// Why a parse stopped.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    /// Ran out of bits.
    #[error("ran out of bits")]
    Truncated,
    /// Not a coded slice NAL (type 1 or 5).
    #[error("not a coded slice NAL unit")]
    NotASlice,
    /// A syntax element outside what the caller models (B/SP/SI slices,
    /// weighted prediction, a malformed `ue(v)`, a value out of range).
    #[error("unsupported syntax: {0}")]
    Unsupported(&'static str),
}

/// MSB-first bit reader over an RBSP (emulation prevention already removed).
#[derive(Debug, Clone)]
pub struct BitReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Bits consumed so far.
    pub fn bit_pos(&self) -> usize {
        self.pos
    }

    pub fn bit(&mut self) -> Result<bool, ParseError> {
        let byte = self.bytes.get(self.pos / 8).ok_or(ParseError::Truncated)?;
        let bit = byte & (0x80 >> (self.pos % 8)) != 0;
        self.pos += 1;
        Ok(bit)
    }

    /// `u(1)`, as a flag.
    pub fn flag(&mut self) -> Result<bool, ParseError> {
        self.bit()
    }

    /// `u(n)` for `n <= 64`.
    ///
    /// # Panics
    /// When `n > 64`. Every caller passes a constant: a wider field is a bug
    /// in the caller, not a property of the stream.
    pub fn bits(&mut self, n: u32) -> Result<u64, ParseError> {
        assert!(n <= 64, "u({n}) does not fit a u64");
        let mut v = 0u64;
        for _ in 0..n {
            v = (v << 1) | u64::from(self.bit()?);
        }
        Ok(v)
    }

    /// `u(n)` for `n <= 32`.
    ///
    /// # Panics
    /// When `n > 32`.
    pub fn bits_u32(&mut self, n: u32) -> Result<u32, ParseError> {
        assert!(n <= 32, "u({n}) does not fit a u32");
        // At most 32 bits were read, so the narrowing cannot lose any.
        Ok(self.bits(n)? as u32)
    }

    /// `ue(v)`. Refuses a code with more than 31 leading zeros: that code can
    /// only be `u32::MAX` or larger, and no element read here can be.
    pub fn ue(&mut self) -> Result<u32, ParseError> {
        let mut zeros = 0u32;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return Err(ParseError::Unsupported("ue(v) longer than 32 bits"));
            }
        }
        let rest = self.bits(zeros)?;
        u32::try_from((1u64 << zeros) - 1 + rest)
            .map_err(|_| ParseError::Unsupported("ue(v) overflows u32"))
    }

    /// `se(v)`.
    pub fn se(&mut self) -> Result<i32, ParseError> {
        let k = self.ue()?;
        // k <= 2^32 - 2, so the magnitude is at most 2^31 - 1 and always fits;
        // the conversion is checked anyway so the reader has no way to panic.
        let magnitude = i32::try_from(k.div_ceil(2))
            .map_err(|_| ParseError::Unsupported("se(v) overflows i32"))?;
        Ok(if k % 2 == 1 { magnitude } else { -magnitude })
    }
}

/// MSB-first bit writer.
#[derive(Debug, Default, Clone)]
pub struct BitWriter {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitWriter {
    pub fn put_bit(&mut self, bit: bool) {
        if self.bit_len.is_multiple_of(8) {
            self.bytes.push(0);
        }
        if bit {
            let last = self.bytes.len() - 1;
            self.bytes[last] |= 0x80 >> (self.bit_len % 8);
        }
        self.bit_len += 1;
    }

    /// The low `n` bits of `value`, most significant first.
    ///
    /// # Panics
    /// When `n > 64`.
    pub fn put_bits(&mut self, value: u64, n: u32) {
        assert!(n <= 64, "u({n}) does not fit a u64");
        for i in (0..n).rev() {
            self.put_bit((value >> i) & 1 == 1);
        }
    }

    pub fn put_ue(&mut self, value: u32) {
        let x = u64::from(value) + 1;
        let len = 64 - x.leading_zeros();
        self.put_bits(0, len - 1);
        self.put_bits(x, len);
    }

    /// # Panics
    /// On `i32::MIN`, which has no `se(v)` code.
    pub fn put_se(&mut self, value: i32) {
        assert!(value != i32::MIN, "se(v) cannot code i32::MIN");
        let mapped = if value > 0 {
            (value as u32) * 2 - 1
        } else {
            value.unsigned_abs() * 2
        };
        self.put_ue(mapped);
    }

    pub fn bit_len(&self) -> usize {
        self.bit_len
    }

    /// The bits written, the last byte zero-padded.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// `rbsp_trailing_bits()`: a stop bit, then zeros to the byte boundary.
    pub fn finish_rbsp(mut self) -> Vec<u8> {
        self.put_bit(true);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn ue_se_round_trip(
            u in any::<u32>().prop_filter("u32::MAX needs a 32-zero prefix", |v| *v != u32::MAX),
            s in any::<i32>().prop_filter("i32::MIN has no se(v)", |v| *v != i32::MIN),
        ) {
            let mut w = BitWriter::default();
            w.put_ue(u);
            w.put_se(s);
            w.put_bits(0b101, 3);
            let bytes = w.into_bytes();
            let mut r = BitReader::new(&bytes);
            prop_assert_eq!(r.ue().unwrap(), u);
            prop_assert_eq!(r.se().unwrap(), s);
            prop_assert_eq!(r.bits(3).unwrap(), 0b101);
        }

        /// No input, however hostile, panics the reader.
        #[test]
        fn reading_arbitrary_bytes_never_panics(data in proptest::collection::vec(any::<u8>(), 0..40)) {
            let mut r = BitReader::new(&data);
            while r.ue().is_ok() {}
            let mut r = BitReader::new(&data);
            while r.se().is_ok() {}
        }
    }

    /// `n` zero bits, a one, then `n` bits of `rest`.
    fn code(zeros: u32, rest: u64) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put_bits(0, zeros);
        w.put_bit(true);
        w.put_bits(rest, zeros);
        w.put_bits(0, 8);
        w.into_bytes()
    }

    #[test]
    fn ue_prefix_limit_is_31_zeros() {
        // 31 zeros: the largest code that fits, 2^32 - 2.
        assert_eq!(
            BitReader::new(&code(31, (1 << 31) - 1)).ue(),
            Ok(u32::MAX - 1)
        );
        // 32 zeros would be u32::MAX or more: refused.
        assert_eq!(
            BitReader::new(&code(32, 0)).ue(),
            Err(ParseError::Unsupported("ue(v) longer than 32 bits"))
        );
        // A long run of zeros ends the read at the limit, not at the end of
        // the buffer, and never shifts past a u64.
        for zeros in [33usize, 64, 65, 200] {
            let bytes = vec![0u8; zeros.div_ceil(8) + 1];
            assert_eq!(
                BitReader::new(&bytes).ue(),
                Err(ParseError::Unsupported("ue(v) longer than 32 bits")),
                "{zeros} zeros"
            );
        }
        // Zeros to the end of the data: truncation, not a prefix error.
        assert_eq!(BitReader::new(&[0, 0]).ue(), Err(ParseError::Truncated));
    }

    /// The largest `ue(v)` this reader accepts maps to an `se(v)` of
    /// +-(2^31 - 1), so the narrowing to i32 in `se` cannot fail.
    #[test]
    fn the_extreme_se_values_fit_an_i32() {
        for (k, want) in [(u32::MAX - 1, -i32::MAX), (u32::MAX - 2, i32::MAX)] {
            let mut w = BitWriter::default();
            w.put_ue(k);
            assert_eq!(BitReader::new(&w.into_bytes()).se(), Ok(want), "k = {k}");
        }
    }

    #[test]
    fn wide_reads_are_bounded_by_the_caller() {
        let data = [0xAB; 9];
        assert_eq!(BitReader::new(&data).bits(64), Ok(0xABAB_ABAB_ABAB_ABAB));
        assert_eq!(BitReader::new(&data).bits_u32(32), Ok(0xABAB_ABAB));
        assert_eq!(
            BitReader::new(&data[..3]).bits(32),
            Err(ParseError::Truncated)
        );
    }

    #[test]
    #[should_panic(expected = "does not fit a u64")]
    fn bits_wider_than_64_is_a_caller_bug() {
        let _ = BitReader::new(&[0; 16]).bits(65);
    }

    #[test]
    #[should_panic(expected = "does not fit a u32")]
    fn bits_u32_wider_than_32_is_a_caller_bug() {
        let _ = BitReader::new(&[0; 16]).bits_u32(33);
    }

    #[test]
    #[should_panic(expected = "i32::MIN")]
    fn se_of_i32_min_is_refused() {
        BitWriter::default().put_se(i32::MIN);
    }

    #[test]
    fn rbsp_trailing_bits_stop_bit_then_zero_pad() {
        let mut w = BitWriter::default();
        w.put_bits(0b101, 3);
        assert_eq!(w.bit_len(), 3);
        assert_eq!(w.clone().into_bytes(), vec![0b1010_0000]);
        assert_eq!(w.finish_rbsp(), vec![0b1011_0000]);
        // On a byte boundary the stop bit opens a new byte.
        let mut w = BitWriter::default();
        w.put_bits(0xFF, 8);
        assert_eq!(w.finish_rbsp(), vec![0xFF, 0x80]);
    }
}
