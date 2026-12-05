//! Split a WIM into `.swm` parts that fit FAT32, as upstream Rufus does for
//! a `sources/install.wim` over 4 GiB: `WimSplitFile` in `src/vhd.c` calls
//! wimlib's `wimlib_split` (`src/wimlib/split.c`) with 4094 MiB parts, and
//! each part is written by `write_wim_part` (`src/wimlib/write.c`).
//!
//! Resources are copied exactly as stored, never decompressed or
//! recompressed, so only the header, the blob table, and the XML index are
//! parsed. Every part is a complete WIM:
//!
//! ```text
//! header (208 bytes: shared GUID, part number, total parts, SPANNED)
//! file resources of this part, in their order in the original
//! metadata resources of every image          (part 1 only)
//! blob table: metadata entries, then this part's resources
//! XML index (the original, copied verbatim)
//! integrity table                           (when the original had one)
//! ```
//!
//! Windows Setup reads `install.swm`, `install2.swm`, ... when
//! `install.wim` is absent.
//!
//! Like wimlib, solid (LZMS/ESD) WIMs, pipable WIMs, and WIMs that are
//! already split are refused. One deliberate difference: wimlib counts only
//! resource bytes against the part size, so a part with many small files can
//! grow past 4 GiB by its blob table. Here the whole part file is counted.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use sha1::{Digest, Sha1};

use crate::isofs::{self, IsoEntry};

pub const HEADER_BYTES: u64 = 208;
const MAGIC: &[u8; 8] = b"MSWIM\0\0\0";
/// wimlib's pipable WIM magic.
const PIPABLE_MAGIC: &[u8; 8] = b"WLPWM\0\0\0";
/// `WIM_VERSION_DEFAULT`.
const VERSION_DEFAULT: u32 = 0x10d00;
/// `WIM_VERSION_SOLID`, used by ESD and LZMS WIMs.
const VERSION_SOLID: u32 = 0xe00;

pub const HDR_FLAG_COMPRESSION: u32 = 0x0000_0002;
const HDR_FLAG_READONLY: u32 = 0x0000_0004;
pub const HDR_FLAG_SPANNED: u32 = 0x0000_0008;
const HDR_FLAG_RESOURCE_ONLY: u32 = 0x0000_0010;
const HDR_FLAG_METADATA_ONLY: u32 = 0x0000_0020;
const HDR_FLAG_WRITE_IN_PROGRESS: u32 = 0x0000_0040;
const HDR_FLAG_RP_FIX: u32 = 0x0000_0080;
/// `WIM_HDR_FLAG_COMPRESS_*`: XPRESS, LZX, LZMS, XPRESS 2.
const HDR_COMPRESSION_KINDS: u32 = 0x0002_0000 | 0x0004_0000 | 0x0008_0000 | 0x0020_0000;

pub const RES_FLAG_METADATA: u8 = 0x02;
pub const RES_FLAG_COMPRESSED: u8 = 0x04;
const RES_FLAG_SOLID: u8 = 0x10;

/// `struct blob_descriptor_disk`.
pub const BLOB_ENTRY_BYTES: u64 = 50;
/// wimlib's `INTEGRITY_CHUNK_SIZE`.
const INTEGRITY_CHUNK: u64 = 10 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
/// Real blob tables are a few megabytes.
const MAX_BLOB_TABLE_BYTES: u64 = 256 * MIB;
const MAX_XML_BYTES: u64 = 16 * MIB;
const MAX_IMAGES: u32 = 65535;

/// Positional reads from the source WIM.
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

impl ReadAt for File {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }
}

/// A file inside an ISO, read through its extents.
pub struct IsoFileReader<'a> {
    pub file: &'a mut File,
    pub entry: &'a IsoEntry,
}

impl ReadAt for IsoFileReader<'_> {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        isofs::read_exact_at(self.file, self.entry, offset, buf)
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

/// `struct wim_reshdr`: where a resource is stored and how.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResHdr {
    pub size_in_wim: u64,
    pub flags: u8,
    pub offset: u64,
    pub original_size: u64,
}

impl ResHdr {
    fn parse(bytes: &[u8]) -> Self {
        let mut size = [0u8; 8];
        size[..7].copy_from_slice(&bytes[..7]);
        Self {
            size_in_wim: u64::from_le_bytes(size),
            flags: bytes[7],
            offset: u64::from_le_bytes(bytes[8..16].try_into().expect("8 bytes")),
            original_size: u64::from_le_bytes(bytes[16..24].try_into().expect("8 bytes")),
        }
    }

    fn put(&self, bytes: &mut [u8]) {
        bytes[..7].copy_from_slice(&self.size_in_wim.to_le_bytes()[..7]);
        bytes[7] = self.flags;
        bytes[8..16].copy_from_slice(&self.offset.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.original_size.to_le_bytes());
    }

    fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.size_in_wim)
    }
}

/// The fields of the 208-byte header (`struct wim_header_disk`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WimHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub flags: u32,
    pub chunk_size: u32,
    pub guid: [u8; 16],
    pub part_number: u16,
    pub total_parts: u16,
    pub image_count: u32,
    pub blob_table: ResHdr,
    pub xml: ResHdr,
    pub boot_metadata: ResHdr,
    pub boot_index: u32,
    pub integrity: ResHdr,
}

