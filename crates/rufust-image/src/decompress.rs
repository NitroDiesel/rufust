//! Building blocks shared by the WIM chunk decompressors ([`crate::lzx`] and
//! [`crate::xpress`]): the 16-bit little-endian bit reader, canonical
//! Huffman decoding, and LZ77 match copying.
//!
//! Ported from wimlib 1.14.4 as bundled with upstream Rufus
//! (`src/wimlib/wimlib/decompress_common.h` and `decompress_common.c`, LGPL
//! 3.0 or later). The bit reader keeps wimlib's exact buffering, since the
//! LZX "align to 16 bits" step depends on it. Malformed input never reads or
//! writes out of bounds: it produces [`Corrupt`] or, like wimlib, zero bits
//! past the end of the input.

/// The compressed data is malformed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Corrupt;

/// wimlib's `struct input_bitstream`: bits are taken most significant first
/// from 16-bit little-endian words, and held left-justified in `bitbuf`.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    next: usize,
    bitbuf: u32,
    bitsleft: u32,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: 0,
            bitbuf: 0,
            bitsleft: 0,
        }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.next
    }

    fn le16(&self) -> u32 {
        u32::from(u16::from_le_bytes([
            self.data[self.next],
            self.data[self.next + 1],
        ]))
    }

    /// `bitstream_ensure_bits`, for at most 17 bits. Past the end of the
    /// input the buffer is padded with zero bits, as wimlib does.
    pub(crate) fn ensure(&mut self, bits: u32) {
        debug_assert!(bits <= 17);
        if self.bitsleft >= bits {
            return;
        }
        if self.remaining() < 2 {
            self.bitsleft = 32;
            return;
        }
        self.bitbuf |= self.le16() << (16 - self.bitsleft);
        self.next += 2;
        self.bitsleft += 16;
        if bits == 17 && self.bitsleft == 16 {
            if self.remaining() < 2 {
                self.bitsleft = 32;
                return;
            }
            self.bitbuf |= self.le16();
            self.next += 2;
            self.bitsleft = 32;
        }
    }

    pub(crate) fn peek(&self, bits: u32) -> u32 {
        (self.bitbuf >> 1) >> (31 - bits)
    }

    pub(crate) fn remove(&mut self, bits: u32) {
        // `bits <= bitsleft` always holds after `ensure`; saturate rather
        // than trust it.
        self.bitbuf = self.bitbuf.checked_shl(bits).unwrap_or(0);
        self.bitsleft = self.bitsleft.saturating_sub(bits);
    }

    pub(crate) fn pop(&mut self, bits: u32) -> u32 {
        let value = self.peek(bits);
        self.remove(bits);
        value
    }

    pub(crate) fn read(&mut self, bits: u32) -> u32 {
        self.ensure(bits);
        self.pop(bits)
    }

    /// `bitstream_read_byte`: a whole byte from the input, or 0 at its end.
    pub(crate) fn read_byte(&mut self) -> u8 {
        match self.data.get(self.next) {
            Some(byte) => {
                self.next += 1;
                *byte
            }
            None => 0,
        }
    }

    pub(crate) fn read_u16(&mut self) -> u16 {
        if self.remaining() < 2 {
            return 0;
        }
        let value = self.le16() as u16;
        self.next += 2;
        value
    }

    pub(crate) fn read_u32(&mut self) -> u32 {
        if self.remaining() < 4 {
            return 0;
        }
        let at = self.next;
        self.next += 4;
        u32::from_le_bytes(self.data[at..at + 4].try_into().expect("4 bytes"))
    }

    pub(crate) fn read_bytes(&mut self, out: &mut [u8]) -> Result<(), Corrupt> {
        if self.remaining() < out.len() {
            return Err(Corrupt);
        }
        out.copy_from_slice(&self.data[self.next..self.next + out.len()]);
        self.next += out.len();
        Ok(())
    }

    /// `bitstream_align`: drop the rest of the current 16-bit word.
    pub(crate) fn align(&mut self) {
        self.bitsleft = 0;
        self.bitbuf = 0;
    }
}

