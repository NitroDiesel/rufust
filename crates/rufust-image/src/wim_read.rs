//! Read-only access to the files inside a WIM image, such as the Windows
//! Setup image of `sources/boot.wim`. Upstream Rufus extracts them with
//! wimlib (`wimlib_extract_paths`); this is a pure-Rust reader for the part
//! of the format that Microsoft's own WIMs use:
//!
//! * the 208-byte header, the uncompressed blob table, and one image's
//!   metadata resource (security data, then the directory tree);
//! * resources stored raw, or in chunks compressed with LZX or XPRESS
//!   (Huffman). Solid (LZMS/ESD), pipable, and split WIMs are refused.
//!
//! The input is untrusted: every size, offset, and count is checked against
//! the data before anything is allocated or read, decompression is bounded
//! by the expected size, and every resource read is checked against the
//! SHA-1 that the blob table records for it. Reads are positional and
//! chunk-sized, so a WIM inside an ISO is never loaded whole.
//!
//! Formats follow wimlib 1.14.4 as bundled with upstream Rufus
//! (`src/wimlib/header.c`, `blob_table.c`, `resource.c`,
//! `metadata_resource.c`, `security.c`, and `dentry.c`).

use std::collections::HashMap;
use std::fs::File;
use std::io;

use sha1::{Digest, Sha1};

use crate::isofs::{self, IsoEntry};
use crate::lzx::{self, Lzx};
use crate::xpress::{self, Xpress};

pub const HEADER_BYTES: usize = 208;
const MAGIC: &[u8; 8] = b"MSWIM\0\0\0";
const PIPABLE_MAGIC: &[u8; 8] = b"WLPWM\0\0\0";
/// `WIM_VERSION_DEFAULT`.
const VERSION_DEFAULT: u32 = 0x10d00;
/// `WIM_VERSION_SOLID`, used by ESD and LZMS WIMs.
const VERSION_SOLID: u32 = 0xe00;

const HDR_FLAG_COMPRESSION: u32 = 0x0000_0002;
const HDR_FLAG_COMPRESS_XPRESS: u32 = 0x0002_0000;
const HDR_FLAG_COMPRESS_LZX: u32 = 0x0004_0000;
const HDR_FLAG_COMPRESS_LZMS: u32 = 0x0008_0000;
const HDR_FLAG_COMPRESS_XPRESS_2: u32 = 0x0020_0000;

const RES_FLAG_METADATA: u8 = 0x02;
const RES_FLAG_COMPRESSED: u8 = 0x04;
const RES_FLAG_SOLID: u8 = 0x10;

const BLOB_ENTRY_BYTES: usize = 50;
const MIB: u64 = 1024 * 1024;
/// Real blob tables are a few megabytes.
const MAX_BLOB_TABLE_BYTES: u64 = 64 * MIB;
/// Boot images have metadata of a few megabytes; install images tens.
const MAX_METADATA_BYTES: u64 = 256 * MIB;
const MAX_IMAGES: u32 = 65535;

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;
/// `struct wim_dentry_on_disk`.
const DENTRY_BYTES: usize = 102;
/// `struct wim_extra_stream_entry_on_disk`.
const EXTRA_STREAM_BYTES: usize = 38;
const ZERO_HASH: [u8; 20] = [0; 20];

/// Positional reads from a WIM file.
pub trait ReadAt {
    /// Fill `buf` from `offset`; reading past the end is an error.
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

impl ReadAt for [u8] {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| eof())?;
        let end = start.checked_add(buf.len()).ok_or_else(eof)?;
        buf.copy_from_slice(self.get(start..end).ok_or_else(eof)?);
        Ok(())
    }
}

impl ReadAt for Vec<u8> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.as_mut_slice().read_exact_at(offset, buf)
    }
}

/// A WIM stored in an ISO, read through the extents of its listing entry.
pub struct IsoFile<'a> {
    pub file: &'a mut File,
    pub entry: &'a IsoEntry,
}

impl ReadAt for IsoFile<'_> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let bytes = isofs::read_range(self.file, self.entry, offset, buf.len())?;
        if bytes.len() != buf.len() {
            return Err(eof());
        }
        buf.copy_from_slice(&bytes);
        Ok(())
    }
}

fn eof() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the WIM")
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn unsupported(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message.into())
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

/// `struct wim_reshdr`: where a resource is stored and how.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ResHdr {
    size_in_wim: u64,
    flags: u8,
    offset: u64,
    original_size: u64,
}