impl WimHeader {
    pub fn parse(bytes: &[u8]) -> io::Result<Self> {
        if bytes.len() < HEADER_BYTES as usize {
            return Err(invalid("the WIM header is truncated"));
        }
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4"));
        let u16_at = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().expect("2"));
        let magic: [u8; 8] = bytes[..8].try_into().expect("8 bytes");
        if &magic != MAGIC && &magic != PIPABLE_MAGIC {
            return Err(invalid("not a WIM file"));
        }
        if u64::from(u32_at(8)) != HEADER_BYTES {
            return Err(invalid("the WIM header has an unexpected size"));
        }
        Ok(Self {
            magic,
            version: u32_at(12),
            flags: u32_at(16),
            chunk_size: u32_at(20),
            guid: bytes[24..40].try_into().expect("16 bytes"),
            part_number: u16_at(40),
            total_parts: u16_at(42),
            image_count: u32_at(44),
            blob_table: ResHdr::parse(&bytes[48..72]),
            xml: ResHdr::parse(&bytes[72..96]),
            boot_metadata: ResHdr::parse(&bytes[96..120]),
            boot_index: u32_at(120),
            integrity: ResHdr::parse(&bytes[124..148]),
        })
    }

    pub fn to_bytes(&self) -> [u8; HEADER_BYTES as usize] {
        let mut bytes = [0u8; HEADER_BYTES as usize];
        bytes[..8].copy_from_slice(&self.magic);
        bytes[8..12].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
        bytes[12..16].copy_from_slice(&self.version.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.flags.to_le_bytes());
        bytes[20..24].copy_from_slice(&self.chunk_size.to_le_bytes());
        bytes[24..40].copy_from_slice(&self.guid);
        bytes[40..42].copy_from_slice(&self.part_number.to_le_bytes());
        bytes[42..44].copy_from_slice(&self.total_parts.to_le_bytes());
        bytes[44..48].copy_from_slice(&self.image_count.to_le_bytes());
        self.blob_table.put(&mut bytes[48..72]);
        self.xml.put(&mut bytes[72..96]);
        self.boot_metadata.put(&mut bytes[96..120]);
        bytes[120..124].copy_from_slice(&self.boot_index.to_le_bytes());
        self.integrity.put(&mut bytes[124..148]);
        bytes
    }

    /// wimlib's `wim_has_integrity_table`.
    pub fn has_integrity(&self) -> bool {
        self.integrity.offset != 0
    }
}

/// One `struct blob_descriptor_disk` of the blob table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlobEntry {
    pub res: ResHdr,
    pub part_number: u16,
    pub refcnt: u32,
    pub hash: [u8; 20],
}

impl BlobEntry {
    fn parse(bytes: &[u8]) -> Self {
        Self {
            res: ResHdr::parse(&bytes[..24]),
            part_number: u16::from_le_bytes([bytes[24], bytes[25]]),
            refcnt: u32::from_le_bytes(bytes[26..30].try_into().expect("4 bytes")),
            hash: bytes[30..50].try_into().expect("20 bytes"),
        }
    }

    fn put(&self, bytes: &mut [u8]) {
        self.res.put(&mut bytes[..24]);
        bytes[24..26].copy_from_slice(&self.part_number.to_le_bytes());
        bytes[26..30].copy_from_slice(&self.refcnt.to_le_bytes());
        bytes[30..50].copy_from_slice(&self.hash);
    }

    pub fn is_metadata(&self) -> bool {
        self.res.flags & RES_FLAG_METADATA != 0
    }
}

/// Read the header of a WIM (or of one part of a split WIM).
pub fn read_header(source: &mut dyn ReadAt) -> io::Result<WimHeader> {
    let mut bytes = [0u8; HEADER_BYTES as usize];
    source.read_exact_at(0, &mut bytes)?;
    WimHeader::parse(&bytes)
}

/// Read every entry of the blob table, as stored.
pub fn read_blob_table(
    source: &mut dyn ReadAt,
    header: &WimHeader,
    wim_size: u64,
) -> io::Result<Vec<BlobEntry>> {
    let table = header.blob_table;
    if table.flags & RES_FLAG_COMPRESSED != 0 {
        return Err(unsupported("its blob table is compressed"));
    }
    if table.size_in_wim != table.original_size
        || table.size_in_wim % BLOB_ENTRY_BYTES != 0
        || table.size_in_wim > MAX_BLOB_TABLE_BYTES
    {
        return Err(invalid("the WIM blob table has an implausible size"));
    }
    if table.end().is_none_or(|end| end > wim_size) {
        return Err(invalid("the WIM blob table lies outside the file"));
    }
    let mut bytes = vec![0u8; table.size_in_wim as usize];
    source.read_exact_at(table.offset, &mut bytes)?;
    Ok(bytes
        .chunks_exact(BLOB_ENTRY_BYTES as usize)
        .map(BlobEntry::parse)
        .collect())
}

