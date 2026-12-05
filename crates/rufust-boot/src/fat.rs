//! Adds files to a freshly formatted FAT16 or FAT32 volume without mounting
//! it, and reads them back for verification.
//!
//! Upstream Rufus copies the DOS files through the mounted drive letter. Here
//! every engine writes through the raw volume (the root helper on Linux never
//! mounts anything), so the same code runs on udisks2, the native helper, and
//! the Windows worker. It only appends: it allocates free clusters, writes
//! the data and directory entries, links the chains in every FAT copy, and
//! keeps the FAT32 FSInfo counters in step. It refuses FAT12, sectors other
//! than 512 bytes, and names that already exist.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::BootError;

/// The only sector size DOS media is made with.
pub const SECTOR: usize = 512;
const DIR_ENTRY: usize = 32;

pub const ATTR_READ_ONLY: u8 = 0x01;
pub const ATTR_HIDDEN: u8 = 0x02;
pub const ATTR_SYSTEM: u8 = 0x04;
pub const ATTR_VOLUME_ID: u8 = 0x08;
pub const ATTR_DIRECTORY: u8 = 0x10;
pub const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LONG_NAME: u8 = 0x0f;

/// Byte-addressed access to one volume (offset 0 is its boot sector).
/// Every offset and length this module uses is a multiple of [`SECTOR`].
pub trait VolumeIo {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
}

impl VolumeIo for Vec<u8> {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        let source = self
            .get(start..start + buffer.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buffer.copy_from_slice(source);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(io::Error::other)?;
        self.get_mut(start..start + bytes.len())
            .ok_or_else(|| io::Error::from(io::ErrorKind::WriteZero))?
            .copy_from_slice(bytes);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatKind {
    Fat16,
    Fat32,
}

impl FatKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
        }
    }

    const fn end_of_chain(self) -> u32 {
        match self {
            Self::Fat16 => 0xffff,
            Self::Fat32 => 0x0fff_ffff,
        }
    }

    /// The first value that ends a chain.
    const fn chain_end(self) -> u32 {
        match self {
            Self::Fat16 => 0xfff8,
            Self::Fat32 => 0x0fff_fff8,
        }
    }
}

fn invalid(message: impl Into<String>) -> BootError {
    BootError::Invalid(message.into())
}

fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The BIOS Parameter Block of a FAT16 or FAT32 volume, in the units this
/// module needs. The FAT type follows the cluster count, as Microsoft's
/// specification defines it, not the type string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bpb {
    pub kind: FatKind,
    pub sectors_per_cluster: u64,
    pub reserved_sectors: u64,
    pub fat_count: u64,
    pub fat_sectors: u64,
    pub root_entries: u64,
    pub total_sectors: u64,
    pub clusters: u32,
    /// FAT32: the root directory's first cluster.
    pub root_cluster: u32,
    /// FAT32: the FSInfo sector.
    pub fsinfo_sector: u64,
    /// FAT32: the backup boot sector, 0 when there is none.
    pub backup_boot_sector: u64,
}