impl ResHdr {
    fn parse(bytes: &[u8]) -> Self {
        let mut size = [0u8; 8];
        size[..7].copy_from_slice(&bytes[..7]);
        Self {
            size_in_wim: u64::from_le_bytes(size),
            flags: bytes[7],
            offset: u64_at(bytes, 8),
            original_size: u64_at(bytes, 16),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Xpress,
    Lzx,
}

#[derive(Clone, Copy, Debug)]
struct Blob {
    res: ResHdr,
    hash: [u8; 20],
}

/// An open WIM: its header and blob table.
pub struct Wim<R: ReadAt> {
    source: R,
    size: u64,
    compression: Compression,
    chunk_size: u32,
    image_count: u32,
    /// One per image, in blob table order, as wimlib assigns them.
    metadata: Vec<Blob>,
    blobs: HashMap<[u8; 20], Blob>,
}

impl<R: ReadAt> Wim<R> {
    /// Read and check the header and the blob table of a `size`-byte WIM.
    pub fn open(mut source: R, size: u64) -> io::Result<Self> {
        let mut header = [0u8; HEADER_BYTES];
        source.read_exact_at(0, &mut header)?;
        let magic = &header[..8];
        if magic == PIPABLE_MAGIC {
            return Err(unsupported("pipable WIMs are not supported"));
        }
        if magic != MAGIC || u32_at(&header, 8) as usize != HEADER_BYTES {
            return Err(invalid("not a WIM file"));
        }
        match u32_at(&header, 12) {
            VERSION_DEFAULT => {}
            VERSION_SOLID => {
                return Err(unsupported(
                    "it uses solid (LZMS/ESD) compression, which Rufust cannot read",
                ))
            }
            other => return Err(unsupported(format!("unknown WIM version {other:#x}"))),
        }
        let flags = u32_at(&header, 16);
        let compression = if flags & HDR_FLAG_COMPRESSION == 0 {
            Compression::None
        } else if flags & HDR_FLAG_COMPRESS_LZX != 0 {
            Compression::Lzx
        } else if flags & (HDR_FLAG_COMPRESS_XPRESS | HDR_FLAG_COMPRESS_XPRESS_2) != 0 {
            Compression::Xpress
        } else if flags & HDR_FLAG_COMPRESS_LZMS != 0 {
            return Err(unsupported(
                "it uses LZMS compression, which Rufust cannot read",
            ));
        } else {
            return Err(invalid("the WIM compression type is unknown"));
        };
        let chunk_size = u32_at(&header, 20);
        let chunk_ok = chunk_size.is_power_of_two()
            && match compression {
                Compression::None => true,
                Compression::Xpress => (4096..=xpress::MAX_CHUNK_SIZE as u32).contains(&chunk_size),
                Compression::Lzx => {
                    (1 << lzx::MIN_WINDOW_ORDER..=1 << lzx::MAX_WINDOW_ORDER).contains(&chunk_size)
                }
            };
        if compression != Compression::None && !chunk_ok {
            return Err(invalid(format!("invalid WIM chunk size {chunk_size}")));
        }
        if u16_at(&header, 40) != 1 || u16_at(&header, 42) != 1 {
            return Err(unsupported("split WIMs are not supported"));
        }
        let image_count = u32_at(&header, 44);
        if image_count > MAX_IMAGES {
            return Err(invalid("the WIM has an implausible image count"));
        }

        let table = ResHdr::parse(&header[48..72]);
        if table.flags & RES_FLAG_COMPRESSED != 0 {
            return Err(unsupported("compressed blob tables are not supported"));
        }
        if table.size_in_wim != table.original_size
            || table.size_in_wim % BLOB_ENTRY_BYTES as u64 != 0
            || table.size_in_wim > MAX_BLOB_TABLE_BYTES
        {
            return Err(invalid("the WIM blob table has an implausible size"));
        }
        if table
            .offset
            .checked_add(table.size_in_wim)
            .is_none_or(|end| end > size)
        {
            return Err(invalid("the WIM blob table lies outside the file"));
        }
        let mut bytes = vec![0u8; table.size_in_wim as usize];
        source.read_exact_at(table.offset, &mut bytes)?;
        let mut metadata = Vec::new();
        let mut blobs = HashMap::new();
        for entry in bytes.chunks_exact(BLOB_ENTRY_BYTES) {
            let mut res = ResHdr::parse(&entry[..24]);
            // A non-solid WIM ignores the flag, as wimlib does.
            res.flags &= !RES_FLAG_SOLID;
            let blob = Blob {
                res,
                hash: entry[30..50].try_into().expect("20 bytes"),
            };
            if res.flags & RES_FLAG_METADATA != 0 {
                if metadata.len() < image_count as usize {
                    metadata.push(blob);
                }
            } else if blob.hash != ZERO_HASH && res.original_size != 0 {
                blobs.entry(blob.hash).or_insert(blob);
            }
        }
        Ok(Self {
            source,
            size,
            compression,
            chunk_size,
            image_count,
            metadata,
            blobs,
        })
    }

    pub fn compression(&self) -> Compression {
        self.compression
    }

    pub fn image_count(&self) -> u32 {
        self.image_count
    }

    /// Decompress, verify, and index the metadata of image `index` (1-based).
    pub fn image(&mut self, index: u32) -> io::Result<Image> {
        let blob = index
            .checked_sub(1)
            .and_then(|at| self.metadata.get(at as usize))
            .copied()
            .ok_or_else(|| invalid(format!("the WIM has no image {index}")))?;
        // wimlib's limit against fuzzed metadata sizes, and ours.
        if blob.res.original_size / 512 > self.size {
            return Err(invalid("the WIM image metadata has an implausible size"));
        }
        let buf = self.read_blob(&blob, MAX_METADATA_BYTES)?;
        Image::parse(buf)
    }

    /// The size of a file's contents, as the blob table records it.
    pub fn file_size(&self, entry: &Dentry) -> io::Result<u64> {
        match entry.data {
            None => Err(invalid(format!("{} is not a regular file", entry.name))),
            Some(ZERO_HASH) => Ok(0),
            Some(hash) => self
                .blobs
                .get(&hash)
                .map(|blob| blob.res.original_size)
                .ok_or_else(|| invalid(format!("the WIM has no data for {}", entry.name))),
        }
    }

    /// Read a file's contents, refusing files over `limit` bytes. The
    /// contents are checked against the SHA-1 the image records.
    pub fn read_file(&mut self, entry: &Dentry, limit: u64) -> io::Result<Vec<u8>> {
        let hash = match entry.data {
            None => return Err(invalid(format!("{} is not a regular file", entry.name))),
            Some(ZERO_HASH) => return Ok(Vec::new()),
            Some(hash) => hash,
        };
        let blob = *self
            .blobs
            .get(&hash)
            .ok_or_else(|| invalid(format!("the WIM has no data for {}", entry.name)))?;
        self.read_blob(&blob, limit)
            .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", entry.name)))
    }

    fn read_blob(&mut self, blob: &Blob, limit: u64) -> io::Result<Vec<u8>> {
        let data = self.read_resource(&blob.res, limit)?;
        let digest: [u8; 20] = Sha1::digest(&data).into();
        if digest != blob.hash {
            return Err(invalid("the data does not match its SHA-1 hash"));
        }
        Ok(data)
    }

    /// `read_compressed_wim_resource` and its uncompressed counterpart.
    fn read_resource(&mut self, res: &ResHdr, limit: u64) -> io::Result<Vec<u8>> {
        if res.original_size > limit {
            return Err(invalid(format!(
                "a WIM resource of {} bytes is larger than allowed",
                res.original_size
            )));
        }
        if res
            .offset
            .checked_add(res.size_in_wim)
            .is_none_or(|end| end > self.size)
            || res.offset < HEADER_BYTES as u64
        {
            return Err(invalid("a WIM resource lies outside the file"));
        }
        let size = res.original_size as usize;
        let mut out = vec![0u8; size];
        if res.flags & RES_FLAG_COMPRESSED == 0 {
            if res.size_in_wim != res.original_size {
                return Err(invalid(
                    "an uncompressed WIM resource has two different sizes",
                ));
            }
            for (at, piece) in out.chunks_mut(MIB as usize).enumerate() {
                self.source
                    .read_exact_at(res.offset + at as u64 * MIB, piece)?;
            }
            return Ok(out);
        }
        if size == 0 {
            return Err(invalid("a compressed WIM resource is empty"));
        }
        enum Decoder {
            Lzx(Box<Lzx>),
            Xpress(Box<Xpress>),
        }
        let chunk = self.chunk_size as usize;
        let mut decoder = match self.compression {
            Compression::None => {
                return Err(invalid("a compressed resource in an uncompressed WIM"))
            }
            Compression::Lzx => Decoder::Lzx(Box::new(
                lzx::window_order(chunk)
                    .and_then(Lzx::new)
                    .ok_or_else(|| invalid("invalid LZX chunk size"))?,
            )),
            Compression::Xpress => Decoder::Xpress(Box::default()),
        };
        // The chunk table: the start of every chunk but the first, relative
        // to the end of the table; 8-byte entries past 4 GiB.
        let chunks = size.div_ceil(chunk);
        let entry_bytes = if res.original_size > u64::from(u32::MAX) {
            8
        } else {
            4
        };
        let table_bytes = (chunks - 1) as u64 * entry_bytes;
        if table_bytes > res.size_in_wim {
            return Err(invalid("a WIM chunk table is larger than its resource"));
        }
        let mut table = vec![0u8; table_bytes as usize];
        self.source.read_exact_at(res.offset, &mut table)?;
        let mut starts = Vec::with_capacity(chunks + 1);
        starts.push(0u64);
        starts.extend(table.chunks_exact(entry_bytes as usize).map(|entry| {
            if entry_bytes == 8 {
                u64_at(entry, 0)
            } else {
                u64::from(u32_at(entry, 0))
            }
        }));
        let data_bytes = res.size_in_wim - table_bytes;
        starts.push(data_bytes);
        let base = res.offset + table_bytes;
        let mut compressed = vec![0u8; chunk];
        for (index, piece) in out.chunks_mut(chunk).enumerate() {
            let (start, end) = (starts[index], starts[index + 1]);
            if end < start || end > data_bytes {
                return Err(invalid("a WIM chunk table is out of order"));
            }
            let stored = (end - start) as usize;
            if stored == 0 || stored > piece.len() {
                return Err(invalid("a WIM chunk has an invalid size"));
            }
            if stored == piece.len() {
                self.source.read_exact_at(base + start, piece)?;
                continue;
            }
            let input = &mut compressed[..stored];
            self.source.read_exact_at(base + start, input)?;
            let result = match &mut decoder {
                Decoder::Lzx(lzx) => lzx.decompress(input, piece),
                Decoder::Xpress(xpress) => xpress.decompress(input, piece),
            };
            result.map_err(|_| invalid("a WIM chunk could not be decompressed"))?;
        }
        Ok(out)
    }
}

/// One directory entry of an image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dentry {
    pub name: String,
    pub attributes: u32,
    subdir_offset: u64,
    /// The SHA-1 of the unnamed data stream (zero for an empty file), or
    /// `None` for directories, reparse points, and encrypted files.
    data: Option<[u8; 20]>,
}

impl Dentry {
    pub fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTRIBUTE_DIRECTORY != 0
    }

