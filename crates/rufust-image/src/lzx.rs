//! The LZX decompressor for one chunk of a WIM resource.
//!
//! WIM files use a restricted LZX: every chunk (32 KiB in Microsoft's WIMs)
//! is decompressed on its own with a window as large as the chunk, and the
//! x86 `E8` call translation is always applied with a fixed file size of
//! 12000000. Ported from wimlib 1.14.4 as bundled with upstream Rufus
//! (`src/wimlib/lzx_decompress.c` and `lzx_common.c`, LGPL 3.0 or later),
//! which also accepts windows up to 2 MiB; so does this.

use crate::decompress::{lz_copy, BitReader, Corrupt, Huffman};

const NUM_CHARS: usize = 256;
const MIN_MATCH_LEN: usize = 2;
const NUM_PRIMARY_LENS: u32 = 7;
const NUM_LEN_HEADERS: u32 = NUM_PRIMARY_LENS + 1;
const BLOCKTYPE_VERBATIM: u32 = 1;
const BLOCKTYPE_ALIGNED: u32 = 2;
const BLOCKTYPE_UNCOMPRESSED: u32 = 3;
pub const MIN_WINDOW_ORDER: u32 = 15;
pub const MAX_WINDOW_ORDER: u32 = 21;
const MAX_OFFSET_SLOTS: usize = 50;
const MAINCODE_MAX_NUM_SYMBOLS: usize = NUM_CHARS + MAX_OFFSET_SLOTS * NUM_LEN_HEADERS as usize;
const LENCODE_NUM_SYMBOLS: usize = 249;
const PRECODE_NUM_SYMBOLS: usize = 20;
const PRECODE_ELEMENT_SIZE: u32 = 4;
const NUM_ALIGNED_OFFSET_BITS: u32 = 3;
const ALIGNEDCODE_NUM_SYMBOLS: usize = 1 << NUM_ALIGNED_OFFSET_BITS;
const ALIGNEDCODE_ELEMENT_SIZE: u32 = 3;
const MIN_ALIGNED_OFFSET_SLOT: usize = 8;
const MAX_MAIN_CODEWORD_LEN: u32 = 16;
const MAX_LEN_CODEWORD_LEN: u32 = 16;
const MAX_PRE_CODEWORD_LEN: u32 = 15;
const MAX_ALIGNED_CODEWORD_LEN: u32 = 7;
const WIM_MAGIC_FILESIZE: i32 = 12_000_000;
const DEFAULT_BLOCK_SIZE: usize = 32768;
const NUM_RECENT_OFFSETS: usize = 3;
/// wimlib's `LZX_READ_LENS_MAX_OVERRUN`: a run may write this far past the
/// lengths it was asked for.
const READ_LENS_MAX_OVERRUN: usize = 50;

/// `lzx_offset_slot_base`, already adjusted for the three repeat offsets.
const OFFSET_SLOT_BASE: [i32; MAX_OFFSET_SLOTS + 1] = [
    -2, -1, 0, 1, 2, 4, 6, 10, 14, 22, 30, 46, 62, 94, 126, 190, 254, 382, 510, 766, 1022, 1534,
    2046, 3070, 4094, 6142, 8190, 12286, 16382, 24574, 32766, 49150, 65534, 98302, 131070, 196606,
    262142, 393214, 524286, 655358, 786430, 917502, 1048574, 1179646, 1310718, 1441790, 1572862,
    1703934, 1835006, 1966078, 2097150,
];

/// `lzx_extra_offset_bits`.
const EXTRA_OFFSET_BITS: [u8; MAX_OFFSET_SLOTS] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14, 15, 15, 16, 16, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17, 17,
];

/// `lzx_get_window_order`: the window for chunks of `chunk_size` bytes, or
/// `None` when LZX cannot hold them.
pub fn window_order(chunk_size: usize) -> Option<u32> {
    if chunk_size == 0 || chunk_size > 1 << MAX_WINDOW_ORDER {
        return None;
    }
    Some(
        chunk_size
            .next_power_of_two()
            .trailing_zeros()
            .max(MIN_WINDOW_ORDER),
    )
}