impl Bpb {
    pub fn parse(boot: &[u8]) -> Result<Self, BootError> {
        if boot.len() < SECTOR || boot[0x1fe..0x200] != [0x55, 0xaa] {
            return Err(invalid("the volume has no boot sector signature"));
        }
        if usize::from(le16(boot, 0x0b)) != SECTOR {
            return Err(invalid("DOS media needs 512-byte sectors"));
        }
        let sectors_per_cluster = u64::from(boot[0x0d]);
        if !sectors_per_cluster.is_power_of_two() {
            return Err(invalid("the volume has an invalid cluster size"));
        }
        let reserved_sectors = u64::from(le16(boot, 0x0e));
        let fat_count = u64::from(boot[0x10]);
        let root_entries = u64::from(le16(boot, 0x11));
        let total_sectors = match le16(boot, 0x13) {
            0 => u64::from(le32(boot, 0x20)),
            small => u64::from(small),
        };
        let fat_sectors = match le16(boot, 0x16) {
            0 => u64::from(le32(boot, 0x24)),
            small => u64::from(small),
        };
        if reserved_sectors == 0 || !(1..=4).contains(&fat_count) || fat_sectors == 0 {
            return Err(invalid("the volume has an invalid BIOS Parameter Block"));
        }
        let root_sectors = (root_entries * DIR_ENTRY as u64).div_ceil(SECTOR as u64);
        let data_start = reserved_sectors + fat_count * fat_sectors + root_sectors;
        let clusters = total_sectors
            .checked_sub(data_start)
            .map(|data| data / sectors_per_cluster)
            .ok_or_else(|| invalid("the volume is smaller than its own metadata"))?;
        let kind = match clusters {
            0..4085 => return Err(invalid("FAT12 volumes are not supported")),
            4085..65525 => FatKind::Fat16,
            _ => FatKind::Fat32,
        };
        let clusters =
            u32::try_from(clusters).map_err(|_| invalid("the volume has too many clusters"))?;
        let entry_bytes = if kind == FatKind::Fat16 { 2 } else { 4 };
        if fat_sectors * SECTOR as u64 / entry_bytes < u64::from(clusters) + 2 {
            return Err(invalid("the FAT is too small for the volume"));
        }
        let mut bpb = Self {
            kind,
            sectors_per_cluster,
            reserved_sectors,
            fat_count,
            fat_sectors,
            root_entries,
            total_sectors,
            clusters,
            root_cluster: 0,
            fsinfo_sector: 0,
            backup_boot_sector: 0,
        };
        match kind {
            FatKind::Fat16 => {
                if root_entries == 0 {
                    return Err(invalid("the FAT16 volume has no root directory"));
                }
            }
            FatKind::Fat32 => {
                bpb.root_cluster = le32(boot, 0x2c);
                bpb.fsinfo_sector = u64::from(le16(boot, 0x30));
                bpb.backup_boot_sector = u64::from(le16(boot, 0x32));
                if root_entries != 0 || !bpb.is_cluster(bpb.root_cluster) {
                    return Err(invalid("the FAT32 volume has an invalid root directory"));
                }
            }
        }
        Ok(bpb)
    }

    pub fn cluster_bytes(&self) -> u64 {
        self.sectors_per_cluster * SECTOR as u64
    }

    fn is_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster < self.clusters + 2
    }

    fn root_sectors(&self) -> u64 {
        (self.root_entries * DIR_ENTRY as u64).div_ceil(SECTOR as u64)
    }

    fn fat_offset(&self, copy: u64) -> u64 {
        (self.reserved_sectors + copy * self.fat_sectors) * SECTOR as u64
    }

    /// FAT16: the fixed root directory region.
    fn root_offset(&self) -> u64 {
        self.fat_offset(self.fat_count)
    }

    fn cluster_offset(&self, cluster: u32) -> u64 {
        let data_start =
            self.reserved_sectors + self.fat_count * self.fat_sectors + self.root_sectors();
        (data_start + u64::from(cluster - 2) * self.sectors_per_cluster) * SECTOR as u64
    }
}

/// A DOS date and time, as directory entries store them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DosTimestamp {
    pub date: u16,
    pub time: u16,
}

impl DosTimestamp {
    /// Seconds since the Unix epoch, read as calendar time; DOS keeps local
    /// time and has no zone, so callers pass what the user expects to see.
    pub fn from_unix(seconds: i64) -> Self {
        let days = seconds.div_euclid(86_400);
        let second_of_day = seconds.rem_euclid(86_400);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        if !(1980..=2107).contains(&year) {
            // Outside what DOS can express: 1980-01-01 00:00.
            return Self {
                date: (1 << 5) | 1,
                time: 0,
            };
        }
        let hour = second_of_day / 3600;
        let minute = second_of_day % 3600 / 60;
        let second = second_of_day % 60;
        Self {
            date: (((year - 1980) << 9) | (month << 5) | day) as u16,
            time: ((hour << 11) | (minute << 5) | (second / 2)) as u16,
        }
    }
}

/// A file or directory to add, with an 8.3 name such as `KERNEL.SYS`.
#[derive(Clone, Debug)]
pub enum Node<'a> {
    File {
        name: &'a str,
        data: &'a [u8],
        attributes: u8,
    },
    Dir {
        name: &'a str,
        children: Vec<Node<'a>>,
    },
}