    pub fn is_file(&self) -> bool {
        self.data.is_some()
    }
}

/// The verified, decompressed metadata of one image.
pub struct Image {
    buf: Vec<u8>,
    root: Dentry,
}

impl Image {
    fn parse(buf: Vec<u8>) -> io::Result<Self> {
        // `read_wim_security_data`: the directory tree follows the
        // security data, whose length is rounded up to 8 (0 meaning 8).
        if buf.len() < 8 {
            return Err(invalid("the WIM image metadata is truncated"));
        }
        let mut security = u64::from(u32_at(&buf, 0)).next_multiple_of(8);
        if security == 0 {
            security = 8;
        }
        let entries = u64::from(u32_at(&buf, 4));
        if security > buf.len() as u64 || 8 + entries * 8 > security {
            return Err(invalid("the WIM security data is invalid"));
        }
        let mut offset = security;
        let root = read_dentry(&buf, &mut offset)?
            .ok_or_else(|| invalid("the WIM image has no root directory"))?;
        if !root.is_dir() {
            return Err(invalid("the root of the WIM image is not a directory"));
        }
        Ok(Self { buf, root })
    }

    pub fn root(&self) -> &Dentry {
        &self.root
    }

    /// The entries of a directory, skipping what wimlib skips: unnamed
    /// entries, `.` and `..`, names with NUL, and exact duplicates.
    pub fn children(&self, dir: &Dentry) -> io::Result<Vec<Dentry>> {
        let mut children: Vec<Dentry> = Vec::new();
        let mut names = std::collections::HashSet::new();
        if !dir.is_dir() || dir.subdir_offset == 0 {
            return Ok(children);
        }
        let mut offset = dir.subdir_offset;
        // Each entry moves `offset` forward by at least 8 bytes, so this
        // ends within the buffer.
        while let Some(child) = read_dentry(&self.buf, &mut offset)? {
            if child.name.is_empty()
                || child.name == "."
                || child.name == ".."
                || child.name.contains('\0')
                || !names.insert(child.name.clone())
            {
                continue;
            }
            children.push(child);
        }
        Ok(children)
    }