/// `lzx_get_num_main_syms`.
fn num_main_syms(window_order: u32) -> usize {
    let max_offset = (1i32 << window_order) - MIN_MATCH_LEN as i32 - 1;
    let mut slots = 30;
    while max_offset >= OFFSET_SLOT_BASE[slots] {
        slots += 1;
    }
    NUM_CHARS + slots * NUM_LEN_HEADERS as usize
}

/// A reusable LZX decompressor for chunks of at most `1 << window_order`
/// bytes.
pub struct Lzx {
    window_order: u32,
    num_main_syms: usize,
    main_lens: Vec<u8>,
    len_lens: Vec<u8>,
    aligned_lens: [u8; ALIGNEDCODE_NUM_SYMBOLS],
    precode_lens: [u8; PRECODE_NUM_SYMBOLS],
    main: Huffman,
    lengths: Huffman,
    aligned: Huffman,
    precode: Huffman,
}

impl Lzx {
    pub fn new(window_order: u32) -> Option<Self> {
        if !(MIN_WINDOW_ORDER..=MAX_WINDOW_ORDER).contains(&window_order) {
            return None;
        }
        let num_main_syms = num_main_syms(window_order);
        debug_assert!(num_main_syms <= MAINCODE_MAX_NUM_SYMBOLS);
        Some(Self {
            window_order,
            num_main_syms,
            main_lens: vec![0; num_main_syms + READ_LENS_MAX_OVERRUN],
            len_lens: vec![0; LENCODE_NUM_SYMBOLS + READ_LENS_MAX_OVERRUN],
            aligned_lens: [0; ALIGNEDCODE_NUM_SYMBOLS],
            precode_lens: [0; PRECODE_NUM_SYMBOLS],
            main: Huffman::new(MAX_MAIN_CODEWORD_LEN),
            lengths: Huffman::new(MAX_LEN_CODEWORD_LEN),
            aligned: Huffman::new(MAX_ALIGNED_CODEWORD_LEN),
            precode: Huffman::new(MAX_PRE_CODEWORD_LEN),
        })
    }

    /// `lzx_decompress`: fill all of `out` from `input`.
    pub fn decompress(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), Corrupt> {
        if out.len() > 1 << self.window_order {
            return Err(Corrupt);
        }
        let mut bits = BitReader::new(input);
        let mut recent = [1u32; NUM_RECENT_OFFSETS];
        // Codeword lengths are delta-coded, starting from zero.
        self.main_lens.fill(0);
        self.len_lens.fill(0);
        let mut pos = 0;
        while pos != out.len() {
            let (block_type, block_size) = self.read_block_header(&mut bits, &mut recent)?;
            if block_size < 1 || block_size > out.len() - pos {
                return Err(Corrupt);
            }
            if block_type == BLOCKTYPE_UNCOMPRESSED {
                bits.read_bytes(&mut out[pos..pos + block_size])?;
                // Blocks are 16-bit aligned.
                if block_size & 1 != 0 {
                    bits.read_byte();
                }
                pos += block_size;
            } else {
                self.decompress_block(
                    &mut bits,
                    block_type,
                    pos + block_size,
                    out,
                    &mut pos,
                    &mut recent,
                )?;
            }
        }
        // wimlib skips this when no E8 byte can be present; translating a
        // buffer without E8 bytes changes nothing, so always do it.
        e8_postprocess(out);
        Ok(())
    }

    /// `lzx_read_codeword_lens`: lengths `start..start + count` of `lens`.
    fn read_codeword_lens(
        precode: &mut Huffman,
        precode_lens: &mut [u8; PRECODE_NUM_SYMBOLS],
        bits: &mut BitReader<'_>,
        lens: &mut [u8],
        start: usize,
        count: usize,
    ) -> Result<(), Corrupt> {
        for len in precode_lens.iter_mut() {
            *len = bits.read(PRECODE_ELEMENT_SIZE) as u8;
        }
        precode.build(precode_lens)?;
        let delta = |old: u8, presym: u32| -> u8 {
            let mut len = i32::from(old) - presym as i32;
            if len < 0 {
                len += 17;
            }
            len as u8
        };
        let end = start + count;
        let mut at = start;
        while at < end {
            let presym = precode.decode(bits);
            if presym < 17 {
                lens[at] = delta(lens[at], presym);
                at += 1;
                continue;
            }
            let (run, len) = match presym {
                17 => (4 + bits.read(4) as usize, 0),
                18 => (20 + bits.read(5) as usize, 0),
                _ => {
                    let run = 4 + bits.read(1) as usize;
                    let presym = precode.decode(bits);
                    if presym > 17 {
                        return Err(Corrupt);
                    }
                    (run, delta(lens[at], presym))
                }
            };
            // At most 50 past the end, which the buffers leave room for.
            if at + run > lens.len() {
                return Err(Corrupt);
            }
            lens[at..at + run].fill(len);
            at += run;
        }
        Ok(())
    }