/// `KERNEL.SYS` as the 11 bytes a directory entry stores.
pub fn short_name(name: &str) -> Result<[u8; 11], BootError> {
    let (base, extension) = name.split_once('.').unwrap_or((name, ""));
    let allowed =
        |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit() || b"_-~!#$%&'(){}^@`".contains(&c);
    if base.is_empty()
        || base.len() > 8
        || extension.len() > 3
        || !base.bytes().chain(extension.bytes()).all(allowed)
    {
        return Err(invalid(format!("{name} is not a valid DOS file name")));
    }
    let mut out = [b' '; 11];
    out[..base.len()].copy_from_slice(base.as_bytes());
    out[8..8 + extension.len()].copy_from_slice(extension.as_bytes());
    Ok(out)
}

fn entry(name: [u8; 11], attributes: u8, cluster: u32, size: u32, stamp: DosTimestamp) -> [u8; 32] {
    let mut entry = [0u8; DIR_ENTRY];
    entry[..11].copy_from_slice(&name);
    entry[11] = attributes;
    entry[14..16].copy_from_slice(&stamp.time.to_le_bytes());
    entry[16..18].copy_from_slice(&stamp.date.to_le_bytes());
    entry[18..20].copy_from_slice(&stamp.date.to_le_bytes());
    entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
    entry[22..24].copy_from_slice(&stamp.time.to_le_bytes());
    entry[24..26].copy_from_slice(&stamp.date.to_le_bytes());
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    entry[28..32].copy_from_slice(&size.to_le_bytes());
    entry
}

fn entry_cluster(entry: &[u8]) -> u32 {
    (u32::from(le16(entry, 20)) << 16) | u32::from(le16(entry, 26))
}

/// The first FAT copy, read and changed a sector at a time and written to
/// every copy on [`Fat::flush`].
struct Fat<'b> {
    bpb: &'b Bpb,
    sectors: BTreeMap<u64, Vec<u8>>,
    dirty: BTreeSet<u64>,
}

impl<'b> Fat<'b> {
    fn new(bpb: &'b Bpb) -> Self {
        Self {
            bpb,
            sectors: BTreeMap::new(),
            dirty: BTreeSet::new(),
        }
    }

    fn locate(&self, cluster: u32) -> (u64, usize) {
        let width = if self.bpb.kind == FatKind::Fat16 {
            2
        } else {
            4
        };
        let byte = u64::from(cluster) * width;
        (byte / SECTOR as u64, (byte % SECTOR as u64) as usize)
    }

    fn sector(&mut self, io: &mut dyn VolumeIo, index: u64) -> Result<&mut Vec<u8>, BootError> {
        let offset = self.bpb.fat_offset(0) + index * SECTOR as u64;
        match self.sectors.entry(index) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.into_mut()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let mut buffer = vec![0u8; SECTOR];
                io.read_at(offset, &mut buffer)?;
                Ok(entry.insert(buffer))
            }
        }
    }

    fn get(&mut self, io: &mut dyn VolumeIo, cluster: u32) -> Result<u32, BootError> {
        let (index, at) = self.locate(cluster);
        let kind = self.bpb.kind;
        let sector = self.sector(io, index)?;
        Ok(match kind {
            FatKind::Fat16 => u32::from(le16(sector, at)),
            FatKind::Fat32 => le32(sector, at) & 0x0fff_ffff,
        })
    }

    fn set(&mut self, io: &mut dyn VolumeIo, cluster: u32, value: u32) -> Result<(), BootError> {
        let (index, at) = self.locate(cluster);
        let kind = self.bpb.kind;
        let sector = self.sector(io, index)?;
        match kind {
            FatKind::Fat16 => sector[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes()),
            FatKind::Fat32 => {
                // The top four bits are reserved and kept.
                let kept = le32(sector, at) & 0xf000_0000;
                sector[at..at + 4].copy_from_slice(&(kept | (value & 0x0fff_ffff)).to_le_bytes());
            }
        }
        self.dirty.insert(index);
        Ok(())
    }

    /// The clusters of the chain that starts at `first`, bounded by `limit`.
    fn chain(
        &mut self,
        io: &mut dyn VolumeIo,
        first: u32,
        limit: u64,
    ) -> Result<Vec<u32>, BootError> {
        let mut clusters = Vec::new();
        let mut cluster = first;
        loop {
            if !self.bpb.is_cluster(cluster) || clusters.len() as u64 >= limit {
                return Err(invalid("a cluster chain on the volume is damaged"));
            }
            clusters.push(cluster);
            let next = self.get(io, cluster)?;
            if next >= self.bpb.kind.chain_end() {
                return Ok(clusters);
            }
            cluster = next;
        }
    }

    fn flush(&mut self, io: &mut dyn VolumeIo) -> Result<(), BootError> {
        for index in &self.dirty {
            let sector = &self.sectors[index];
            for copy in 0..self.bpb.fat_count {
                io.write_at(self.bpb.fat_offset(copy) + index * SECTOR as u64, sector)?;
            }
        }
        self.dirty.clear();
        Ok(())
    }
}