    /// Look up a `/` or `\` separated path from the root without regard to
    /// case, as wimlib does on Windows.
    pub fn lookup(&self, path: &str) -> io::Result<Option<Dentry>> {
        let mut current = self.root.clone();
        for name in path.split(['/', '\\']).filter(|name| !name.is_empty()) {
            let wanted = name.to_lowercase();
            match self
                .children(&current)?
                .into_iter()
                .find(|child| child.name.to_lowercase() == wanted)
            {
                Some(child) => current = child,
                None => return Ok(None),
            }
        }
        Ok(Some(current))
    }
}

/// `read_dentry`: the entry at `*offset` with its extra stream entries,
/// moving `*offset` past them; `None` at the end of a directory.
fn read_dentry(buf: &[u8], offset: &mut u64) -> io::Result<Option<Dentry>> {
    let corrupt = || invalid("a WIM directory entry is invalid");
    let start = usize::try_from(*offset).map_err(|_| corrupt())?;
    if start.checked_add(8).is_none_or(|end| end > buf.len()) {
        return Err(corrupt());
    }
    let length = u64_at(buf, start)
        .checked_next_multiple_of(8)
        .ok_or_else(corrupt)?;
    if length <= 8 {
        return Ok(None);
    }
    let length = usize::try_from(length).map_err(|_| corrupt())?;
    if length < DENTRY_BYTES || start.checked_add(length).is_none_or(|end| end > buf.len()) {
        return Err(corrupt());
    }
    let entry = &buf[start..start + length];
    let attributes = u32_at(entry, 8);
    let subdir_offset = u64_at(entry, 16);
    let main_hash: [u8; 20] = entry[64..84].try_into().expect("20 bytes");
    let extra_streams = u16_at(entry, 96);
    let short_name_bytes = usize::from(u16_at(entry, 98));
    let name_bytes = usize::from(u16_at(entry, 100));
    if short_name_bytes % 2 != 0 || name_bytes % 2 != 0 {
        return Err(corrupt());
    }
    let mut needed = DENTRY_BYTES;
    if name_bytes != 0 {
        needed += name_bytes + 2;
    }
    if short_name_bytes != 0 {
        needed += short_name_bytes + 2;
    }
    if length < needed {
        return Err(corrupt());
    }
    let units: Vec<u16> = entry[DENTRY_BYTES..DENTRY_BYTES + name_bytes]
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let name = String::from_utf16_lossy(&units);

    // `setup_inode_streams` and `assign_stream_types_unencrypted`.
    let mut at = start + length;
    let mut unnamed = Vec::new();
    for _ in 0..extra_streams {
        if buf.len() - at < EXTRA_STREAM_BYTES {
            return Err(corrupt());
        }
        let stream_length = u64_at(buf, at)
            .checked_next_multiple_of(8)
            .and_then(|length| usize::try_from(length).ok())
            .ok_or_else(corrupt)?;
        if stream_length < EXTRA_STREAM_BYTES || stream_length > buf.len() - at {
            return Err(corrupt());
        }
        let stream_name_bytes = usize::from(u16_at(buf, at + 36));
        if stream_name_bytes % 2 != 0 || EXTRA_STREAM_BYTES + stream_name_bytes > stream_length {
            return Err(corrupt());
        }
        if stream_name_bytes == 0 {
            unnamed.push(<[u8; 20]>::try_from(&buf[at + 16..at + 36]).expect("20 bytes"));
        }
        at += stream_length;
    }
    *offset = at as u64;
    let special =
        FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_ENCRYPTED;
    // The main hash when it is set, else the first unnamed extra stream.
    let data = (attributes & special == 0).then(|| {
        if main_hash != ZERO_HASH {
            main_hash
        } else {
            unnamed.first().copied().unwrap_or(ZERO_HASH)
        }
    });
    Ok(Some(Dentry {
        name,
        attributes,
        subdir_offset,
        data,
    }))
}