/// How large parts may be. `part_size` is wimlib's `part_size` argument;
/// `max_file` is the largest file the target file system holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SplitLimits {
    pub part_size: u64,
    pub max_file: u64,
}

impl SplitLimits {
    /// Upstream's `wimlib_splitU(wim, dst, 4094ULL * MB, ...)` for FAT32.
    pub const FAT32: Self = Self {
        part_size: 4094 * MIB,
        max_file: 4 * 1024 * MIB - 1,
    };
}

/// Where everything goes in one part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PartLayout {
    table_offset: u64,
    table_size: u64,
    xml_offset: u64,
    integrity_offset: u64,
    integrity_size: u64,
    file_size: u64,
}

/// A WIM checked and divided into parts, before anything is written.
#[derive(Clone, Debug)]
pub struct SplitPlan {
    source: WimHeader,
    guid: [u8; 16],
    /// One per image, in image order (blob table order, as wimlib does).
    metadata: Vec<BlobEntry>,
    /// File resources in the order they are stored in the original.
    blobs: Vec<BlobEntry>,
    /// `blobs[parts[i].0..parts[i].1]` go to part `i + 1`.
    parts: Vec<(usize, usize)>,
    layouts: Vec<PartLayout>,
}

/// Check that `source` can be split the way wimlib splits it and divide it
/// into parts of at most `limits.part_size` bytes.
pub fn plan(source: &mut dyn ReadAt, wim_size: u64, limits: SplitLimits) -> io::Result<SplitPlan> {
    let header = read_header(source)?;
    if &header.magic == PIPABLE_MAGIC {
        return Err(unsupported("it is a pipable WIM"));
    }
    match header.version {
        VERSION_DEFAULT => {}
        VERSION_SOLID => {
            return Err(unsupported(
                "it uses solid (ESD/LZMS) compression, which cannot be split",
            ))
        }
        other => {
            return Err(unsupported(format!(
                "its WIM version {other:#x} is unknown"
            )))
        }
    }
    if header.flags & HDR_FLAG_SPANNED != 0 || header.total_parts != 1 || header.part_number != 1 {
        return Err(unsupported("it is already split"));
    }
    if header.flags & (HDR_FLAG_RESOURCE_ONLY | HDR_FLAG_METADATA_ONLY) != 0 {
        return Err(unsupported("it is not a complete WIM"));
    }
    if header.flags & HDR_FLAG_WRITE_IN_PROGRESS != 0 {
        return Err(invalid("the WIM was not completely written"));
    }
    if header.image_count == 0 || header.image_count > MAX_IMAGES {
        return Err(invalid("the WIM has an implausible image count"));
    }
    if header.boot_index > header.image_count {
        return Err(invalid("the WIM boot index names no image"));
    }
    let xml = header.xml;
    if xml.flags & RES_FLAG_COMPRESSED != 0 {
        return Err(unsupported("its XML index is compressed"));
    }
    if xml.size_in_wim == 0
        || xml.size_in_wim > MAX_XML_BYTES
        || xml.original_size != xml.size_in_wim
    {
        return Err(invalid("the WIM index has an implausible size"));
    }
    if xml.offset < HEADER_BYTES || xml.end().is_none_or(|end| end > wim_size) {
        return Err(invalid("the WIM index lies outside the file"));
    }

    // wimlib's read_blob_table, keeping what it keeps.
    let mut metadata = Vec::new();
    let mut blobs = Vec::new();
    let mut seen = HashSet::new();
    for mut entry in read_blob_table(source, &header, wim_size)? {
        // A DEFAULT-version WIM ignores the SOLID flag.
        entry.res.flags &= !RES_FLAG_SOLID;
        let compressed = entry.res.flags & RES_FLAG_COMPRESSED != 0;
        if !compressed && entry.res.size_in_wim != entry.res.original_size {
            return Err(invalid(
                "an uncompressed WIM resource has two different sizes",
            ));
        }
        if entry.hash == [0; 20] || entry.res.original_size == 0 || entry.part_number != 1 {
            continue;
        }
        if entry.res.offset < HEADER_BYTES || entry.res.end().is_none_or(|end| end > wim_size) {
            return Err(invalid("a WIM resource lies outside the file"));
        }
        if entry.is_metadata() {
            if entry.refcnt == 0 {
                continue;
            }
            if entry.refcnt != 1 {
                return Err(unsupported("an image's metadata is shared"));
            }
            if metadata.len() < header.image_count as usize {
                metadata.push(entry);
            }
        } else if seen.insert(entry.hash) {
            blobs.push(entry);
        }
    }
    if metadata.len() != header.image_count as usize {
        return Err(invalid("the WIM is missing image metadata"));
    }
    // for_blob_in_table_sorted_by_sequential_order.
    blobs.sort_by_key(|blob| blob.res.offset);

    // wimlib's add_blob_to_swm, counting the whole part file.
    let integrity_reserve = if header.has_integrity() {
        12 + 20 * (limits.max_file.div_ceil(INTEGRITY_CHUNK) + 1)
    } else {
        0
    };
    let fixed = HEADER_BYTES + xml.size_in_wim + integrity_reserve;
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut used: u64 = metadata
        .iter()
        .map(|meta| meta.res.size_in_wim + BLOB_ENTRY_BYTES)
        .sum();
    for (index, blob) in blobs.iter().enumerate() {
        let cost = blob.res.size_in_wim + BLOB_ENTRY_BYTES;
        if fixed + used + cost >= limits.part_size && used != 0 {
            parts.push((start, index));
            start = index;
            used = 0;
        }
        used += cost;
    }
    parts.push((start, blobs.len()));
    if parts.len() > usize::from(u16::MAX) {
        return Err(unsupported("it would need too many parts"));
    }

    let mut plan = SplitPlan {
        guid: new_guid(&header.guid),
        source: header,
        metadata,
        blobs,
        parts,
        layouts: Vec::new(),
    };
    plan.layouts = (0..plan.parts.len())
        .map(|i| plan.compute_layout(i))
        .collect();
    if let Some(index) = plan
        .layouts
        .iter()
        .position(|layout| layout.file_size > limits.max_file)
    {
        return Err(unsupported(format!(
            "part {} would be {} bytes, more than the file system holds",
            index + 1,
            plan.layouts[index].file_size
        )));
    }
    Ok(plan)
}