/// Writes nodes into a volume, allocating clusters upward from the start.
struct Writer<'b> {
    bpb: &'b Bpb,
    fat: Fat<'b>,
    next_free: u32,
    allocated: u32,
    last_allocated: u32,
    stamp: DosTimestamp,
}

impl Writer<'_> {
    /// Allocate and link enough clusters for `bytes` (at least one).
    fn allocate(&mut self, io: &mut dyn VolumeIo, bytes: u64) -> Result<Vec<u32>, BootError> {
        let count = bytes.div_ceil(self.bpb.cluster_bytes()).max(1);
        let mut clusters = Vec::new();
        while (clusters.len() as u64) < count {
            if !self.bpb.is_cluster(self.next_free) {
                return Err(invalid("the volume is full"));
            }
            if self.fat.get(io, self.next_free)? == 0 {
                clusters.push(self.next_free);
            }
            self.next_free += 1;
        }
        for pair in clusters.windows(2) {
            self.fat.set(io, pair[0], pair[1])?;
        }
        let last = clusters[clusters.len() - 1];
        self.fat.set(io, last, self.bpb.kind.end_of_chain())?;
        self.allocated += clusters.len() as u32;
        self.last_allocated = self.last_allocated.max(last);
        Ok(clusters)
    }

    /// Write `data` over `clusters`, padding the last sector with zeros.
    fn write_clusters(
        &self,
        io: &mut dyn VolumeIo,
        clusters: &[u32],
        data: &[u8],
    ) -> Result<(), BootError> {
        let cluster_bytes = self.bpb.cluster_bytes() as usize;
        let mut index = 0;
        let mut position = 0usize;
        while index < clusters.len() && position < data.len() {
            // Coalesce contiguous clusters into one write.
            let mut run = 1;
            while index + run < clusters.len()
                && clusters[index + run] == clusters[index] + run as u32
            {
                run += 1;
            }
            let end = data.len().min(position + run * cluster_bytes);
            let offset = self.bpb.cluster_offset(clusters[index]);
            let piece = &data[position..end];
            let whole = piece.len() / SECTOR * SECTOR;
            if whole > 0 {
                io.write_at(offset, &piece[..whole])?;
            }
            if whole < piece.len() {
                let mut tail = vec![0u8; SECTOR];
                tail[..piece.len() - whole].copy_from_slice(&piece[whole..]);
                io.write_at(offset + whole as u64, &tail)?;
            }
            position = end;
            index += run;
        }
        Ok(())
    }

    /// Write one node whose directory lives at `parent` (0 for the root) and
    /// return its directory entry.
    fn write_node(
        &mut self,
        io: &mut dyn VolumeIo,
        node: &Node<'_>,
        parent: u32,
    ) -> Result<[u8; 32], BootError> {
        match node {
            Node::File {
                name,
                data,
                attributes,
            } => {
                let size =
                    u32::try_from(data.len()).map_err(|_| invalid("file too large for FAT"))?;
                let first = if data.is_empty() {
                    0
                } else {
                    let clusters = self.allocate(io, data.len() as u64)?;
                    self.write_clusters(io, &clusters, data)?;
                    clusters[0]
                };
                Ok(entry(
                    short_name(name)?,
                    *attributes,
                    first,
                    size,
                    self.stamp,
                ))
            }
            Node::Dir { name, children } => {
                let bytes = (children.len() as u64 + 2) * DIR_ENTRY as u64;
                let clusters = self.allocate(io, bytes)?;
                let first = clusters[0];
                let mut table = vec![0u8; clusters.len() * self.bpb.cluster_bytes() as usize];
                table[..32].copy_from_slice(&entry(
                    *b".          ",
                    ATTR_DIRECTORY,
                    first,
                    0,
                    self.stamp,
                ));
                // ".." names the root as cluster 0, even on FAT32.
                let up = if parent == self.bpb.root_cluster {
                    0
                } else {
                    parent
                };
                table[32..64].copy_from_slice(&entry(
                    *b"..         ",
                    ATTR_DIRECTORY,
                    up,
                    0,
                    self.stamp,
                ));
                let mut seen = BTreeSet::new();
                for (slot, child) in children.iter().enumerate() {
                    let child_entry = self.write_node(io, child, first)?;
                    if !seen.insert(child_entry[..11].to_vec()) {
                        return Err(invalid(format!("{name} lists a name twice")));
                    }
                    let at = (slot + 2) * DIR_ENTRY;
                    table[at..at + DIR_ENTRY].copy_from_slice(&child_entry);
                }
                self.write_clusters(io, &clusters, &table)?;
                Ok(entry(
                    short_name(name)?,
                    ATTR_DIRECTORY,
                    first,
                    0,
                    self.stamp,
                ))
            }
        }
    }
}