    /// `lzx_read_block_header`.
    fn read_block_header(
        &mut self,
        bits: &mut BitReader<'_>,
        recent: &mut [u32; NUM_RECENT_OFFSETS],
    ) -> Result<(u32, usize), Corrupt> {
        bits.ensure(4);
        let block_type = bits.pop(3);
        let block_size = if bits.pop(1) != 0 {
            DEFAULT_BLOCK_SIZE
        } else {
            let mut size = bits.read(16) as usize;
            if self.window_order >= 16 {
                size = (size << 8) | bits.read(8) as usize;
            }
            size
        };
        match block_type {
            BLOCKTYPE_ALIGNED | BLOCKTYPE_VERBATIM => {
                if block_type == BLOCKTYPE_ALIGNED {
                    for len in self.aligned_lens.iter_mut() {
                        *len = bits.read(ALIGNEDCODE_ELEMENT_SIZE) as u8;
                    }
                }
                let main_syms = self.num_main_syms;
                Self::read_codeword_lens(
                    &mut self.precode,
                    &mut self.precode_lens,
                    bits,
                    &mut self.main_lens,
                    0,
                    NUM_CHARS,
                )?;
                Self::read_codeword_lens(
                    &mut self.precode,
                    &mut self.precode_lens,
                    bits,
                    &mut self.main_lens,
                    NUM_CHARS,
                    main_syms - NUM_CHARS,
                )?;
                Self::read_codeword_lens(
                    &mut self.precode,
                    &mut self.precode_lens,
                    bits,
                    &mut self.len_lens,
                    0,
                    LENCODE_NUM_SYMBOLS,
                )?;
            }
            BLOCKTYPE_UNCOMPRESSED => {
                // The recent offsets follow on the next 16-bit boundary; an
                // already aligned stream skips a whole word.
                bits.ensure(1);
                bits.align();
                for offset in recent.iter_mut() {
                    *offset = bits.read_u32();
                }
                if recent.contains(&0) {
                    return Err(Corrupt);
                }
            }
            _ => return Err(Corrupt),
        }
        Ok((block_type, block_size))
    }

    /// `lzx_decompress_block`: decode up to `block_end` of `out`.
    fn decompress_block(
        &mut self,
        bits: &mut BitReader<'_>,
        block_type: u32,
        block_end: usize,
        out: &mut [u8],
        pos: &mut usize,
        recent: &mut [u32; NUM_RECENT_OFFSETS],
    ) -> Result<(), Corrupt> {
        self.main.build(&self.main_lens[..self.num_main_syms])?;
        self.lengths.build(&self.len_lens[..LENCODE_NUM_SYMBOLS])?;
        let min_aligned_slot = if block_type == BLOCKTYPE_ALIGNED {
            self.aligned.build(&self.aligned_lens)?;
            MIN_ALIGNED_OFFSET_SLOT
        } else {
            MAX_OFFSET_SLOTS
        };
        while *pos != block_end {
            let mainsym = self.main.decode(bits) as usize;
            if mainsym < NUM_CHARS {
                out[*pos] = mainsym as u8;
                *pos += 1;
                continue;
            }
            let header = (mainsym as u32) % NUM_LEN_HEADERS;
            let slot = (mainsym - NUM_CHARS) / NUM_LEN_HEADERS as usize;
            let mut length = header as usize;
            if header == NUM_PRIMARY_LENS {
                length += self.lengths.decode(bits) as usize;
            }
            length += MIN_MATCH_LEN;
            let offset = if slot < NUM_RECENT_OFFSETS {
                // Not a real LRU queue: using R2 does not move R1 to R2.
                let offset = recent[slot];
                recent[slot] = recent[0];
                offset
            } else {
                let extra = u32::from(EXTRA_OFFSET_BITS[slot]);
                let mut offset = if slot >= min_aligned_slot {
                    let verbatim = bits.read(extra - NUM_ALIGNED_OFFSET_BITS);
                    (verbatim << NUM_ALIGNED_OFFSET_BITS) | self.aligned.decode(bits)
                } else {
                    bits.read(extra)
                };
                offset = (offset as i32 + OFFSET_SLOT_BASE[slot]) as u32;
                recent[2] = recent[1];
                recent[1] = recent[0];
                offset
            };
            recent[0] = offset;
            lz_copy(out, pos, block_end, length, offset as usize)?;
        }
        Ok(())
    }
}