/// wimlib's `generate_guid` is random; this needs only to be unique.
fn new_guid(original: &[u8; 16]) -> [u8; 16] {
    use sha2::Sha256;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    sha2::Digest::update(&mut hasher, original);
    sha2::Digest::update(&mut hasher, now.as_nanos().to_le_bytes());
    sha2::Digest::update(&mut hasher, std::process::id().to_le_bytes());
    let digest = sha2::Digest::finalize(hasher);
    digest[..16].try_into().expect("16 bytes")
}

/// wimlib's part names: `install.swm`, `install2.swm`, `install3.swm`, ...
pub fn part_name(stem: &str, part_number: usize) -> String {
    if part_number <= 1 {
        format!("{stem}.swm")
    } else {
        format!("{stem}{part_number}.swm")
    }
}

impl SplitPlan {
    pub fn part_count(&self) -> usize {
        self.parts.len()
    }

    pub fn guid(&self) -> [u8; 16] {
        self.guid
    }

    /// The exact size of part `index` (0-based) once written.
    pub fn part_size(&self, index: usize) -> u64 {
        self.layouts[index].file_size
    }

    /// The bytes of every part together.
    pub fn total_bytes(&self) -> u64 {
        self.layouts.iter().map(|layout| layout.file_size).sum()
    }

    fn part_entries(&self, index: usize) -> &[BlobEntry] {
        let (start, end) = self.parts[index];
        &self.blobs[start..end]
    }

    fn compute_layout(&self, index: usize) -> PartLayout {
        let mut offset = HEADER_BYTES;
        let entries = self.part_entries(index);
        offset += entries.iter().map(|blob| blob.res.size_in_wim).sum::<u64>();
        let mut count = entries.len() as u64;
        if index == 0 {
            offset += self
                .metadata
                .iter()
                .map(|meta| meta.res.size_in_wim)
                .sum::<u64>();
            count += self.metadata.len() as u64;
        }
        let table_offset = offset;
        let table_size = count * BLOB_ENTRY_BYTES;
        let xml_offset = table_offset + table_size;
        let integrity_offset = xml_offset + self.source.xml.size_in_wim;
        let integrity_size = if self.source.has_integrity() {
            12 + 20 * (table_offset + table_size - HEADER_BYTES).div_ceil(INTEGRITY_CHUNK)
        } else {
            0
        };
        PartLayout {
            table_offset,
            table_size,
            xml_offset,
            integrity_offset,
            integrity_size,
            file_size: integrity_offset + integrity_size,
        }
    }

    /// The blob table of part `index`, with its resources where this part
    /// stores them: metadata entries first, then the file resources.
    fn part_table(&self, index: usize) -> (Vec<BlobEntry>, Vec<BlobEntry>) {
        let part_number = (index + 1) as u16;
        let mut offset = HEADER_BYTES;
        let mut place = |blob: &BlobEntry, refcnt: u32| {
            let mut placed = *blob;
            placed.res.offset = offset;
            placed.part_number = part_number;
            placed.refcnt = refcnt;
            offset += blob.res.size_in_wim;
            placed
        };
        let files: Vec<BlobEntry> = self
            .part_entries(index)
            .iter()
            .map(|blob| place(blob, blob.refcnt))
            .collect();
        let metadata = if index == 0 {
            self.metadata.iter().map(|meta| place(meta, 1)).collect()
        } else {
            Vec::new()
        };
        (metadata, files)
    }

