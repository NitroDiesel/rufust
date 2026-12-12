//! The XPRESS (Huffman) decompressor for one chunk of a WIM resource.
//!
//! Each chunk starts with 256 bytes holding the 512 four-bit codeword
//! lengths, followed by a bitstream of literals and matches. Ported from
//! wimlib 1.14.4 as bundled with upstream Rufus (`src/wimlib/
//! xpress_decompress.c`, LGPL 3.0 or later).

use crate::decompress::{lz_copy, BitReader, Corrupt, Huffman};

const NUM_CHARS: u32 = 256;
const NUM_SYMBOLS: usize = 512;
const MAX_CODEWORD_LEN: u32 = 15;
const MIN_MATCH_LEN: usize = 3;
/// XPRESS offsets are at most 65535, so chunks hold at most 64 KiB.
pub const MAX_CHUNK_SIZE: usize = 65536;

pub struct Xpress {
    lens: [u8; NUM_SYMBOLS],
    code: Huffman,
}

impl Default for Xpress {
    fn default() -> Self {
        Self {
            lens: [0; NUM_SYMBOLS],
            code: Huffman::new(MAX_CODEWORD_LEN),
        }
    }
}

impl Xpress {
    /// `xpress_decompress`: fill all of `out` from `input`.
    pub fn decompress(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), Corrupt> {
        if out.len() > MAX_CHUNK_SIZE || input.len() < NUM_SYMBOLS / 2 {
            return Err(Corrupt);
        }
        for (i, byte) in input[..NUM_SYMBOLS / 2].iter().enumerate() {
            self.lens[2 * i] = byte & 0xf;
            self.lens[2 * i + 1] = byte >> 4;
        }
        self.code.build(&self.lens)?;
        let mut bits = BitReader::new(&input[NUM_SYMBOLS / 2..]);
        let mut pos = 0;
        while pos != out.len() {
            let sym = self.code.decode(&mut bits);
            if sym < NUM_CHARS {
                out[pos] = sym as u8;
                pos += 1;
                continue;
            }
            let mut length = (sym & 0xf) as usize;
            let log2_offset = (sym >> 4) & 0xf;
            bits.ensure(16);
            let offset = (1usize << log2_offset) | bits.pop(log2_offset) as usize;
            if length == 0xf {
                length += usize::from(bits.read_byte());
                if length == 0xf + 0xff {
                    length = usize::from(bits.read_u16());
                }
            }
            length += MIN_MATCH_LEN;
            let end = out.len();
            lz_copy(out, &mut pos, end, length, offset)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decompress::tests::BitWriter;

    /// Every symbol gets a 9-bit code (a complete code over 512 symbols),
    /// so symbol `s` is written as `s` in 9 bits.
    const NINE_BITS: [u8; NUM_SYMBOLS / 2] = [0x99; NUM_SYMBOLS / 2];

    enum Op {
        Literal(u8),
        /// Length (at most 17, so without extra length bytes) and offset.
        Match(usize, usize),
    }

    fn write(writer: &mut BitWriter, op: &Op) {
        match *op {
            Op::Literal(byte) => writer.bits(u32::from(byte), 9),
            Op::Match(length, offset) => {
                let log2 = usize::BITS - 1 - offset.leading_zeros();
                let short = (length - MIN_MATCH_LEN).min(0xf) as u32;
                writer.bits(NUM_CHARS | (log2 << 4) | short, 9);
                writer.bits((offset - (1 << log2)) as u32, log2);
            }
        }
    }

    fn stream(ops: &[Op]) -> Vec<u8> {
        let mut writer = BitWriter::default();
        for op in ops {
            write(&mut writer, op);
        }
        let mut input = NINE_BITS.to_vec();
        input.extend(writer.finish());
        input
    }

    #[test]
    fn literals_and_matches_decode() {
        let ops = [
            Op::Literal(b'w'),
            Op::Literal(b'i'),
            Op::Literal(b'm'),
            Op::Match(9, 3),
            Op::Literal(b'!'),
        ];
        let mut xpress = Xpress::default();
        let mut out = vec![0u8; 13];
        xpress
            .decompress(&stream(&ops), &mut out)
            .expect("decompress");
        assert_eq!(&out, b"wimwimwimwim!");
    }

    #[test]
    fn long_matches_read_extra_length_bytes_after_the_loaded_words() {
        // Two literals and a match symbol (offset 1 has no offset bits) use
        // 27 bits; the decoder has then loaded three words and holds 21
        // bits, so `ensure(16)` loads nothing and the length bytes come
        // right after the third word.
        for (length, extra) in [
            (3 + 0xf + 7, vec![7u8]),
            (3 + 0xf + 0xff + 40, {
                let mut bytes = vec![0xff];
                bytes.extend(((0xf + 0xff + 40) as u16).to_le_bytes());
                bytes
            }),
        ] {
            let mut writer = BitWriter::default();
            write(&mut writer, &Op::Literal(b'z'));
            write(&mut writer, &Op::Literal(b'z'));
            writer.bits(NUM_CHARS | 0xf, 9);
            writer.bits(0, 48 - 27);
            let mut input = NINE_BITS.to_vec();
            input.extend(writer.finish());
            input.extend(extra);
            let mut out = vec![0u8; 2 + length];
            Xpress::default()
                .decompress(&input, &mut out)
                .expect("decompress");
            assert!(out.iter().all(|byte| *byte == b'z'), "length {length}");
        }
    }

    #[test]
    fn malformed_input_is_refused() {
        let mut xpress = Xpress::default();
        let mut out = vec![0u8; 8];
        assert_eq!(xpress.decompress(&[0x99; 100], &mut out), Err(Corrupt));
        // All lengths 1: over-subscribed.
        assert_eq!(xpress.decompress(&[0x11; 300], &mut out), Err(Corrupt));
        // A match before any output.
        let input = stream(&[Op::Match(3, 1)]);
        assert_eq!(xpress.decompress(&input, &mut out), Err(Corrupt));
        // A match running past the end of the chunk.
        let input = stream(&[Op::Literal(1), Op::Match(9, 1)]);
        assert_eq!(xpress.decompress(&input, &mut out), Err(Corrupt));
        let mut huge = vec![0u8; MAX_CHUNK_SIZE + 1];
        assert_eq!(xpress.decompress(&[0x99; 300], &mut huge), Err(Corrupt));
    }
}