/// A canonical Huffman code, decoded with one table indexed by the longest
/// codeword actually used. Entries are `symbol << 5 | length`.
pub(crate) struct Huffman {
    table: Vec<u32>,
    table_bits: u32,
    /// The format's longest codeword, which [`Self::decode`] makes sure is
    /// buffered, exactly as wimlib's `read_huffsym` does.
    max_len: u32,
}

impl Huffman {
    pub(crate) fn new(max_len: u32) -> Self {
        Self {
            table: vec![0],
            table_bits: 0,
            max_len,
        }
    }

    /// `make_huffman_decode_table`: the lengths must form a complete prefix
    /// code, or be all zero (an empty code, which decodes symbol 0 from no
    /// bits).
    pub(crate) fn build(&mut self, lens: &[u8]) -> Result<(), Corrupt> {
        let max = self.max_len as usize;
        let mut counts = [0u32; 17];
        for &len in lens {
            if usize::from(len) > max {
                return Err(Corrupt);
            }
            counts[usize::from(len)] += 1;
        }
        let mut remainder: i64 = 1;
        let mut used = 0;
        for (len, &count) in counts.iter().enumerate().take(max + 1).skip(1) {
            remainder = (remainder << 1) - i64::from(count);
            if remainder < 0 {
                return Err(Corrupt);
            }
            if count != 0 {
                used = len;
            }
        }
        if remainder != 0 {
            if remainder != 1 << max {
                return Err(Corrupt);
            }
            self.table.clear();
            self.table.push(0);
            self.table_bits = 0;
            return Ok(());
        }
        let bits = used as u32;
        self.table.clear();
        self.table.resize(1 << bits, 0);
        // Codewords are assigned in order of length, then symbol, so each
        // one fills the next 2^(bits - len) entries.
        let mut at = 0usize;
        for len in 1..=used {
            for (symbol, _) in lens
                .iter()
                .enumerate()
                .filter(|(_, l)| usize::from(**l) == len)
            {
                let span = 1usize << (used - len);
                let entry = ((symbol as u32) << 5) | len as u32;
                self.table[at..at + span].fill(entry);
                at += span;
            }
        }
        debug_assert_eq!(at, self.table.len());
        self.table_bits = bits;
        Ok(())
    }

    /// `read_huffsym`.
    pub(crate) fn decode(&self, input: &mut BitReader<'_>) -> u32 {
        input.ensure(self.max_len);
        let entry = self.table[input.peek(self.table_bits) as usize];
        input.remove(entry & 0x1f);
        entry >> 5
    }
}