/// `undo_translate_target`.
fn undo_translate(target: &mut [u8], input_pos: i32) {
    let abs = i32::from_le_bytes(target[..4].try_into().expect("4 bytes"));
    let rel = if abs >= 0 {
        if abs >= WIM_MAGIC_FILESIZE {
            return;
        }
        abs - input_pos
    } else {
        if abs < -input_pos {
            return;
        }
        abs + WIM_MAGIC_FILESIZE
    };
    target[..4].copy_from_slice(&rel.to_le_bytes());
}

/// `lzx_postprocess`: undo the `E8` call translation. No call may start in
/// the last 10 bytes, and the 4 bytes after a translated `E8` are skipped.
pub(crate) fn e8_postprocess(data: &mut [u8]) {
    if data.len() <= 10 {
        return;
    }
    let limit = data.len() - 10;
    let mut at = 0;
    while at < limit {
        if data[at] == 0xe8 {
            undo_translate(&mut data[at + 1..at + 5], at as i32);
            at += 5;
        } else {
            at += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decompress::tests::{codewords, BitWriter};

    /// `lzx_preprocess`, to build test input as a compressor would.
    fn e8_preprocess(data: &mut [u8]) {
        if data.len() <= 10 {
            return;
        }
        let limit = data.len() - 10;
        let mut at = 0;
        while at < limit {
            if data[at] == 0xe8 {
                let target = &mut data[at + 1..at + 5];
                let rel = i32::from_le_bytes(target[..4].try_into().expect("4 bytes"));
                let pos = at as i32;
                if rel >= -pos && rel < WIM_MAGIC_FILESIZE {
                    let abs = if rel < WIM_MAGIC_FILESIZE - pos {
                        rel + pos
                    } else {
                        rel - WIM_MAGIC_FILESIZE
                    };
                    target.copy_from_slice(&abs.to_le_bytes());
                }
                at += 5;
            } else {
                at += 1;
            }
        }
    }

    fn sample() -> Vec<u8> {
        let mut data = b"LZX test: CALL rel32 follows ".to_vec();
        for i in 0..40u32 {
            data.push(0xe8);
            data.extend((i as i32 * 37 - 300).to_le_bytes());
            data.extend(b"\x90\x90");
        }
        data.extend(b" and the tail must stay untouched \xe8\x01\x02\x03\x04");
        data
    }

    #[test]
    fn window_orders_follow_wimlib() {
        assert_eq!(window_order(32768), Some(15));
        assert_eq!(window_order(4096), Some(15));
        assert_eq!(window_order(65536), Some(16));
        assert_eq!(window_order(1 << 21), Some(21));
        assert_eq!(window_order((1 << 21) + 1), None);
        assert_eq!(window_order(0), None);
        assert_eq!(num_main_syms(15), 256 + 30 * 8);
        assert_eq!(num_main_syms(21), 256 + 50 * 8);
    }

    #[test]
    fn e8_translation_round_trips_and_spares_the_tail() {
        let original = sample();
        let mut data = original.clone();
        e8_preprocess(&mut data);
        assert_ne!(data, original, "the sample has translatable calls");
        e8_postprocess(&mut data);
        assert_eq!(data, original);
        // An E8 in the last 10 bytes is never translated.
        let mut tail = vec![0u8; 20];
        tail[12] = 0xe8;
        tail[13] = 5;
        let copy = tail.clone();
        e8_postprocess(&mut tail);
        assert_eq!(tail, copy);
    }

    /// An uncompressed LZX block holding `data` (already E8-preprocessed).
    fn uncompressed_stream(data: &[u8], recent: [u32; 3]) -> Vec<u8> {
        let mut writer = BitWriter::default();
        writer.bits(BLOCKTYPE_UNCOMPRESSED, 3);
        writer.bits(0, 1);
        writer.bits(data.len() as u32, 16);
        writer.align_for_lzx();
        let mut out = writer.out;
        for offset in recent {
            out.extend(offset.to_le_bytes());
        }
        out.extend(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    #[test]
    fn uncompressed_blocks_copy_bytes_and_undo_the_call_translation() {
        let original = sample();
        let mut preprocessed = original.clone();
        e8_preprocess(&mut preprocessed);
        let stream = uncompressed_stream(&preprocessed, [1, 2, 3]);
        let mut lzx = Lzx::new(15).expect("decompressor");
        let mut out = vec![0u8; original.len()];
        lzx.decompress(&stream, &mut out).expect("decompress");
        assert_eq!(out, original);

        // Zero recent offsets and short input are refused.
        let bad = uncompressed_stream(&preprocessed, [1, 0, 3]);
        assert_eq!(lzx.decompress(&bad, &mut out), Err(Corrupt));
        assert_eq!(
            lzx.decompress(&stream[..stream.len() - 8], &mut out),
            Err(Corrupt)
        );
    }

    /// Lengths that make a complete code over `n` symbols, as short as
    /// possible: the first `2^(k+1) - n` symbols get `k` bits.
    fn complete_lens(n: usize) -> Vec<u8> {
        let k = (usize::BITS - 1 - n.leading_zeros()) as u8; // floor(log2 n)
        if n.is_power_of_two() {
            return vec![k; n];
        }
        let short = (1usize << (k + 1)) - n;
        (0..n).map(|i| if i < short { k } else { k + 1 }).collect()
    }

    /// Write the precode and the deltas that turn `old` into `new`.
    fn write_lens(writer: &mut BitWriter, old: &[u8], new: &[u8]) {
        let pre = complete_lens(PRECODE_NUM_SYMBOLS);
        let codes = codewords(&pre);
        for len in &pre {
            writer.bits(u32::from(*len), PRECODE_ELEMENT_SIZE);
        }
        for (old, new) in old.iter().zip(new) {
            let presym = (i32::from(*old) - i32::from(*new)).rem_euclid(17) as usize;
            writer.bits(codes[presym].0, codes[presym].1);
        }
    }

    enum Op {
        Literal(u8),
        /// Length, offset slot, extra bits, aligned symbol.
        Match(usize, usize, u32, Option<u32>),
    }

    /// One verbatim or aligned block with fixed codes, then `ops`.
    fn compressed_stream(aligned: bool, size: usize, ops: &[Op]) -> Vec<u8> {
        let num_syms = num_main_syms(15);
        let main = complete_lens(num_syms);
        let lens = complete_lens(LENCODE_NUM_SYMBOLS);
        let aligned_lens = [3u8; ALIGNEDCODE_NUM_SYMBOLS];
        let mut writer = BitWriter::default();
        writer.bits(
            if aligned {
                BLOCKTYPE_ALIGNED
            } else {
                BLOCKTYPE_VERBATIM
            },
            3,
        );
        writer.bits(0, 1);
        writer.bits(size as u32, 16);
        if aligned {
            for len in aligned_lens {
                writer.bits(u32::from(len), ALIGNEDCODE_ELEMENT_SIZE);
            }
        }
        write_lens(&mut writer, &[0; NUM_CHARS], &main[..NUM_CHARS]);
        write_lens(
            &mut writer,
            &vec![0; num_syms - NUM_CHARS],
            &main[NUM_CHARS..],
        );
        write_lens(&mut writer, &[0; LENCODE_NUM_SYMBOLS], &lens);
        let main_codes = codewords(&main);
        let len_codes = codewords(&lens);
        for op in ops {
            match *op {
                Op::Literal(byte) => {
                    let (code, len) = main_codes[usize::from(byte)];
                    writer.bits(code, len);
                }
                Op::Match(length, slot, extra, aligned_sym) => {
                    let short = (length - MIN_MATCH_LEN).min(NUM_PRIMARY_LENS as usize);
                    let sym = NUM_CHARS + slot * NUM_LEN_HEADERS as usize + short;
                    writer.bits(main_codes[sym].0, main_codes[sym].1);
                    if short == NUM_PRIMARY_LENS as usize {
                        let (code, len) =
                            len_codes[length - MIN_MATCH_LEN - NUM_PRIMARY_LENS as usize];
                        writer.bits(code, len);
                    }
                    if slot >= NUM_RECENT_OFFSETS {
                        let bits = u32::from(EXTRA_OFFSET_BITS[slot]);
                        match aligned_sym {
                            Some(symbol) => {
                                writer.bits(extra, bits - NUM_ALIGNED_OFFSET_BITS);
                                writer.bits(symbol, 3);
                            }
                            None => writer.bits(extra, bits),
                        }
                    }
                }
            }
        }
        writer.finish()
    }

    #[test]
    fn verbatim_blocks_decode_literals_matches_and_repeat_offsets() {
        use Op::*;
        // "abc", a match at offset 3, "xy", the repeat offset 3 again, and
        // a long match.
        let ops = [
            Literal(b'a'),
            Literal(b'b'),
            Literal(b'c'),
            // Offset 3 is slot 4 (base 2) with one extra bit of 1.
            Match(6, 4, 1, None),
            Literal(b'x'),
            Literal(b'y'),
            Match(2, 0, 0, None),
            // Offset 11 (whole buffer so far), length 20 through the
            // length code: slot 7 has base 10 and two extra bits.
            Match(20, 7, 1, None),
        ];
        let expected = {
            let copy = |v: &mut Vec<u8>, offset: usize, length: usize| {
                for _ in 0..length {
                    v.push(v[v.len() - offset]);
                }
            };
            let mut v = b"abc".to_vec();
            copy(&mut v, 3, 6);
            v.extend(b"xy");
            copy(&mut v, 3, 2);
            copy(&mut v, 11, 20);
            v
        };
        assert_eq!(&expected[..13], b"abcabcabcxycx");
        let stream = compressed_stream(false, expected.len(), &ops);
        let mut lzx = Lzx::new(15).expect("decompressor");
        let mut out = vec![0u8; expected.len()];
        lzx.decompress(&stream, &mut out).expect("decompress");
        assert_eq!(out, expected);

        // A match reaching before the start of the chunk is refused.
        let bad = compressed_stream(false, 8, &[Literal(b'a'), Match(7, 4, 1, None)]);
        let mut out = vec![0u8; 8];
        assert_eq!(lzx.decompress(&bad, &mut out), Err(Corrupt));
    }

    #[test]
    fn aligned_blocks_take_the_low_offset_bits_from_the_aligned_code() {
        use Op::*;
        // 30 literals then a match at offset 26: slot 9 (base 22) has three
        // extra bits, all from the aligned code: 4 = 0b100.
        let mut ops: Vec<Op> = (0..30u8).map(|i| Literal(b'A' + i % 26)).collect();
        ops.push(Match(5, 9, 0, Some(4)));
        let mut expected: Vec<u8> = (0..30u8).map(|i| b'A' + i % 26).collect();
        for _ in 0..5 {
            expected.push(expected[expected.len() - 26]);
        }
        let stream = compressed_stream(true, expected.len(), &ops);
        let mut lzx = Lzx::new(15).expect("decompressor");
        let mut out = vec![0u8; expected.len()];
        lzx.decompress(&stream, &mut out).expect("decompress");
        assert_eq!(out, expected);
    }

    #[test]
    fn malformed_headers_are_refused() {
        let mut lzx = Lzx::new(15).expect("decompressor");
        let mut out = vec![0u8; 16];
        // Block type 0 does not exist.
        let mut writer = BitWriter::default();
        writer.bits(0, 3);
        writer.bits(1, 1);
        assert_eq!(lzx.decompress(&writer.finish(), &mut out), Err(Corrupt));
        // A block larger than the output.
        let stream = uncompressed_stream(&[0u8; 32], [1, 1, 1]);
        assert_eq!(lzx.decompress(&stream, &mut out), Err(Corrupt));
        // Empty input reads as zero bits, so as block type 0.
        assert_eq!(lzx.decompress(&[], &mut out), Err(Corrupt));
        assert!(Lzx::new(14).is_none() && Lzx::new(22).is_none());
    }
}