/// Small WIMs built by wimlib from synthetic files, and those files. See
/// `testdata/wim/README.md` for how they were made.
#[cfg(any(test, feature = "fixtures"))]
#[doc(hidden)]
pub mod fixture {
    /// Two images (Windows PE, then Setup) with LZX and 32 KiB chunks.
    pub const BOOT_LZX: &[u8] = include_bytes!("../testdata/wim/boot-lzx.wim");
    /// The same two images with XPRESS.
    pub const BOOT_XPRESS: &[u8] = include_bytes!("../testdata/wim/boot-xpress.wim");
    /// One Setup image without `bootmgr_EX.efi`, LZX with 64 KiB chunks.
    pub const BOOT_SINGLE: &[u8] = include_bytes!("../testdata/wim/boot-single.wim");

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    fn rng(seed: u64) -> XorShift {
        XorShift(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }

    /// Compressible bytes resembling x86 code, with many `E8` calls so
    /// the LZX call translation is exercised.
    pub fn code(seed: u64, len: usize) -> Vec<u8> {
        let mut rng = rng(seed);
        let mut out = Vec::with_capacity(len + 32);
        while out.len() < len {
            let r = rng.next();
            match r % 8 {
                0..=2 => {
                    out.push(0xe8);
                    out.extend(((((r >> 8) % 4096) as i32) - 2048).to_le_bytes());
                }
                3 => out.extend(b"\x48\x89\x5c\x24\x08"),
                4 => out.extend(b"\x48\x83\xec\x28"),
                5 => out.extend(b"Windows Boot Manager\0"),
                6 => out.extend([0u8; 8]),
                _ => out.push((r >> 16) as u8),
            }
        }
        out.truncate(len);
        out
    }

    /// Incompressible bytes.
    pub fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut rng = rng(seed);
        (0..len).map(|_| (rng.next() >> 24) as u8).collect()
    }

    /// The files of the Windows PE image (image 1 of the two-image WIMs).
    pub fn pe_files() -> Vec<(&'static str, Vec<u8>)> {
        vec![("Windows/Boot/EFI/bootmgfw.efi", code(1, 9000))]
    }

