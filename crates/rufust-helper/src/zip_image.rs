//! ZIP metadata and output checks shared by the native Windows decoder and
//! the unprivileged Linux bsdtar process. Inspect only the bound descriptor.
use crate::HelperError;
use rufust_helper_protocol::SourceSpec;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

fn invalid(message: &str) -> HelperError {
    HelperError::Operation(message.into())
}

pub(crate) struct Entry {
    pub size: u64,
    crc: u32,
    #[cfg(windows)]
    compressed: u64,
    #[cfg(windows)]
    method: u16,
}

pub(crate) fn check_source(
    file: &File,
    source: &SourceSpec,
    capacity: u64,
) -> Result<Option<Entry>, HelperError> {
    if source.kind != rufust_core::plan::ImageSourceKind::CompressedRaw
        || rufust_image::Compression::for_path(&source.path) != Some(rufust_image::Compression::Zip)
    {
        return Ok(None);
    }
    let entry = inspect(&mut file.try_clone()?)?;
    if entry.size > capacity
        || source
            .decompressed_size_bytes
            .is_some_and(|size| size != entry.size)
    {
        return Err(invalid(
            "ZIP image exceeds capacity or differs from its declared size",
        ));
    }
    Ok(Some(entry))
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]))
}

/// The single file inside a zip archive, decompressed. Archives holding
/// several files are refused rather than concatenated.
fn inspect(file: &mut File) -> Result<Entry, HelperError> {
    let length = file.metadata()?.len();
    // The end-of-central-directory record sits in the last 64 KiB + 22 bytes.
    let tail_length = length.min(65_557);
    let mut tail = vec![0u8; tail_length as usize];
    file.seek(SeekFrom::Start(length - tail_length))?;
    file.read_exact(&mut tail)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|at| {
            tail[*at..*at + 4] == [0x50, 0x4B, 0x05, 0x06]
                && *at + 22 + usize::from(u16_at(&tail, *at + 20)) == tail.len()
        })
        .ok_or_else(|| HelperError::Operation("not a zip archive".into()))?;
    if u32_at(&tail, eocd + 4) != 0 || u16_at(&tail, eocd + 8) != u16_at(&tail, eocd + 10) {
        return Err(invalid("multi-disk ZIP is unsupported"));
    }
    let mut entries = u64::from(u16_at(&tail, eocd + 10));
    let mut directory = u64::from(u32_at(&tail, eocd + 16));
    // Zip64: the locator just before the record points to the real one.
    if (entries == 0xFFFF || directory == 0xFFFF_FFFF) && eocd >= 20 {
        let locator = eocd - 20;
        if tail[locator..locator + 4] == [0x50, 0x4B, 0x06, 0x07] {
            let mut record = [0u8; 56];
            file.seek(SeekFrom::Start(u64_at(&tail, locator + 8)))?;
            file.read_exact(&mut record)?;
            if record[..4] != [0x50, 0x4B, 0x06, 0x06] {
                return Err(HelperError::Operation("damaged zip64 archive".into()));
            }
            entries = u64_at(&record, 32);
            directory = u64_at(&record, 48);
        }
    }
    if entries > 4096 {
        return Err(HelperError::Operation(
            "zip archive has too many entries".into(),
        ));
    }
    file.seek(SeekFrom::Start(directory))?;
    let mut found = None;
    for _ in 0..entries {
        let mut header = [0u8; 46];
        file.read_exact(&mut header)?;
        if header[..4] != [0x50, 0x4B, 0x01, 0x02] {
            return Err(HelperError::Operation("damaged zip directory".into()));
        }
        let method = u16_at(&header, 10);
        let mut compressed = u64::from(u32_at(&header, 20));
        let mut uncompressed = u64::from(u32_at(&header, 24));
        let name_length = usize::from(u16_at(&header, 28));
        let extra_length = usize::from(u16_at(&header, 30));
        let comment_length = i64::from(u16_at(&header, 32));
        let mut offset = u64::from(u32_at(&header, 42));
        let mut name = vec![0u8; name_length];
        file.read_exact(&mut name)?;
        let mut extra = vec![0u8; extra_length];
        file.read_exact(&mut extra)?;
        file.seek(SeekFrom::Current(comment_length))?;
        let mode = (u32_at(&header, 38) >> 16) & 0xf000;
        if name.last() == Some(&b'/') && uncompressed == 0 {
            continue;
        }
        if name.is_empty()
            || name.contains(&0)
            || name.last() == Some(&b'/')
            || !matches!(mode, 0 | 0x8000)
            || u16_at(&header, 8) & 1 != 0
        {
            return Err(invalid("expected a single unencrypted regular ZIP member"));
        }
        // Zip64 extended information replaces saturated fields in order.
        let needs_zip64 = [uncompressed, compressed, offset].contains(&u64::from(u32::MAX));
        let mut saw_zip64 = false;
        let mut at = 0;
        while at + 4 <= extra.len() {
            let id = u16_at(&extra, at);
            let size = usize::from(u16_at(&extra, at + 2));
            let body = extra
                .get(at + 4..at + 4 + size)
                .ok_or_else(|| invalid("damaged ZIP extra field"))?;
            if id == 1 {
                saw_zip64 = true;
                let mut fields = body.chunks_exact(8).map(|c| u64_at(c, 0));
                if uncompressed == 0xFFFF_FFFF {
                    uncompressed = fields.next().ok_or_else(|| invalid("missing ZIP64 size"))?;
                }
                if compressed == 0xFFFF_FFFF {
                    compressed = fields.next().ok_or_else(|| invalid("missing ZIP64 size"))?;
                }
                if offset == 0xFFFF_FFFF {
                    offset = fields
                        .next()
                        .ok_or_else(|| invalid("missing ZIP64 offset"))?;
                }
            }
            at += 4 + size;
        }
        if needs_zip64 && !saw_zip64 {
            return Err(invalid("missing ZIP64 metadata"));
        }
        if found.is_some() {
            return Err(HelperError::Operation(
                "the zip archive holds more than one file; extract the image first".into(),
            ));
        }
        found = Some((
            method,
            compressed,
            uncompressed,
            offset,
            u32_at(&header, 16),
            name,
        ));
    }
    let (method, compressed, size, offset, crc, name) =
        found.ok_or_else(|| HelperError::Operation("the zip archive is empty".into()))?;
    let mut local = [0u8; 30];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut local)?;
    if local[..4] != [0x50, 0x4B, 0x03, 0x04] {
        return Err(HelperError::Operation("damaged zip entry".into()));
    }
    if u16_at(&local, 6) & 1 != 0 {
        return Err(HelperError::Operation(
            "encrypted zip archives are not supported".into(),
        ));
    }
    let mut local_name = vec![0; usize::from(u16_at(&local, 26))];
    file.read_exact(&mut local_name)?;
    if name != local_name || u16_at(&local, 8) != method || !matches!(method, 0 | 8) {
        return Err(invalid("unsupported or inconsistent ZIP member"));
    }
    let start = file.seek(SeekFrom::Current(i64::from(u16_at(&local, 28))))?;
    if start > directory
        || compressed > directory - start
        || (method == 0 && compressed != size)
        || size == 0
    {
        return Err(invalid("invalid ZIP member length"));
    }
    Ok(Entry {
        size,
        crc,
        #[cfg(windows)]
        compressed,
        #[cfg(windows)]
        method,
    })
}