/// The root directory as (offset, bytes) pieces: the fixed FAT16 region, or
/// the FAT32 root cluster chain.
fn root_pieces(
    io: &mut dyn VolumeIo,
    bpb: &Bpb,
    fat: &mut Fat<'_>,
) -> Result<Vec<(u64, Vec<u8>)>, BootError> {
    match bpb.kind {
        FatKind::Fat16 => {
            let mut region = vec![0u8; (bpb.root_sectors() * SECTOR as u64) as usize];
            io.read_at(bpb.root_offset(), &mut region)?;
            Ok(vec![(bpb.root_offset(), region)])
        }
        FatKind::Fat32 => {
            let limit = 65_536 * DIR_ENTRY as u64 / bpb.cluster_bytes() + 1;
            let mut pieces = Vec::new();
            for cluster in fat.chain(io, bpb.root_cluster, limit)? {
                let mut buffer = vec![0u8; bpb.cluster_bytes() as usize];
                io.read_at(bpb.cluster_offset(cluster), &mut buffer)?;
                pieces.push((bpb.cluster_offset(cluster), buffer));
            }
            Ok(pieces)
        }
    }
}

/// Whether a directory entry names a file or directory (not free, deleted,
/// a long-name part, or the volume label).
fn is_named(entry: &[u8]) -> bool {
    entry[0] != 0
        && entry[0] != 0xe5
        && entry[11] != ATTR_LONG_NAME
        && entry[11] & ATTR_VOLUME_ID == 0
}