/// `lz_copy`: append `length` bytes starting `offset` bytes back, where the
/// output so far is `out[..*pos]` and the match must end by `end`.
pub(crate) fn lz_copy(
    out: &mut [u8],
    pos: &mut usize,
    end: usize,
    length: usize,
    offset: usize,
) -> Result<(), Corrupt> {
    if offset == 0 || offset > *pos || length > end.saturating_sub(*pos) || end > out.len() {
        return Err(Corrupt);
    }
    let start = *pos;
    if offset >= length {
        out.copy_within(start - offset..start - offset + length, start);
    } else {
        // Overlapping: byte by byte repeats the last `offset` bytes.
        for at in start..start + length {
            out[at] = out[at - offset];
        }
    }
    *pos += length;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The writer side of [`BitReader`], for building test streams: bits go
    /// most significant first into 16-bit little-endian words.
    #[derive(Default)]
    pub(crate) struct BitWriter {
        pub(crate) out: Vec<u8>,
        word: u32,
        count: u32,
    }

    impl BitWriter {
        pub(crate) fn bits(&mut self, value: u32, count: u32) {
            for bit in (0..count).rev() {
                self.word = (self.word << 1) | ((value >> bit) & 1);
                self.count += 1;
                if self.count == 16 {
                    self.out.extend((self.word as u16).to_le_bytes());
                    self.word = 0;
                    self.count = 0;
                }
            }
        }

        /// Pad the current word with zero bits.
        pub(crate) fn flush(&mut self) {
            if self.count > 0 {
                self.bits(0, 16 - self.count);
            }
        }

        /// LZX's uncompressed-block alignment: like `ensure(1)` then
        /// `align()`, a stream that is already aligned skips a whole word.
        pub(crate) fn align_for_lzx(&mut self) {
            if self.count == 0 {
                self.bits(0, 16);
            } else {
                self.flush();
            }
        }

        pub(crate) fn finish(mut self) -> Vec<u8> {
            self.flush();
            self.out
        }
    }

    /// Canonical codewords for `lens`, as [`Huffman::build`] assigns them.
    pub(crate) fn codewords(lens: &[u8]) -> Vec<(u32, u32)> {
        let mut codes = vec![(0, 0); lens.len()];
        let mut code = 0u32;
        for len in 1..=16u8 {
            for (symbol, _) in lens.iter().enumerate().filter(|(_, l)| **l == len) {
                codes[symbol] = (code, u32::from(len));
                code += 1;
            }
            code <<= 1;
        }
        codes
    }

    #[test]
    fn bits_round_trip_through_little_endian_words() {
        let mut writer = BitWriter::default();
        writer.bits(0b101, 3);
        writer.bits(0x1_2345, 17);
        writer.bits(0x7f, 7);
        let bytes = writer.finish();
        let mut reader = BitReader::new(&bytes);
        assert_eq!(reader.read(3), 0b101);
        assert_eq!(reader.read(17), 0x1_2345);
        assert_eq!(reader.read(7), 0x7f);
        // Past the end, wimlib reads zeros.
        assert_eq!(reader.read(16), 0);
    }

    #[test]
    fn huffman_codes_must_be_complete_or_empty() {
        let mut code = Huffman::new(4);
        code.build(&[1, 2, 3, 3]).expect("complete code");
        let codes = codewords(&[1, 2, 3, 3]);
        let mut writer = BitWriter::default();
        for symbol in [3, 0, 2, 1, 0] {
            writer.bits(codes[symbol].0, codes[symbol].1);
        }
        let bytes = writer.finish();
        let mut reader = BitReader::new(&bytes);
        let decoded: Vec<_> = (0..5).map(|_| code.decode(&mut reader)).collect();
        assert_eq!(decoded, [3, 0, 2, 1, 0]);

        assert_eq!(code.build(&[1, 1, 1]), Err(Corrupt), "over-subscribed");
        assert_eq!(code.build(&[1, 2, 0]), Err(Corrupt), "incomplete");
        assert_eq!(code.build(&[5, 1]), Err(Corrupt), "longer than allowed");
        code.build(&[0, 0, 0]).expect("empty code");
        let mut reader = BitReader::new(&[0xff, 0xff]);
        assert_eq!(code.decode(&mut reader), 0);
    }

    #[test]
    fn matches_copy_overlapping_runs_and_stay_in_bounds() {
        let mut out = vec![0u8; 10];
        out[..2].copy_from_slice(b"ab");
        let mut pos = 2;
        lz_copy(&mut out, &mut pos, 10, 6, 2).expect("overlapping copy");
        assert_eq!(&out[..8], b"abababab");
        assert_eq!(lz_copy(&mut out, &mut pos, 10, 3, 1), Err(Corrupt));
        assert_eq!(lz_copy(&mut out, &mut pos, 10, 1, 9), Err(Corrupt));
        assert_eq!(lz_copy(&mut out, &mut pos, 10, 1, 0), Err(Corrupt));
        lz_copy(&mut out, &mut pos, 10, 2, 8).expect("copy from the start");
        assert_eq!(&out, b"ababababab");
    }
}