    /// `write_wim_part`'s header for part `index`.
    fn part_header(&self, index: usize, metadata: &[BlobEntry]) -> WimHeader {
        let layout = self.layouts[index];
        let source = &self.source;
        let total_parts = self.parts.len() as u16;
        let mut flags = source.flags & (HDR_FLAG_RP_FIX | HDR_FLAG_READONLY);
        if total_parts != 1 {
            flags |= HDR_FLAG_SPANNED;
        }
        if source.flags & HDR_FLAG_COMPRESSION != 0 {
            flags |= HDR_FLAG_COMPRESSION | (source.flags & HDR_COMPRESSION_KINDS);
        }
        // A split WIM has no boot image; a single part keeps it.
        let (boot_index, boot_metadata) = if total_parts == 1 && source.boot_index != 0 {
            (
                source.boot_index,
                metadata[source.boot_index as usize - 1].res,
            )
        } else {
            (0, ResHdr::default())
        };
        let integrity = if layout.integrity_size != 0 {
            ResHdr {
                size_in_wim: layout.integrity_size,
                flags: 0,
                offset: layout.integrity_offset,
                original_size: layout.integrity_size,
            }
        } else {
            ResHdr::default()
        };
        WimHeader {
            magic: *MAGIC,
            version: VERSION_DEFAULT,
            flags,
            chunk_size: source.chunk_size,
            guid: self.guid,
            part_number: (index + 1) as u16,
            total_parts,
            image_count: source.image_count,
            blob_table: ResHdr {
                size_in_wim: layout.table_size,
                flags: RES_FLAG_METADATA,
                offset: layout.table_offset,
                original_size: layout.table_size,
            },
            xml: ResHdr {
                size_in_wim: source.xml.size_in_wim,
                flags: RES_FLAG_METADATA,
                offset: layout.xml_offset,
                original_size: source.xml.size_in_wim,
            },
            boot_metadata,
            boot_index,
            integrity,
        }
    }

    /// Stream part `index` (0-based) to `sink`, in order, reading the
    /// resources from `source`. `buffer` bounds each read.
    pub fn write_part(
        &self,
        index: usize,
        source: &mut dyn ReadAt,
        buffer: &mut [u8],
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if buffer.is_empty() || index >= self.parts.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "no such part"));
        }
        let layout = self.layouts[index];
        let (metadata, files) = self.part_table(index);
        let header = self.part_header(index, &metadata);
        let mut out = PartWriter {
            sink,
            written: 0,
            integrity: (layout.integrity_size != 0)
                .then(|| Integrity::new(layout.table_offset + layout.table_size)),
        };
        out.write(&header.to_bytes())?;
        let originals = self.part_entries(index).iter().chain(if index == 0 {
            self.metadata.iter()
        } else {
            [].iter()
        });
        for original in originals {
            copy_range(
                source,
                original.res.offset,
                original.res.size_in_wim,
                buffer,
                &mut out,
            )?;
        }
        if out.written != layout.table_offset {
            return Err(invalid("the WIM part layout is inconsistent"));
        }
        let mut entry = [0u8; BLOB_ENTRY_BYTES as usize];
        for blob in metadata.iter().chain(files.iter()) {
            blob.put(&mut entry);
            out.write(&entry)?;
        }
        copy_range(
            source,
            self.source.xml.offset,
            self.source.xml.size_in_wim,
            buffer,
            &mut out,
        )?;
        if let Some(integrity) = out.integrity.take() {
            let table = integrity.finish();
            out.write(&table)?;
        }
        if out.written != layout.file_size {
            return Err(invalid("the WIM part layout is inconsistent"));
        }
        Ok(())
    }
}

fn copy_range(
    source: &mut dyn ReadAt,
    offset: u64,
    length: u64,
    buffer: &mut [u8],
    out: &mut PartWriter<'_>,
) -> io::Result<()> {
    let mut done = 0u64;
    while done < length {
        let chunk = (length - done).min(buffer.len() as u64) as usize;
        source.read_exact_at(offset + done, &mut buffer[..chunk])?;
        out.write(&buffer[..chunk])?;
        done += chunk as u64;
    }
    Ok(())
}

struct PartWriter<'a> {
    sink: &'a mut dyn FnMut(&[u8]) -> io::Result<()>,
    written: u64,
    integrity: Option<Integrity>,
}