/// Add `nodes` to the root directory of the volume. The volume must be
/// freshly formatted or at least hold none of these names.
pub fn write_tree(
    io: &mut dyn VolumeIo,
    nodes: &[Node<'_>],
    stamp: DosTimestamp,
) -> Result<Bpb, BootError> {
    let mut boot = vec![0u8; SECTOR];
    io.read_at(0, &mut boot)?;
    let bpb = Bpb::parse(&boot)?;
    let mut writer = Writer {
        bpb: &bpb,
        fat: Fat::new(&bpb),
        next_free: 2,
        allocated: 0,
        last_allocated: 0,
        stamp,
    };
    let mut pieces = root_pieces(io, &bpb, &mut writer.fat)?;
    let existing: BTreeSet<Vec<u8>> = pieces
        .iter()
        .flat_map(|(_, bytes)| bytes.chunks(DIR_ENTRY))
        .take_while(|entry| entry[0] != 0)
        .filter(|entry| is_named(entry))
        .map(|entry| entry[..11].to_vec())
        .collect();
    for node in nodes {
        let name = match node {
            Node::File { name, .. } | Node::Dir { name, .. } => name,
        };
        if existing.contains(short_name(name)?.as_slice()) {
            return Err(invalid(format!("{name} already exists on the volume")));
        }
    }
    let free_slots: Vec<(usize, usize)> = pieces
        .iter()
        .enumerate()
        .flat_map(|(piece, (_, bytes))| {
            bytes
                .chunks(DIR_ENTRY)
                .enumerate()
                .filter(|(_, entry)| entry[0] == 0 || entry[0] == 0xe5)
                .map(move |(slot, _)| (piece, slot))
        })
        .collect();
    if free_slots.len() < nodes.len() {
        return Err(invalid("the root directory is full"));
    }
    let mut seen = BTreeSet::new();
    let root = bpb.root_cluster;
    for (node, &(piece, slot)) in nodes.iter().zip(&free_slots) {
        let new_entry = writer.write_node(io, node, root)?;
        if !seen.insert(new_entry[..11].to_vec()) {
            return Err(invalid("the root directory lists a name twice"));
        }
        pieces[piece].1[slot * DIR_ENTRY..(slot + 1) * DIR_ENTRY].copy_from_slice(&new_entry);
    }
    // Data and directories first, then the chains, then the entries that
    // point at them.
    writer.fat.flush(io)?;
    let touched: BTreeSet<usize> = free_slots
        .iter()
        .take(nodes.len())
        .map(|(piece, _)| *piece)
        .collect();
    for piece in touched {
        let (offset, bytes) = &pieces[piece];
        io.write_at(*offset, bytes)?;
    }
    if bpb.kind == FatKind::Fat32 {
        update_fsinfo(io, &bpb, writer.allocated, writer.last_allocated)?;
    }
    Ok(bpb)
}

/// Keep the FAT32 free-cluster count and next-free hint truthful.
fn update_fsinfo(
    io: &mut dyn VolumeIo,
    bpb: &Bpb,
    allocated: u32,
    last: u32,
) -> Result<(), BootError> {
    if bpb.fsinfo_sector == 0 || bpb.fsinfo_sector >= bpb.reserved_sectors {
        return Ok(());
    }
    let offset = bpb.fsinfo_sector * SECTOR as u64;
    let mut sector = vec![0u8; SECTOR];
    io.read_at(offset, &mut sector)?;
    if le32(&sector, 0) != 0x4161_5252 || le32(&sector, 0x1e4) != 0x6141_7272 {
        return Ok(());
    }
    let free = le32(&sector, 0x1e8);
    if free != u32::MAX {
        let free = free.checked_sub(allocated).unwrap_or(u32::MAX);
        sector[0x1e8..0x1ec].copy_from_slice(&free.to_le_bytes());
    }
    if last != 0 {
        sector[0x1ec..0x1f0].copy_from_slice(&(last + 1).to_le_bytes());
    }
    io.write_at(offset, &sector)?;
    Ok(())
}

/// A file read back from the volume, with its directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundFile {
    pub attributes: u8,
    pub data: Vec<u8>,
}