impl Entry {
    pub(crate) fn checked<R: Read>(self, reader: R) -> impl Read {
        Checked {
            reader,
            remaining: self.size,
            expected: self.crc,
            crc: crc32fast::Hasher::new(),
        }
    }
}

struct Checked<R> {
    reader: R,
    remaining: u64,
    expected: u32,
    crc: crc32fast::Hasher,
}

impl<R: Read> Read for Checked<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let count = self.reader.read(out)?;
        self.remaining = self.remaining.checked_sub(count as u64).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP member longer than declared",
            )
        })?;
        self.crc.update(&out[..count]);
        if count == 0 && (self.remaining != 0 || self.crc.clone().finalize() != self.expected) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ZIP member length or CRC mismatch",
            ));
        }
        Ok(count)
    }
}

#[cfg(windows)]
pub(crate) fn decoder(mut file: File) -> Result<Box<dyn Read + Send>, HelperError> {
    let entry = inspect(&mut file)?;
    let data = io::BufReader::new(file.take(entry.compressed));
    if entry.method == 0 {
        return Ok(Box::new(entry.checked(data)));
    }
    Ok(Box::new(entry.checked(Deflated {
        data,
        state: flate2::Decompress::new(false),
        done: false,
    })))
}

// Require a real DEFLATE end marker, even if a truncated stream emitted
// exactly the declared bytes before running out of input.
#[cfg(windows)]
struct Deflated {
    data: io::BufReader<io::Take<File>>,
    state: flate2::Decompress,
    done: bool,
}

#[cfg(windows)]
impl Read for Deflated {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        use io::BufRead;
        while !self.done && !out.is_empty() {
            let input = self.data.fill_buf()?;
            let before = (self.state.total_in(), self.state.total_out());
            let status = self
                .state
                .decompress(input, out, flate2::FlushDecompress::None)?;
            let used = (self.state.total_in() - before.0) as usize;
            let count = (self.state.total_out() - before.1) as usize;
            self.data.consume(used);
            self.done = status == flate2::Status::StreamEnd;
            if self.done && !self.data.fill_buf()?.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "trailing DEFLATE data",
                ));
            }
            if count > 0 || self.done {
                return Ok(count);
            }
            if used == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "incomplete DEFLATE stream",
                ));
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
pub(crate) fn stored_zip(name: &str, body: &[u8], extra_file: bool) -> Vec<u8> {
    let mut zip = Vec::new();
    let mut central = Vec::new();
    let mut files = vec![(name, body)];
    if extra_file {
        files.push(("second.img", body));
    }
    for (name, body) in &files {
        let offset = zip.len() as u32;
        zip.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04, 20, 0, 0, 0, 0, 0]);
        zip.extend_from_slice(&[0; 4]);
        zip.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(body.len() as u32).to_le_bytes());
        zip.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip.extend_from_slice(&[0, 0]);
        zip.extend_from_slice(name.as_bytes());
        zip.extend_from_slice(body);
        central.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02, 20, 0, 20, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&[0; 4]);
        central.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let directory = zip.len() as u32;
    zip.extend_from_slice(&central);
    zip.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06, 0, 0, 0, 0]);
    zip.extend_from_slice(&(files.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(files.len() as u16).to_le_bytes());
    zip.extend_from_slice(&(central.len() as u32).to_le_bytes());
    zip.extend_from_slice(&directory.to_le_bytes());
    zip.extend_from_slice(&[0, 0]);
    zip
}