impl PartWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if let Some(integrity) = &mut self.integrity {
            integrity.update(self.written, bytes);
        }
        (self.sink)(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// wimlib's integrity table: SHA-1 of each 10 MiB chunk from the end of the
/// header to the end of the blob table.
struct Integrity {
    end: u64,
    chunk: Sha1,
    chunk_bytes: u64,
    hashes: Vec<[u8; 20]>,
}

impl Integrity {
    fn new(end: u64) -> Self {
        Self {
            end,
            chunk: Sha1::new(),
            chunk_bytes: 0,
            hashes: Vec::new(),
        }
    }

    fn update(&mut self, at: u64, bytes: &[u8]) {
        let start = at.max(HEADER_BYTES);
        let stop = (at + bytes.len() as u64).min(self.end);
        if start >= stop {
            return;
        }
        let mut data = &bytes[(start - at) as usize..(stop - at) as usize];
        while !data.is_empty() {
            let take = (INTEGRITY_CHUNK - self.chunk_bytes).min(data.len() as u64) as usize;
            self.chunk.update(&data[..take]);
            self.chunk_bytes += take as u64;
            data = &data[take..];
            if self.chunk_bytes == INTEGRITY_CHUNK {
                self.hashes.push(
                    std::mem::replace(&mut self.chunk, Sha1::new())
                        .finalize()
                        .into(),
                );
                self.chunk_bytes = 0;
            }
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.chunk_bytes != 0 {
            self.hashes.push(self.chunk.finalize().into());
        }
        let size = 12 + 20 * self.hashes.len() as u32;
        let mut table = Vec::with_capacity(size as usize);
        table.extend(size.to_le_bytes());
        table.extend((self.hashes.len() as u32).to_le_bytes());
        table.extend((INTEGRITY_CHUNK as u32).to_le_bytes());
        for hash in &self.hashes {
            table.extend(hash);
        }
        table
    }
}

/// Synthetic WIMs for tests: real headers, blob tables, XML, and integrity
/// tables around arbitrary resource bytes.
#[cfg(any(test, feature = "fixtures"))]
#[doc(hidden)]
pub mod fixture {
    use super::*;

    pub struct Resource {
        pub bytes: Vec<u8>,
        /// Marked compressed; the bytes are never decompressed here, so the
        /// recorded original size is simply twice the stored one.
        pub compressed: bool,
    }

    pub struct Wim {
        pub bytes: Vec<u8>,
        /// The stored bytes of every file resource, keyed by its hash.
        pub resources: Vec<([u8; 20], Vec<u8>)>,
        pub metadata: Vec<Vec<u8>>,
        pub xml: Vec<u8>,
    }

    /// Byte `i` of resource `n`.
    pub fn resource_bytes(n: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((i * 31 + n * 7 + i / 251) % 256) as u8)
            .collect()
    }

    /// A WIM with one metadata resource per image, the file resources in
    /// order, a blob table that lists them in reverse, and the XML index.
    pub fn wim(
        metadata: Vec<Vec<u8>>,
        files: Vec<Resource>,
        xml_text: &str,
        integrity: bool,
        boot_index: u32,
    ) -> Wim {
        let mut xml = vec![0xff, 0xfe];
        xml.extend(xml_text.encode_utf16().flat_map(u16::to_le_bytes));
        let mut bytes = vec![0u8; HEADER_BYTES as usize];
        let mut entries = Vec::new();
        let mut resources = Vec::new();
        let any_compressed = files.iter().any(|file| file.compressed);
        for (n, file) in files.into_iter().enumerate() {
            let mut hash: [u8; 20] = Sha1::digest(&file.bytes).into();
            if file.compressed {
                // The hash is of the uncompressed data, which is not stored.
                hash[0] ^= 0x5a;
                hash[19] = n as u8;
            }
            entries.push(BlobEntry {
                res: ResHdr {
                    size_in_wim: file.bytes.len() as u64,
                    flags: if file.compressed {
                        RES_FLAG_COMPRESSED
                    } else {
                        0
                    },
                    offset: bytes.len() as u64,
                    original_size: file.bytes.len() as u64 * if file.compressed { 2 } else { 1 },
                },
                part_number: 1,
                refcnt: n as u32 + 1,
                hash,
            });
            bytes.extend(&file.bytes);
            resources.push((hash, file.bytes));
        }
        // Real WIMs list resources in no particular order.
        entries.reverse();
        let mut metadata_entries = Vec::new();
        for meta in &metadata {
            metadata_entries.push(BlobEntry {
                res: ResHdr {
                    size_in_wim: meta.len() as u64,
                    flags: RES_FLAG_METADATA,
                    offset: bytes.len() as u64,
                    original_size: meta.len() as u64,
                },
                part_number: 1,
                refcnt: 1,
                hash: Sha1::digest(meta).into(),
            });
            bytes.extend(meta);
        }
        let boot_metadata = boot_index
            .checked_sub(1)
            .map(|i| metadata_entries[i as usize].res)
            .unwrap_or_default();
        // Interleave: a metadata entry first, the rest after the files.
        let mut table_entries = Vec::new();
        table_entries.extend(metadata_entries.first().copied());
        table_entries.extend(entries);
        table_entries.extend(metadata_entries.iter().skip(1).copied());
        let table_offset = bytes.len() as u64;
        let mut entry = [0u8; BLOB_ENTRY_BYTES as usize];
        for blob in &table_entries {
            blob.put(&mut entry);
            bytes.extend(entry);
        }
        let table_size = bytes.len() as u64 - table_offset;
        let xml_offset = bytes.len() as u64;
        bytes.extend(&xml);
        let mut header = WimHeader {
            magic: *MAGIC,
            version: VERSION_DEFAULT,
            flags: if any_compressed {
                HDR_FLAG_COMPRESSION | 0x0004_0000
            } else {
                0
            },
            chunk_size: if any_compressed { 32768 } else { 0 },
            guid: [0x42; 16],
            part_number: 1,
            total_parts: 1,
            image_count: metadata.len() as u32,
            blob_table: ResHdr {
                size_in_wim: table_size,
                flags: RES_FLAG_METADATA,
                offset: table_offset,
                original_size: table_size,
            },
            xml: ResHdr {
                size_in_wim: xml.len() as u64,
                flags: RES_FLAG_METADATA,
                offset: xml_offset,
                original_size: xml.len() as u64,
            },
            boot_metadata,
            boot_index,
            integrity: ResHdr::default(),
        };
        if integrity {
            let mut table = Integrity::new(table_offset + table_size);
            table.update(0, &bytes);
            let table = table.finish();
            header.integrity = ResHdr {
                size_in_wim: table.len() as u64,
                flags: 0,
                offset: bytes.len() as u64,
                original_size: table.len() as u64,
            };
            bytes.extend(table);
        }
        bytes[..HEADER_BYTES as usize].copy_from_slice(&header.to_bytes());
        Wim {
            bytes,
            resources,
            metadata,
            xml,
        }
    }

    /// Recompute a part's integrity table and compare it with the stored one.
    pub fn integrity_matches(part: &[u8]) -> bool {
        let header = WimHeader::parse(part).expect("header");
        let end = header.blob_table.offset + header.blob_table.size_in_wim;
        let mut table = Integrity::new(end);
        table.update(0, &part[..end as usize]);
        let stored = header.integrity;
        part[stored.offset as usize..(stored.offset + stored.size_in_wim) as usize]
            == table.finish()[..]
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{self, Resource};
    use super::*;

    const XML: &str = r#"<WIM><TOTALBYTES>1</TOTALBYTES><IMAGE INDEX="1"><NAME>Pro</NAME></IMAGE><IMAGE INDEX="2"><NAME>Home</NAME></IMAGE></WIM>"#;

    fn sample(integrity: bool) -> fixture::Wim {
        let files = (0..12)
            .map(|n| Resource {
                bytes: fixture::resource_bytes(n, 1000 + n * 300),
                compressed: n % 3 == 1,
            })
            .collect();
        fixture::wim(
            vec![
                fixture::resource_bytes(100, 5000),
                fixture::resource_bytes(101, 4200),
            ],
            files,
            XML,
            integrity,
            1,
        )
    }

    fn split(wim: &[u8], limits: SplitLimits) -> (SplitPlan, Vec<Vec<u8>>) {
        let mut source = wim.to_vec();
        let plan = plan(&mut source, wim.len() as u64, limits).expect("plan");
        let mut buffer = vec![0u8; 1000];
        let parts = (0..plan.part_count())
            .map(|index| {
                let mut out = Vec::new();
                plan.write_part(index, &mut source, &mut buffer, &mut |bytes| {
                    out.extend_from_slice(bytes);
                    Ok(())
                })
                .expect("write part");
                assert_eq!(out.len() as u64, plan.part_size(index));
                out
            })
            .collect();
        (plan, parts)
    }

    fn small(part_size: u64) -> SplitLimits {
        SplitLimits {
            part_size,
            max_file: part_size,
        }
    }

    #[test]
    fn every_part_is_a_wim_holding_its_share_of_the_resources() {
        for integrity in [false, true] {
            let wim = sample(integrity);
            let (plan, parts) = split(&wim.bytes, small(12_000));
            assert!(parts.len() >= 4, "{} parts", parts.len());
            assert_eq!(
                plan.total_bytes(),
                parts.iter().map(|part| part.len() as u64).sum::<u64>()
            );
            let original = WimHeader::parse(&wim.bytes).expect("original header");
            let mut found = Vec::new();
            let mut metadata = Vec::new();
            for (index, part) in parts.iter().enumerate() {
                assert!(
                    part.len() as u64 <= 12_000,
                    "part {} is too large",
                    index + 1
                );
                let mut reader = part.clone();
                let header = read_header(&mut reader).expect("part header");
                assert_eq!(&header.magic, MAGIC);
                assert_eq!(header.version, VERSION_DEFAULT);
                assert_eq!(header.guid, plan.guid());
                assert_ne!(header.guid, original.guid);
                assert_eq!(header.part_number as usize, index + 1);
                assert_eq!(header.total_parts as usize, parts.len());
                assert_eq!(header.image_count, 2);
                assert_eq!(header.chunk_size, original.chunk_size);
                assert_eq!(
                    header.flags,
                    HDR_FLAG_SPANNED | HDR_FLAG_COMPRESSION | 0x0004_0000
                );
                assert_eq!(
                    (header.boot_index, header.boot_metadata),
                    (0, ResHdr::default())
                );
                assert_eq!(header.has_integrity(), integrity);
                if integrity {
                    assert!(fixture::integrity_matches(part));
                }
                let xml = &part[header.xml.offset as usize
                    ..(header.xml.offset + header.xml.size_in_wim) as usize];
                assert_eq!(xml, &wim.xml[..]);
                assert_eq!(header.xml.flags, RES_FLAG_METADATA);
                let table = read_blob_table(&mut reader, &header, part.len() as u64)
                    .expect("part blob table");
                // Metadata entries lead the table of part 1 and nowhere else.
                let leading = table.iter().take_while(|blob| blob.is_metadata()).count();
                assert!(table[leading..].iter().all(|blob| !blob.is_metadata()));
                assert_eq!(leading, if index == 0 { 2 } else { 0 });
                let mut last_offset = 0;
                for blob in &table {
                    assert_eq!(blob.part_number as usize, index + 1);
                    let stored = part[blob.res.offset as usize
                        ..(blob.res.offset + blob.res.size_in_wim) as usize]
                        .to_vec();
                    if blob.is_metadata() {
                        assert_eq!(blob.refcnt, 1);
                        metadata.push(stored);
                    } else {
                        assert!(blob.res.offset > last_offset, "stored in table order");
                        last_offset = blob.res.offset;
                        found.push((blob.hash, stored, blob.refcnt));
                    }
                }
            }
            assert_eq!(metadata, wim.metadata);
            // Every resource exactly once, byte for byte, in original order.
            assert_eq!(found.len(), wim.resources.len());
            for ((hash, bytes, refcnt), (want_hash, want_bytes)) in found.iter().zip(&wim.resources)
            {
                assert_eq!(hash, want_hash);
                assert_eq!(bytes, want_bytes);
                let n = wim
                    .resources
                    .iter()
                    .position(|(h, _)| h == hash)
                    .expect("known");
                assert_eq!(*refcnt as usize, n + 1, "reference counts are kept");
            }
        }
    }

    #[test]
    fn a_single_part_keeps_the_boot_image() {
        let wim = sample(false);
        let (_, parts) = split(&wim.bytes, small(1 << 30));
        assert_eq!(parts.len(), 1);
        let header = WimHeader::parse(&parts[0]).expect("header");
        assert_eq!(header.flags & HDR_FLAG_SPANNED, 0);
        assert_eq!((header.part_number, header.total_parts), (1, 1));
        assert_eq!(header.boot_index, 1);
        let boot = header.boot_metadata;
        assert_eq!(
            &parts[0][boot.offset as usize..(boot.offset + boot.size_in_wim) as usize],
            &wim.metadata[0][..]
        );
    }

    #[test]
    fn part_names_follow_wimlib() {
        assert_eq!(part_name("install", 1), "install.swm");
        assert_eq!(part_name("install", 2), "install2.swm");
        assert_eq!(part_name("INSTALL", 12), "INSTALL12.swm");
    }

    #[test]
    fn upstream_part_size_leaves_room_under_four_gib() {
        let limits = SplitLimits::FAT32;
        assert_eq!(limits.part_size, 4094 * MIB);
        assert!(limits.part_size < limits.max_file);
    }

    #[test]
    fn duplicate_empty_and_foreign_entries_are_dropped_like_wimlib() {
        let mut wim = sample(false).bytes;
        let header = WimHeader::parse(&wim).expect("header");
        let table = header.blob_table.offset as usize;
        let entry = |i: usize| table + i * BLOB_ENTRY_BYTES as usize;
        // Entry 1 becomes a duplicate of entry 2; entry 3 gets a zero hash.
        let duplicate: [u8; 20] = wim[entry(2) + 30..entry(2) + 50].try_into().expect("hash");
        wim[entry(1) + 30..entry(1) + 50].copy_from_slice(&duplicate);
        wim[entry(3) + 30..entry(3) + 50].fill(0);
        let mut source = wim.clone();
        let plan = plan(&mut source, wim.len() as u64, small(1 << 30)).expect("plan");
        assert_eq!(plan.blobs.len(), 10);
    }

    #[test]
    fn wims_wimlib_cannot_split_are_refused_with_a_reason() {
        let original = sample(false).bytes;
        let refuse = |edit: &dyn Fn(&mut Vec<u8>)| {
            let mut wim = original.clone();
            edit(&mut wim);
            let size = wim.len() as u64;
            plan(&mut wim, size, small(12_000))
                .expect_err("refused")
                .to_string()
        };
        assert!(
            refuse(&|wim| wim[12..16].copy_from_slice(&VERSION_SOLID.to_le_bytes()))
                .contains("solid")
        );
        assert!(refuse(&|wim| wim[..8].copy_from_slice(PIPABLE_MAGIC)).contains("pipable"));
        assert!(refuse(&|wim| wim[42] = 2).contains("already split"));
        assert!(refuse(&|wim| wim[16] |= HDR_FLAG_SPANNED as u8).contains("already split"));
        assert!(refuse(&|wim| wim[44] = 3).contains("metadata"));
        assert!(refuse(&|wim| wim[..4].copy_from_slice(b"NOPE")).contains("not a WIM"));
        assert!(refuse(&|wim| wim.truncate(wim.len() - 10)).contains("outside"));
        assert!(refuse(&|wim| wim[79] = RES_FLAG_COMPRESSED).contains("compressed"));
        // A resource that cannot fit in any part.
        let mut big = fixture::wim(
            vec![vec![1; 100]],
            vec![Resource {
                bytes: vec![7; 20_000],
                compressed: false,
            }],
            XML,
            false,
            0,
        )
        .bytes;
        let size = big.len() as u64;
        assert!(plan(&mut big, size, small(12_000))
            .expect_err("too large")
            .to_string()
            .contains("more than the file system holds"));
    }
}
