//! A Zstandard file is a sequence of frames, including optional skippable
//! metadata. Only the end of the underlying reader ends the image.
use std::io::{self, BufRead, Read};

use ruzstd::decoding::{
    errors::{FrameDecoderError, ReadFrameHeaderError},
    BlockDecodingStrategy, FrameDecoder,
};

pub(super) struct Frames<R> {
    input: R,
    frame: FrameDecoder,
    active: bool,
    emitted: u64,
}

impl<R: BufRead> Frames<R> {
    pub(super) fn new(input: R) -> Self {
        Self {
            input,
            frame: FrameDecoder::new(),
            active: false,
            emitted: 0,
        }
    }
}

fn invalid(reason: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid Zstandard image: {reason}"),
    )
}

impl<R: BufRead> Read for Frames<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.active {
                if self.input.fill_buf()?.is_empty() {
                    return Ok(0);
                }
                match self.frame.init(&mut self.input) {
                    Ok(()) => {}
                    Err(FrameDecoderError::ReadFrameHeaderError(
                        ReadFrameHeaderError::SkipFrame { length, .. },
                    )) => {
                        let mut data = (&mut self.input).take(u64::from(length));
                        if io::copy(&mut data, &mut io::sink())? != u64::from(length) {
                            return Err(invalid("short metadata frame"));
                        }
                        continue;
                    }
                    Err(error) => return Err(invalid(error)),
                }
                self.active = true;
                self.emitted = 0;
            }
            if self.frame.can_collect() > 0 {
                let n = self.frame.read(out)?;
                self.emitted += n as u64;
                return Ok(n);
            }
            if self.frame.is_finished() {
                if self.frame.content_size() != 0 && self.frame.content_size() != self.emitted {
                    return Err(invalid("frame size mismatch"));
                }
                if let Some(expected) = self.frame.get_checksum_from_data() {
                    if Some(expected) != self.frame.get_calculated_checksum() {
                        return Err(invalid("frame checksum mismatch"));
                    }
                }
                self.active = false;
            } else {
                self.frame
                    .decode_blocks(&mut self.input, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(invalid)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(byte: u8) -> Vec<u8> {
        let mut bytes = vec![0x28, 0xb5, 0x2f, 0xfd, 0x60, 0, 1, 1, 0x10, 0];
        bytes.extend([byte; 512]);
        bytes
    }

    fn decode(bytes: &[u8]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Frames::new(bytes).read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn concatenated_frames_and_metadata_are_one_image() {
        let mut input = frame(1);
        input.extend([0x50, 0x2a, 0x4d, 0x18, 2, 0, 0, 0, 5, 6]);
        input.extend(frame(2));
        assert_eq!(
            decode(&input).expect("two frames"),
            [[1; 512], [2; 512]].concat()
        );
        input.pop();
        assert!(decode(&input).is_err());
    }

    #[test]
    fn checksums_are_independent_across_frames() {
        // libzstd with the frame checksum flag enabled.
        let hello = [
            0x28, 0xb5, 0x2f, 0xfd, 0x24, 5, 0x29, 0, 0, b'h', b'e', b'l', b'l', b'o', 0xa3, 0x6d,
            0x9f, 0x88,
        ];
        let mut bytes = [hello, hello].concat();
        assert_eq!(decode(&bytes).expect("valid checksums"), b"hellohello");
        *bytes.last_mut().expect("checksum") ^= 1;
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn bad_checksums_sizes_and_trailing_data_fail() {
        let mut bad = frame(3);
        bad[4] |= 4;
        bad.extend([0; 4]);
        assert!(decode(&bad).is_err());
        let mut wrong = frame(4);
        wrong[5] = 1;
        assert!(decode(&wrong).is_err());
        let mut trailer = frame(5);
        trailer.push(0);
        assert!(decode(&trailer).is_err());
    }
}