/// Read the file at `path` (8.3 names, such as `["LOCALE", "EGA.CPX"]`)
/// through the FAT, as DOS would.
pub fn read_file(io: &mut dyn VolumeIo, path: &[&str]) -> Result<FoundFile, BootError> {
    let mut boot = vec![0u8; SECTOR];
    io.read_at(0, &mut boot)?;
    let bpb = Bpb::parse(&boot)?;
    let mut fat = Fat::new(&bpb);
    let mut directory: Vec<u8> = root_pieces(io, &bpb, &mut fat)?
        .into_iter()
        .flat_map(|(_, bytes)| bytes)
        .collect();
    let (last, parents) = path.split_last().ok_or_else(|| invalid("empty path"))?;
    let find = |directory: &[u8], name: &str| -> Result<[u8; 32], BootError> {
        let wanted = short_name(name)?;
        directory
            .chunks(DIR_ENTRY)
            .take_while(|entry| entry[0] != 0)
            .find(|entry| is_named(entry) && entry[..11] == wanted)
            .map(|entry| {
                let mut out = [0u8; 32];
                out.copy_from_slice(entry);
                out
            })
            .ok_or_else(|| invalid(format!("{name} is missing from the volume")))
    };
    for name in parents {
        let found = find(&directory, name)?;
        if found[11] & ATTR_DIRECTORY == 0 {
            return Err(invalid(format!("{name} is not a directory")));
        }
        let clusters = fat.chain(io, entry_cluster(&found), u64::from(bpb.clusters))?;
        directory = Vec::new();
        for cluster in clusters {
            let mut buffer = vec![0u8; bpb.cluster_bytes() as usize];
            io.read_at(bpb.cluster_offset(cluster), &mut buffer)?;
            directory.extend_from_slice(&buffer);
        }
    }
    let found = find(&directory, last)?;
    if found[11] & ATTR_DIRECTORY != 0 {
        return Err(invalid(format!("{last} is a directory")));
    }
    let size = u64::from(le32(&found, 28));
    let mut data = Vec::new();
    if size > 0 {
        let expected = size.div_ceil(bpb.cluster_bytes());
        let clusters = fat.chain(io, entry_cluster(&found), expected)?;
        if clusters.len() as u64 != expected {
            return Err(invalid(format!("{last} has a truncated cluster chain")));
        }
        for cluster in clusters {
            let mut buffer = vec![0u8; bpb.cluster_bytes() as usize];
            io.read_at(bpb.cluster_offset(cluster), &mut buffer)?;
            data.extend_from_slice(&buffer);
        }
        data.truncate(size as usize);
    }
    Ok(FoundFile {
        attributes: found[11],
        data,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A FAT16 or FAT32 volume of `sectors` sectors, formatted by the
    /// independent `fatfs` crate.
    pub(crate) fn formatted(sectors: u64, fat_type: fatfs::FatType, label: &[u8; 11]) -> Vec<u8> {
        let mut image = vec![0u8; sectors as usize * SECTOR];
        fatfs::format_volume(
            std::io::Cursor::new(&mut image[..]),
            fatfs::FormatVolumeOptions::new()
                .fat_type(fat_type)
                .volume_label(*label)
                .bytes_per_sector(512),
        )
        .expect("format test volume");
        image
    }

    pub(crate) fn read_with_fatfs(image: &mut [u8], path: &str) -> Vec<u8> {
        use std::io::Read;
        let fs = fatfs::FileSystem::new(std::io::Cursor::new(image), fatfs::FsOptions::new())
            .expect("fatfs mounts the volume");
        let mut file = fs.root_dir().open_file(path).expect("file exists");
        let mut data = Vec::new();
        file.read_to_end(&mut data).expect("read file");
        data
    }

    fn sample_tree(big: &[u8]) -> Vec<Node<'_>> {
        vec![
            Node::Dir {
                name: "LOCALE",
                children: vec![
                    Node::File {
                        name: "EGA.CPX",
                        data: &big[..7000],
                        attributes: ATTR_ARCHIVE,
                    },
                    Node::File {
                        name: "EMPTY",
                        data: &[],
                        attributes: ATTR_ARCHIVE,
                    },
                ],
            },
            Node::File {
                name: "KERNEL.SYS",
                data: big,
                attributes: ATTR_ARCHIVE | ATTR_HIDDEN | ATTR_SYSTEM,
            },
            Node::File {
                name: "AUTOEXEC.BAT",
                data: b"@echo off\r\n",
                attributes: ATTR_ARCHIVE,
            },
        ]
    }

    fn check_volume(sectors: u64, fat_type: fatfs::FatType, kind: FatKind) {
        let mut image = formatted(sectors, fat_type, b"FREEDOS    ");
        let big: Vec<u8> = (0..46_256u32).map(|i| (i * 7 + i / 300) as u8).collect();
        let stamp = DosTimestamp::from_unix(1_764_806_400);
        let bpb = write_tree(&mut image, &sample_tree(&big), stamp).expect("write files");
        assert_eq!(bpb.kind, kind);

        // An independent FAT implementation sees the same files.
        assert_eq!(read_with_fatfs(&mut image, "KERNEL.SYS"), big);
        assert_eq!(read_with_fatfs(&mut image, "LOCALE/EGA.CPX"), &big[..7000]);
        assert!(read_with_fatfs(&mut image, "LOCALE/EMPTY").is_empty());
        assert_eq!(
            read_with_fatfs(&mut image, "AUTOEXEC.BAT"),
            b"@echo off\r\n"
        );
        {
            let fs =
                fatfs::FileSystem::new(std::io::Cursor::new(&mut image), fatfs::FsOptions::new())
                    .expect("mount");
            let names: Vec<String> = fs
                .root_dir()
                .iter()
                .map(|e| e.expect("entry").short_file_name())
                .collect();
            assert_eq!(names, ["LOCALE", "KERNEL.SYS", "AUTOEXEC.BAT"]);
            let kernel = fs
                .root_dir()
                .iter()
                .map(|e| e.expect("entry"))
                .find(|e| e.short_file_name() == "KERNEL.SYS")
                .expect("kernel entry");
            assert!(kernel
                .attributes()
                .contains(fatfs::FileAttributes::HIDDEN | fatfs::FileAttributes::SYSTEM));
            let locale: Vec<String> = fs
                .root_dir()
                .open_dir("LOCALE")
                .expect("LOCALE")
                .iter()
                .map(|e| e.expect("entry").short_file_name())
                .collect();
            assert_eq!(locale, [".", "..", "EGA.CPX", "EMPTY"]);
            if kind == FatKind::Fat32 {
                // FSInfo stays truthful.
                let stats = fs.stats().expect("stats");
                let used = 1
                    + 1
                    + 46_256u32.div_ceil(stats.cluster_size())
                    + 7000u32.div_ceil(stats.cluster_size())
                    + 1;
                assert_eq!(stats.free_clusters(), stats.total_clusters() - used);
            }
        }

        // And so does this module's reader.
        let found = read_file(&mut image, &["KERNEL.SYS"]).expect("read back");
        assert_eq!(found.data, big);
        assert_eq!(found.attributes, ATTR_ARCHIVE | ATTR_HIDDEN | ATTR_SYSTEM);
        assert_eq!(
            read_file(&mut image, &["LOCALE", "EGA.CPX"])
                .expect("ega")
                .data,
            &big[..7000]
        );
        assert!(read_file(&mut image, &["CONFIG.SYS"]).is_err());

        // Adding the same names again is refused rather than duplicated.
        assert!(write_tree(&mut image, &sample_tree(&big), stamp).is_err());
    }

    #[test]
    fn files_land_on_fat16_as_an_independent_reader_sees_them() {
        // 64 MiB: FAT16 with 2 KiB clusters.
        check_volume(131_072, fatfs::FatType::Fat16, FatKind::Fat16);
    }

    #[test]
    fn files_land_on_fat32_as_an_independent_reader_sees_them() {
        // 80 MiB: FAT32 with 512-byte clusters.
        check_volume(163_840, fatfs::FatType::Fat32, FatKind::Fat32);
    }

    #[test]
    fn fat12_and_other_sector_sizes_are_refused() {
        let mut image = formatted(8192, fatfs::FatType::Fat12, b"SMALL      ");
        let nodes = [Node::File {
            name: "A.TXT",
            data: b"a",
            attributes: ATTR_ARCHIVE,
        }];
        assert!(write_tree(&mut image, &nodes, DosTimestamp::default()).is_err());
        let mut boot = formatted(131_072, fatfs::FatType::Fat16, b"X          ")[..SECTOR].to_vec();
        boot[0x0b..0x0d].copy_from_slice(&4096u16.to_le_bytes());
        assert!(Bpb::parse(&boot).is_err());
    }

    #[test]
    fn short_names_follow_dos_rules() {
        assert_eq!(&short_name("KERNEL.SYS").expect("valid"), b"KERNEL  SYS");
        assert_eq!(&short_name("LOCALE").expect("valid"), b"LOCALE     ");
        assert!(short_name("kernel.sys").is_err());
        assert!(short_name("TOOLONGNAME.SYS").is_err());
        assert!(short_name("A.LONG").is_err());
        assert!(short_name(".SYS").is_err());
    }

    #[test]
    fn timestamps_use_dos_fields() {
        // 2025-12-04 00:00:00 UTC.
        let stamp = DosTimestamp::from_unix(1_764_806_400);
        assert_eq!(stamp.date, ((2025 - 1980) << 9) | (12 << 5) | 4);
        assert_eq!(stamp.time, 0);
        let stamp = DosTimestamp::from_unix(1_764_806_400 + 13 * 3600 + 37 * 60 + 59);
        assert_eq!(stamp.time, (13 << 11) | (37 << 5) | 29);
        assert_eq!(DosTimestamp::from_unix(0).date, (1 << 5) | 1);
    }
}