    /// The files of the Setup image; `bootmgr` adds `bootmgr_EX.efi`.
    pub fn setup_files(bootmgr: bool) -> Vec<(&'static str, Vec<u8>)> {
        let mut files = vec![
            ("Windows/Boot/EFI/bootmgfw.efi", code(1, 9000)),
            ("Windows/Boot/EFI_EX/bootmgfw_EX.efi", code(2, 70_000)),
            ("Windows/Boot/EFI_EX/en-US/bootmgfw.efi.mui", code(4, 1500)),
            ("Windows/Boot/Fonts_EX/segmono_boot_EX.ttf", code(5, 4000)),
            ("Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf", noise(6, 6000)),
            ("Windows/System32/empty.txt", Vec::new()),
        ];
        if bootmgr {
            files.push(("Windows/Boot/EFI_EX/bootmgr_EX.efi", code(3, 33_000)));
        }
        files
    }

    /// Write the source trees for `testdata/wim/README.md`:
    /// `RUFUST_WIM_FIXTURE_DIR=... cargo test -p rufust-image -- --ignored write_wim_fixture_trees`
    #[test]
    #[ignore = "regenerates the source trees of the committed WIM fixtures"]
    fn write_wim_fixture_trees() {
        let root = std::path::PathBuf::from(
            std::env::var("RUFUST_WIM_FIXTURE_DIR").expect("RUFUST_WIM_FIXTURE_DIR"),
        );
        for (tree, files) in [
            ("pe", pe_files()),
            ("setup", setup_files(true)),
            ("single", setup_files(false)),
        ] {
            for (path, bytes) in files {
                let path = root.join(tree).join(path);
                std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
                std::fs::write(path, bytes).expect("file");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(bytes: &[u8]) -> io::Result<Wim<Vec<u8>>> {
        Wim::open(bytes.to_vec(), bytes.len() as u64)
    }

    fn check_image(wim: &mut Wim<Vec<u8>>, index: u32, files: &[(&str, Vec<u8>)]) {
        let image = wim.image(index).expect("image metadata");
        for (path, bytes) in files {
            let entry = image
                .lookup(path)
                .expect("lookup")
                .unwrap_or_else(|| panic!("{path} is in image {index}"));
            assert!(entry.is_file() && !entry.is_dir(), "{path}");
            assert_eq!(wim.file_size(&entry).expect("size"), bytes.len() as u64);
            assert_eq!(
                &wim.read_file(&entry, 1 << 20).expect("read"),
                bytes,
                "{path}"
            );
        }
    }

    #[test]
    fn reads_every_file_of_lzx_and_xpress_wims() {
        for (bytes, compression) in [
            (fixture::BOOT_LZX, Compression::Lzx),
            (fixture::BOOT_XPRESS, Compression::Xpress),
        ] {
            let mut wim = open(bytes).expect("open");
            assert_eq!(wim.compression(), compression);
            assert_eq!(wim.image_count(), 2);
            check_image(&mut wim, 1, &fixture::pe_files());
            check_image(&mut wim, 2, &fixture::setup_files(true));
            assert!(wim.image(3).is_err());
            assert!(wim.image(0).is_err());
        }
        // 64 KiB LZX chunks use the larger window and block sizes.
        let mut wim = open(fixture::BOOT_SINGLE).expect("open");
        assert_eq!(wim.image_count(), 1);
        check_image(&mut wim, 1, &fixture::setup_files(false));
    }

    #[test]
    fn walks_directories_without_regard_to_case() {
        let mut wim = open(fixture::BOOT_LZX).expect("open");
        let image = wim.image(2).expect("image");
        let boot = image
            .lookup("windows\\BOOT")
            .expect("lookup")
            .expect("Windows\\Boot");
        assert!(boot.is_dir() && !boot.is_file());
        let mut names: Vec<_> = image
            .children(&boot)
            .expect("children")
            .into_iter()
            .map(|child| child.name)
            .collect();
        names.sort();
        assert_eq!(names, ["EFI", "EFI_EX", "Fonts_EX"]);
        let fonts = image
            .lookup("Windows/Boot/Fonts_EX")
            .expect("lookup")
            .expect("fonts");
        let mut fonts: Vec<_> = image
            .children(&fonts)
            .expect("children")
            .into_iter()
            .map(|child| child.name)
            .collect();
        fonts.sort();
        assert_eq!(fonts, ["segmono_boot_EX.ttf", "wgl4_boot_EX.ttf"]);
        assert_eq!(image.lookup("Windows/Boot/Missing").expect("lookup"), None);
        // A file has no children, and cannot be read as a directory.
        let file = image
            .lookup("Windows/Boot/EFI_EX/bootmgfw_EX.efi")
            .expect("lookup")
            .expect("file");
        assert!(image.children(&file).expect("children").is_empty());
        assert_eq!(
            image
                .lookup("Windows/Boot/EFI_EX/bootmgfw_EX.efi/x")
                .expect("lookup"),
            None
        );
        assert!(wim.read_file(&boot, 1 << 20).is_err());
        assert!(image.root().is_dir());
    }

    #[test]
    fn files_over_the_limit_are_refused_before_reading() {
        let mut wim = open(fixture::BOOT_LZX).expect("open");
        let image = wim.image(2).expect("image");
        let file = image
            .lookup("Windows/Boot/EFI_EX/bootmgfw_EX.efi")
            .expect("lookup")
            .expect("file");
        let error = wim.read_file(&file, 69_999).expect_err("over the limit");
        assert!(error.to_string().contains("larger than allowed"), "{error}");
        wim.read_file(&file, 70_000).expect("at the limit");
    }

    /// The offset of the first occurrence of `needle`.
    fn find(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("needle")
    }

    fn blob_table(bytes: &[u8]) -> (usize, usize) {
        let table = ResHdr::parse(&bytes[48..72]);
        (table.offset as usize, table.size_in_wim as usize)
    }

    /// The blob table entry of the resource holding `data`.
    fn entry_for(bytes: &[u8], data: &[u8]) -> usize {
        let hash: [u8; 20] = Sha1::digest(data).into();
        let (offset, size) = blob_table(bytes);
        offset + find(&bytes[offset..offset + size], &hash) - 30
    }

    fn read_bootmgfw(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
        let size = bytes.len() as u64;
        let mut wim = Wim::open(bytes, size)?;
        let image = wim.image(2)?;
        let file = image
            .lookup("Windows/Boot/EFI_EX/bootmgfw_EX.efi")?
            .expect("file");
        wim.read_file(&file, 1 << 20)
    }

    #[test]
    fn corrupt_file_data_is_refused() {
        let content = fixture::code(2, 70_000);
        let entry = entry_for(fixture::BOOT_LZX, &content);
        let res = ResHdr::parse(&fixture::BOOT_LZX[entry..entry + 24]);
        assert_ne!(res.flags & RES_FLAG_COMPRESSED, 0, "a compressed resource");
        assert_eq!(
            read_bootmgfw(fixture::BOOT_LZX.to_vec()).expect("intact"),
            content
        );

        // A flipped bit in the compressed data fails decompression or SHA-1.
        let mut bytes = fixture::BOOT_LZX.to_vec();
        bytes[res.offset as usize + res.size_in_wim as usize - 100] ^= 0x10;
        assert!(read_bootmgfw(bytes).is_err());

        // A chunk table pointing backwards.
        let mut bytes = fixture::BOOT_LZX.to_vec();
        bytes[res.offset as usize..res.offset as usize + 4]
            .copy_from_slice(&u32::MAX.to_le_bytes());
        let error = read_bootmgfw(bytes).expect_err("bad chunk table");
        assert!(error.to_string().contains("chunk"), "{error}");

        // A resource reaching past the end of the file.
        let mut bytes = fixture::BOOT_LZX.to_vec();
        bytes[entry + 8..entry + 16].copy_from_slice(&(u64::MAX - 10).to_le_bytes());
        assert!(read_bootmgfw(bytes).is_err());

        // A wrong recorded size: the data is shorter or longer than claimed.
        let mut bytes = fixture::BOOT_LZX.to_vec();
        bytes[entry + 16..entry + 24].copy_from_slice(&80_000u64.to_le_bytes());
        assert!(read_bootmgfw(bytes).is_err());
    }

    #[test]
    fn corrupt_metadata_is_refused() {
        let mut bytes = fixture::BOOT_XPRESS.to_vec();
        // The metadata of image 2 is the second metadata entry.
        let (offset, size) = blob_table(&bytes);
        let metadata: Vec<usize> = (offset..offset + size)
            .step_by(BLOB_ENTRY_BYTES)
            .filter(|at| bytes[at + 7] & RES_FLAG_METADATA != 0)
            .collect();
        assert_eq!(metadata.len(), 2);
        let hash_at = metadata[1] + 30;
        bytes[hash_at] ^= 1;
        let error = read_bootmgfw(bytes).expect_err("metadata SHA-1");
        assert!(error.to_string().contains("SHA-1"), "{error}");
    }

    #[test]
    fn unsupported_and_malformed_headers_are_refused() {
        let kind = |bytes: Vec<u8>| {
            let size = bytes.len() as u64;
            Wim::open(bytes, size).err().map(|error| error.kind())
        };
        let mut solid = fixture::BOOT_LZX.to_vec();
        solid[12..16].copy_from_slice(&VERSION_SOLID.to_le_bytes());
        assert_eq!(kind(solid), Some(io::ErrorKind::Unsupported));
        let mut lzms = fixture::BOOT_LZX.to_vec();
        let flags = u32_at(&lzms, 16) & !HDR_FLAG_COMPRESS_LZX | HDR_FLAG_COMPRESS_LZMS;
        lzms[16..20].copy_from_slice(&flags.to_le_bytes());
        assert_eq!(kind(lzms), Some(io::ErrorKind::Unsupported));
        let mut pipable = fixture::BOOT_LZX.to_vec();
        pipable[..8].copy_from_slice(PIPABLE_MAGIC);
        assert_eq!(kind(pipable), Some(io::ErrorKind::Unsupported));
        let mut split = fixture::BOOT_LZX.to_vec();
        split[42] = 2;
        assert_eq!(kind(split), Some(io::ErrorKind::Unsupported));
        let mut chunk = fixture::BOOT_LZX.to_vec();
        chunk[20..24].copy_from_slice(&4096u32.to_le_bytes());
        assert_eq!(kind(chunk), Some(io::ErrorKind::InvalidData));
        let mut table = fixture::BOOT_LZX.to_vec();
        table[48] = table[48].wrapping_add(1);
        assert_eq!(kind(table), Some(io::ErrorKind::InvalidData));
        assert_eq!(
            kind(b"MSWIM\0\0\0".to_vec()),
            Some(io::ErrorKind::UnexpectedEof)
        );
        assert_eq!(
            kind(vec![0u8; HEADER_BYTES]),
            Some(io::ErrorKind::InvalidData)
        );
        // Cut inside the blob table.
        let (offset, size) = blob_table(fixture::BOOT_LZX);
        let truncated = fixture::BOOT_LZX[..offset + size - 1].to_vec();
        assert_eq!(kind(truncated), Some(io::ErrorKind::InvalidData));
    }

    /// A directory entry with `name` and `length` bytes in all.
    fn dentry(name: &str, attributes: u32, subdir: u64, length: u64) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut entry = vec![0u8; DENTRY_BYTES];
        entry[..8].copy_from_slice(&length.to_le_bytes());
        entry[8..12].copy_from_slice(&attributes.to_le_bytes());
        entry[16..24].copy_from_slice(&subdir.to_le_bytes());
        entry[100..102].copy_from_slice(&(units.len() as u16).to_le_bytes());
        entry.extend(&units);
        if !units.is_empty() {
            entry.extend([0, 0]);
        }
        entry.resize(entry.len().next_multiple_of(8), 0);
        entry
    }

    #[test]
    fn directory_entries_are_bounded_by_the_metadata() {
        // Security data, root, end of root's list, then root's children.
        let mut buf = vec![8u8, 0, 0, 0, 0, 0, 0, 0];
        let root_len = dentry("", FILE_ATTRIBUTE_DIRECTORY, 0, 0).len() as u64;
        let children_at = 8 + root_len + 8;
        buf.extend(dentry("", FILE_ATTRIBUTE_DIRECTORY, children_at, root_len));
        buf.extend([0u8; 8]);
        let dot = dentry(".", FILE_ATTRIBUTE_DIRECTORY, 0, 0);
        buf.extend(dentry(".", FILE_ATTRIBUTE_DIRECTORY, 0, dot.len() as u64));
        let file = dentry("a.txt", 0, 0, 0);
        buf.extend(dentry("a.txt", 0, 0, file.len() as u64));
        buf.extend(dentry("a.txt", 0, 0, file.len() as u64));
        buf.extend([0u8; 8]);
        let image = Image::parse(buf.clone()).expect("image");
        let children = image.children(image.root()).expect("children");
        assert_eq!(children.len(), 1, "dot and duplicate entries are skipped");
        assert_eq!(children[0].name, "a.txt");
        assert_eq!(children[0].data, Some(ZERO_HASH));

        // A child list that runs off the end of the buffer.
        let mut truncated = buf.clone();
        truncated.truncate(truncated.len() - 8);
        let image = Image::parse(truncated).expect("root still parses");
        assert!(image.children(image.root()).is_err());
        // A length smaller than the fixed fields, and one past the end.
        let mut short = buf.clone();
        short[8..16].copy_from_slice(&64u64.to_le_bytes());
        assert!(Image::parse(short).is_err());
        let mut long = buf.clone();
        long[8..16].copy_from_slice(&(u64::MAX - 3).to_le_bytes());
        assert!(Image::parse(long).is_err());
        // Security data longer than the metadata.
        let mut security = buf;
        security[..4].copy_from_slice(&0x7fff_fff0u32.to_le_bytes());
        assert!(Image::parse(security).is_err());
        // The root must be a directory.
        let mut file_root = vec![8u8, 0, 0, 0, 0, 0, 0, 0];
        file_root.extend(dentry("", 0, 0, root_len));
        assert!(Image::parse(file_root).is_err());
    }
}
