//! Bounded, read-only FAT12/16/32 reader.
//!
//! Upstream Rufus uses Syslinux's `libfat` for two jobs that Rufust needs
//! too: reading the FAT image an ISO carries for UEFI boot (`efi.img`, see
//! upstream `iso.c` `HasEfiImgBootLoaders` and `DumpFatDir`), and finding the
//! sectors of `ldlinux.sys` on a freshly formatted volume so Syslinux can be
//! patched to load it (`syslinux.c` `InstallSyslinux`). Every read goes
//! through a caller-supplied positional reader; directory sizes, chain
//! lengths, and nesting are bounded, and a malformed volume is an
//! `InvalidData` error rather than a guess.

use std::io;

/// Read exactly `buf.len()` bytes at a byte offset of the volume.
pub type ReadAt<'a> = dyn FnMut(u64, &mut [u8]) -> io::Result<()> + 'a;

const MAX_DIR_ENTRIES: usize = 65_536;
const MAX_DEPTH: usize = 16;
const MAX_WALK_ENTRIES: usize = 10_000;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

/// The geometry a FAT boot sector describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatVolume {
    pub kind: FatKind,
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub reserved_sectors: u32,
    pub fat_count: u32,
    pub fat_sectors: u32,
    pub root_entries: u32,
    pub total_sectors: u64,
    /// First cluster of the root directory (FAT32 only).
    pub root_cluster: u32,
    pub clusters: u32,
}

/// One directory entry, with its long name when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatEntry {
    pub name: String,
    /// The 8.3 name as stored, space padded, e.g. `LDLINUX SYS`.
    pub short_name: [u8; 11],
    pub is_dir: bool,
    pub cluster: u32,
    pub size: u32,
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

impl FatVolume {
    /// Parse a boot sector (at least 512 bytes).
    pub fn parse(boot: &[u8]) -> io::Result<Self> {
        if boot.len() < 512 {
            return Err(invalid("short FAT boot sector"));
        }
        let bytes_per_sector = u32::from(u16le(boot, 0x0b));
        let sectors_per_cluster = u32::from(boot[0x0d]);
        let reserved_sectors = u32::from(u16le(boot, 0x0e));
        let fat_count = u32::from(boot[0x10]);
        let root_entries = u32::from(u16le(boot, 0x11));
        let total16 = u64::from(u16le(boot, 0x13));
        let media = boot[0x15];
        let fat16_sectors = u32::from(u16le(boot, 0x16));
        let total32 = u64::from(u32le(boot, 0x20));
        if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096)
            || sectors_per_cluster == 0
            || !sectors_per_cluster.is_power_of_two()
            || reserved_sectors == 0
            || !(1..=2).contains(&fat_count)
            || (media != 0xf0 && media < 0xf8)
        {
            return Err(invalid("not a FAT volume"));
        }
        let fat_sectors = if fat16_sectors != 0 {
            fat16_sectors
        } else {
            u32le(boot, 0x24)
        };
        let total_sectors = if total16 != 0 { total16 } else { total32 };
        let root_sectors = u64::from((root_entries * 32).div_ceil(bytes_per_sector));
        let meta = u64::from(reserved_sectors)
            + u64::from(fat_count) * u64::from(fat_sectors)
            + root_sectors;
        if fat_sectors == 0 || total_sectors <= meta {
            return Err(invalid("FAT geometry is inconsistent"));
        }
        let clusters = (total_sectors - meta) / u64::from(sectors_per_cluster);
        let clusters = u32::try_from(clusters).map_err(|_| invalid("too many FAT clusters"))?;
        let kind = if clusters < 4085 {
            FatKind::Fat12
        } else if clusters < 65525 {
            FatKind::Fat16
        } else {
            FatKind::Fat32
        };
        let root_cluster = if kind == FatKind::Fat32 {
            if root_entries != 0 || fat16_sectors != 0 {
                return Err(invalid("FAT32 volume with a FAT16 layout"));
            }
            u32le(boot, 0x2c)
        } else {
            if root_entries == 0 {
                return Err(invalid("FAT12/16 volume without a root directory"));
            }
            0
        };
        // Every cluster needs an entry in each FAT.
        let entry_bits: u64 = match kind {
            FatKind::Fat12 => 12,
            FatKind::Fat16 => 16,
            FatKind::Fat32 => 32,
        };
        if (u64::from(clusters) + 2) * entry_bits
            > u64::from(fat_sectors) * u64::from(bytes_per_sector) * 8
        {
            return Err(invalid("FAT is too small for the volume"));
        }
        Ok(Self {
            kind,
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            fat_count,
            fat_sectors,
            root_entries,
            total_sectors,
            root_cluster,
            clusters,
        })
    }

    /// Read and parse the boot sector at offset 0 of `read`.
    pub fn open(read: &mut ReadAt<'_>) -> io::Result<Self> {
        let mut boot = [0u8; 512];
        read(0, &mut boot)?;
        Self::parse(&boot)
    }

    pub fn size_bytes(&self) -> u64 {
        self.total_sectors * u64::from(self.bytes_per_sector)
    }

    fn root_dir_sector(&self) -> u64 {
        u64::from(self.reserved_sectors) + u64::from(self.fat_count) * u64::from(self.fat_sectors)
    }

    pub fn first_data_sector(&self) -> u64 {
        self.root_dir_sector() + u64::from((self.root_entries * 32).div_ceil(self.bytes_per_sector))
    }

    fn cluster_bytes(&self) -> u64 {
        u64::from(self.sectors_per_cluster) * u64::from(self.bytes_per_sector)
    }

    fn valid_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster < self.clusters + 2
    }

    /// The first sector of a data cluster.
    pub fn cluster_sector(&self, cluster: u32) -> io::Result<u64> {
        if !self.valid_cluster(cluster) {
            return Err(invalid("cluster number out of range"));
        }
        Ok(self.first_data_sector() + u64::from(cluster - 2) * u64::from(self.sectors_per_cluster))
    }

    /// The cluster after `cluster`, or `None` at the end of the chain.
    fn next_cluster(&self, read: &mut ReadAt<'_>, cluster: u32) -> io::Result<Option<u32>> {
        let fat = u64::from(self.reserved_sectors) * u64::from(self.bytes_per_sector);
        let (next, end) = match self.kind {
            FatKind::Fat12 => {
                let at = u64::from(cluster) * 3 / 2;
                let mut pair = [0u8; 2];
                read(fat + at, &mut pair)?;
                let value = u16::from_le_bytes(pair);
                let value = if cluster & 1 == 1 {
                    value >> 4
                } else {
                    value & 0xfff
                };
                (u32::from(value), 0xff8)
            }
            FatKind::Fat16 => {
                let mut pair = [0u8; 2];
                read(fat + u64::from(cluster) * 2, &mut pair)?;
                (u32::from(u16::from_le_bytes(pair)), 0xfff8)
            }
            FatKind::Fat32 => {
                let mut quad = [0u8; 4];
                read(fat + u64::from(cluster) * 4, &mut quad)?;
                (u32::from_le_bytes(quad) & 0x0fff_ffff, 0x0fff_fff8)
            }
        };
        if next >= end {
            return Ok(None);
        }
        if !self.valid_cluster(next) {
            return Err(invalid("broken FAT cluster chain"));
        }
        Ok(Some(next))
    }

    /// The clusters of a chain, at most `limit` of them.
    pub fn chain(&self, read: &mut ReadAt<'_>, first: u32, limit: usize) -> io::Result<Vec<u32>> {
        let limit = limit.min(self.clusters as usize);
        let mut chain = Vec::new();
        let mut cluster = Some(first);
        while let Some(current) = cluster {
            if !self.valid_cluster(current) {
                return Err(invalid("broken FAT cluster chain"));
            }
            if chain.len() >= limit {
                return Err(invalid("FAT cluster chain is too long"));
            }
            chain.push(current);
            cluster = self.next_cluster(read, current)?;
        }
        Ok(chain)
    }

    /// The raw bytes of a directory: the fixed root of FAT12/16 when
    /// `cluster` is 0, else a cluster chain.
    fn directory_bytes(&self, read: &mut ReadAt<'_>, cluster: u32) -> io::Result<Vec<u8>> {
        let bps = u64::from(self.bytes_per_sector);
        if cluster == 0 && self.kind != FatKind::Fat32 {
            let mut bytes = vec![0u8; self.root_entries as usize * 32];
            read(self.root_dir_sector() * bps, &mut bytes)?;
            return Ok(bytes);
        }
        let first = if cluster == 0 {
            self.root_cluster
        } else {
            cluster
        };
        let max_clusters = (MAX_DIR_ENTRIES * 32).div_ceil(self.cluster_bytes() as usize);
        let chain = self.chain(read, first, max_clusters)?;
        let mut bytes = vec![0u8; chain.len() * self.cluster_bytes() as usize];
        for (index, cluster) in chain.iter().enumerate() {
            let at = index * self.cluster_bytes() as usize;
            let offset = self.cluster_sector(*cluster)? * bps;
            read(offset, &mut bytes[at..at + self.cluster_bytes() as usize])?;
        }
        Ok(bytes)
    }

    /// The entries of a directory (`cluster` 0 is the root), without `.`,
    /// `..`, deleted entries, and the volume label.
    pub fn read_dir(&self, read: &mut ReadAt<'_>, cluster: u32) -> io::Result<Vec<FatEntry>> {
        let bytes = self.directory_bytes(read, cluster)?;
        let mut entries = Vec::new();
        let mut long: Vec<(u8, [u16; 13])> = Vec::new();
        for raw in bytes.chunks_exact(32) {
            match raw[0] {
                0x00 => break,
                0xe5 => {
                    long.clear();
                    continue;
                }
                _ => {}
            }
            let attributes = raw[11];
            if attributes & 0x3f == 0x0f {
                let mut units = [0u16; 13];
                for (slot, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                    .into_iter()
                    .enumerate()
                {
                    units[slot] = u16le(raw, at);
                }
                long.push((raw[0] & 0x1f, units));
                continue;
            }
            let pending = std::mem::take(&mut long);
            if attributes & 0x08 != 0 {
                continue;
            }
            let mut short_name = [0u8; 11];
            short_name.copy_from_slice(&raw[..11]);
            if short_name[0] == 0x05 {
                short_name[0] = 0xe5;
            }
            if &short_name == b".          " || &short_name == b"..         " {
                continue;
            }
            let name = long_name(&pending).unwrap_or_else(|| short_display(&short_name, raw[12]));
            let high = if self.kind == FatKind::Fat32 {
                u32::from(u16le(raw, 20)) << 16
            } else {
                0
            };
            entries.push(FatEntry {
                name,
                short_name,
                is_dir: attributes & 0x10 != 0,
                cluster: high | u32::from(u16le(raw, 26)),
                size: u32le(raw, 28),
            });
        }
        Ok(entries)
    }

    /// Look up a `/`-separated path without regard to case.
    pub fn find(&self, read: &mut ReadAt<'_>, path: &str) -> io::Result<Option<FatEntry>> {
        let mut directory = 0u32;
        let mut found = None;
        let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        for (index, part) in parts.iter().enumerate() {
            let entries = self.read_dir(read, directory)?;
            let Some(entry) = entries.into_iter().find(|entry| {
                entry.name.eq_ignore_ascii_case(part)
                    || short_display(&entry.short_name, 0).eq_ignore_ascii_case(part)
            }) else {
                return Ok(None);
            };
            if index + 1 < parts.len() {
                if !entry.is_dir {
                    return Ok(None);
                }
                directory = entry.cluster;
            }
            found = Some(entry);
        }
        Ok(found)
    }

    /// The volume sectors holding a file's data, in file order.
    pub fn file_sectors(&self, read: &mut ReadAt<'_>, entry: &FatEntry) -> io::Result<Vec<u64>> {
        let bps = u64::from(self.bytes_per_sector);
        let wanted = u64::from(entry.size).div_ceil(bps);
        if wanted == 0 {
            return Ok(Vec::new());
        }
        let clusters = wanted.div_ceil(u64::from(self.sectors_per_cluster)) as usize;
        let chain = self.chain(read, entry.cluster, clusters + 1)?;
        let mut sectors = Vec::with_capacity(wanted as usize);
        for cluster in chain {
            let first = self.cluster_sector(cluster)?;
            for sector in first..first + u64::from(self.sectors_per_cluster) {
                if sectors.len() as u64 == wanted {
                    break;
                }
                sectors.push(sector);
            }
        }
        if (sectors.len() as u64) < wanted {
            return Err(invalid("file is shorter than its recorded size"));
        }
        Ok(sectors)
    }

    /// Read a whole file, at most `limit` bytes long.
    pub fn read_file(
        &self,
        read: &mut ReadAt<'_>,
        entry: &FatEntry,
        limit: u64,
    ) -> io::Result<Vec<u8>> {
        if entry.is_dir || u64::from(entry.size) > limit {
            return Err(invalid("not a readable file"));
        }
        let bps = u64::from(self.bytes_per_sector);
        let mut out = vec![0u8; entry.size as usize];
        for (index, sector) in self.file_sectors(read, entry)?.into_iter().enumerate() {
            let at = index * bps as usize;
            let end = (at + bps as usize).min(out.len());
            read(sector * bps, &mut out[at..end])?;
        }
        Ok(out)
    }

    /// Every file and directory below the root, as `(path, entry)` with
    /// `/` separators, directories before their contents.
    pub fn walk(&self, read: &mut ReadAt<'_>) -> io::Result<Vec<(String, FatEntry)>> {
        let mut out = Vec::new();
        let mut stack = vec![(0u32, String::new(), 0usize)];
        let mut seen = std::collections::HashSet::new();
        while let Some((cluster, prefix, depth)) = stack.pop() {
            if depth > MAX_DEPTH || !seen.insert(cluster) {
                return Err(invalid("FAT directory tree is too deep or loops"));
            }
            for entry in self.read_dir(read, cluster)? {
                if entry.name.is_empty()
                    || entry.name.contains(['/', '\\', '\0'])
                    || entry.name == "."
                    || entry.name == ".."
                {
                    return Err(invalid("unsafe file name in FAT volume"));
                }
                let path = if prefix.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{prefix}/{}", entry.name)
                };
                if entry.is_dir {
                    if entry.cluster == 0 {
                        return Err(invalid("FAT directory without clusters"));
                    }
                    stack.push((entry.cluster, path.clone(), depth + 1));
                }
                out.push((path, entry));
                if out.len() > MAX_WALK_ENTRIES {
                    return Err(invalid("too many files in FAT volume"));
                }
            }
        }
        Ok(out)
    }
}

fn long_name(parts: &[(u8, [u16; 13])]) -> Option<String> {
    if parts.is_empty() {
        return None;
    }
    let mut ordered: Vec<&(u8, [u16; 13])> = parts.iter().collect();
    ordered.sort_by_key(|(order, _)| *order);
    if ordered
        .iter()
        .enumerate()
        .any(|(index, (order, _))| usize::from(*order) != index + 1)
    {
        return None;
    }
    let units: Vec<u16> = ordered
        .iter()
        .flat_map(|(_, units)| units.iter().copied())
        .take_while(|unit| *unit != 0 && *unit != 0xffff)
        .collect();
    let name = String::from_utf16(&units).ok()?;
    (!name.is_empty()).then_some(name)
}

/// `NAME    EXT` -> `NAME.EXT`, honoring the lower-case flags.
fn short_display(short: &[u8; 11], flags: u8) -> String {
    let part = |bytes: &[u8], lower: bool| {
        let text: String = bytes
            .iter()
            .map(|&b| char::from(b))
            .collect::<String>()
            .trim_end()
            .to_owned();
        if lower {
            text.to_ascii_lowercase()
        } else {
            text
        }
    };
    let base = part(&short[..8], flags & 0x08 != 0);
    let ext = part(&short[8..], flags & 0x10 != 0);
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

#[cfg(any(test, feature = "fixtures"))]
#[doc(hidden)]
pub mod fixture {
    //! A builder for small, valid FAT images with 8.3 names.

    use super::FatKind;

    const BPS: usize = 512;

    struct Node {
        name: [u8; 11],
        data: Option<Vec<u8>>,
        children: Vec<Node>,
        cluster: u32,
    }

    fn short(name: &str) -> [u8; 11] {
        let upper = name.to_ascii_uppercase();
        let (base, ext) = upper.split_once('.').unwrap_or((&upper, ""));
        assert!(
            base.len() <= 8 && ext.len() <= 3,
            "fixture names must be 8.3: {name}"
        );
        let mut out = [b' '; 11];
        out[..base.len()].copy_from_slice(base.as_bytes());
        out[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
        out
    }

    fn insert(root: &mut Vec<Node>, path: &str, data: &[u8]) {
        let mut level = root;
        let parts: Vec<&str> = path.split('/').collect();
        for (index, part) in parts.iter().enumerate() {
            let name = short(part);
            let last = index + 1 == parts.len();
            let position = match level.iter().position(|node| node.name == name) {
                Some(position) => position,
                None => {
                    level.push(Node {
                        name,
                        data: last.then(|| data.to_vec()),
                        children: Vec::new(),
                        cluster: 0,
                    });
                    level.len() - 1
                }
            };
            level = &mut level[position].children;
        }
    }

    /// The total sectors used for each kind; FAT32 needs 65525 clusters.
    fn geometry(kind: FatKind) -> (usize, usize, usize) {
        // (total sectors, reserved sectors, root entries)
        match kind {
            FatKind::Fat12 => (4000, 1, 512),
            FatKind::Fat16 => (9000, 1, 512),
            FatKind::Fat32 => (67_000, 32, 0),
        }
    }

    /// A FAT image, one sector per cluster, with `files` laid out
    /// contiguously in order. Directories are created as needed.
    pub fn image(kind: FatKind, label: &[u8; 11], files: &[(&str, &[u8])]) -> Vec<u8> {
        let (total, reserved, root_entries) = geometry(kind);
        let entry_bits = match kind {
            FatKind::Fat12 => 12,
            FatKind::Fat16 => 16,
            FatKind::Fat32 => 32,
        };
        let root_sectors = root_entries * 32 / BPS;
        let mut fat_sectors = 1;
        loop {
            let clusters = total - reserved - 2 * fat_sectors - root_sectors;
            if (clusters + 2) * entry_bits <= fat_sectors * BPS * 8 {
                break;
            }
            fat_sectors += 1;
        }
        let data_start = reserved + 2 * fat_sectors + root_sectors;
        let mut image = vec![0u8; total * BPS];
        let b = &mut image[..BPS];
        b[0..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"mkfs.fat");
        b[0x0b..0x0d].copy_from_slice(&(BPS as u16).to_le_bytes());
        b[0x0d] = 1;
        b[0x0e..0x10].copy_from_slice(&(reserved as u16).to_le_bytes());
        b[0x10] = 2;
        b[0x11..0x13].copy_from_slice(&(root_entries as u16).to_le_bytes());
        b[0x15] = 0xf8;
        b[0x18..0x1a].copy_from_slice(&32u16.to_le_bytes());
        b[0x1a..0x1c].copy_from_slice(&64u16.to_le_bytes());
        if kind == FatKind::Fat32 {
            b[0x20..0x24].copy_from_slice(&(total as u32).to_le_bytes());
            b[0x24..0x28].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
            b[0x2c..0x30].copy_from_slice(&2u32.to_le_bytes());
            b[0x30..0x32].copy_from_slice(&1u16.to_le_bytes());
            b[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
            b[0x40] = 0x80;
            b[0x42] = 0x29;
            b[0x43..0x47].copy_from_slice(&0x1234_5678u32.to_le_bytes());
            b[0x47..0x52].copy_from_slice(label);
            b[0x52..0x5a].copy_from_slice(b"FAT32   ");
        } else {
            b[0x13..0x15].copy_from_slice(&(total as u16).to_le_bytes());
            b[0x16..0x18].copy_from_slice(&(fat_sectors as u16).to_le_bytes());
            b[0x24] = 0x80;
            b[0x26] = 0x29;
            b[0x27..0x2b].copy_from_slice(&0x1234_5678u32.to_le_bytes());
            b[0x2b..0x36].copy_from_slice(label);
            b[0x36..0x3e].copy_from_slice(if kind == FatKind::Fat12 {
                b"FAT12   "
            } else {
                b"FAT16   "
            });
        }
        b[0x1fe] = 0x55;
        b[0x1ff] = 0xaa;

        let mut tree = Vec::new();
        for (path, data) in files {
            insert(&mut tree, path, data);
        }
        let mut fat = vec![0u32; total];
        fat[0] = 0x0fff_fff8;
        fat[1] = 0x0fff_ffff;
        let mut next = 2u32;
        let mut allocate = |count: usize, fat: &mut Vec<u32>| -> u32 {
            let first = next;
            for index in 0..count.max(1) {
                let cluster = first as usize + index;
                fat[cluster] = if index + 1 == count.max(1) {
                    0x0fff_ffff
                } else {
                    cluster as u32 + 1
                };
            }
            next += count.max(1) as u32;
            first
        };
        let root_cluster = if kind == FatKind::Fat32 {
            allocate(16, &mut fat)
        } else {
            0
        };

        fn assign(
            nodes: &mut [Node],
            fat: &mut Vec<u32>,
            allocate: &mut dyn FnMut(usize, &mut Vec<u32>) -> u32,
        ) {
            for node in nodes.iter_mut() {
                let clusters = match &node.data {
                    Some(data) => data.len().div_ceil(BPS),
                    None => (node.children.len() + 2) * 32 / BPS + 1,
                };
                node.cluster = if node.data.as_ref().is_some_and(|data| data.is_empty()) {
                    0
                } else {
                    allocate(clusters, fat)
                };
                assign(&mut node.children, fat, allocate);
            }
        }
        assign(&mut tree, &mut fat, &mut allocate);

        let cluster_at = |cluster: u32| (data_start + cluster as usize - 2) * BPS;
        fn entry(name: &[u8; 11], dir: bool, cluster: u32, size: u32) -> [u8; 32] {
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(name);
            e[11] = if dir { 0x10 } else { 0x20 };
            e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
            e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
            e[28..32].copy_from_slice(&size.to_le_bytes());
            e
        }
        fn write_dir(
            image: &mut [u8],
            at: usize,
            nodes: &[Node],
            parent: Option<(u32, u32)>,
            cluster_at: &dyn Fn(u32) -> usize,
        ) {
            let mut offset = at;
            if let Some((own, up)) = parent {
                image[offset..offset + 32].copy_from_slice(&entry(b".          ", true, own, 0));
                image[offset + 32..offset + 64].copy_from_slice(&entry(
                    b"..         ",
                    true,
                    up,
                    0,
                ));
                offset += 64;
            }
            for node in nodes {
                let size = node.data.as_ref().map_or(0, |data| data.len() as u32);
                image[offset..offset + 32].copy_from_slice(&entry(
                    &node.name,
                    node.data.is_none(),
                    node.cluster,
                    size,
                ));
                offset += 32;
            }
            for node in nodes {
                match &node.data {
                    Some(data) if !data.is_empty() => {
                        let at = cluster_at(node.cluster);
                        image[at..at + data.len()].copy_from_slice(data);
                    }
                    Some(_) => {}
                    None => {
                        let own = node.cluster;
                        let up = parent.map_or(0, |(own, _)| own);
                        write_dir(
                            image,
                            cluster_at(own),
                            &node.children,
                            Some((own, up)),
                            cluster_at,
                        );
                    }
                }
            }
        }
        // The volume label entry first, as mkfs writes it.
        let root_at = if kind == FatKind::Fat32 {
            cluster_at(root_cluster)
        } else {
            (reserved + 2 * fat_sectors) * BPS
        };
        let mut label_entry = [0u8; 32];
        label_entry[..11].copy_from_slice(label);
        label_entry[11] = 0x08;
        image[root_at..root_at + 32].copy_from_slice(&label_entry);
        // Root entries start after the label; FAT32 children see 0 as "root".
        let root_nodes_at = root_at + 32;
        write_dir(&mut image, root_nodes_at, &tree, None, &cluster_at);
        // Children of the root point their ".." at cluster 0.
        for copy in 0..2 {
            let base = (reserved + copy * fat_sectors) * BPS;
            for (cluster, value) in fat.iter().enumerate().take(next as usize) {
                match kind {
                    FatKind::Fat12 => {
                        let at = base + cluster * 3 / 2;
                        let value = (*value & 0xfff) as u16;
                        let current = u16::from_le_bytes([image[at], image[at + 1]]);
                        let merged = if cluster & 1 == 1 {
                            (current & 0x000f) | (value << 4)
                        } else {
                            (current & 0xf000) | value
                        };
                        image[at..at + 2].copy_from_slice(&merged.to_le_bytes());
                    }
                    FatKind::Fat16 => {
                        let at = base + cluster * 2;
                        image[at..at + 2]
                            .copy_from_slice(&((*value & 0xffff) as u16).to_le_bytes());
                    }
                    FatKind::Fat32 => {
                        let at = base + cluster * 4;
                        image[at..at + 4].copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
        }
        image
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::image;
    use super::*;

    fn reader(bytes: &[u8]) -> impl FnMut(u64, &mut [u8]) -> io::Result<()> + '_ {
        move |offset, buf| {
            let start = offset as usize;
            let end = start
                .checked_add(buf.len())
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "past the end"))?;
            buf.copy_from_slice(&bytes[start..end]);
            Ok(())
        }
    }

    #[test]
    fn every_fat_kind_lists_and_reads_nested_files() {
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        for kind in [FatKind::Fat12, FatKind::Fat16, FatKind::Fat32] {
            let bytes = image(
                kind,
                b"EFIBOOT    ",
                &[
                    ("EFI/BOOT/BOOTX64.EFI", &big),
                    ("EFI/BOOT/GRUB.CFG", b"search --label X\n"),
                    ("README.TXT", b""),
                ],
            );
            let mut read = reader(&bytes);
            let volume = FatVolume::open(&mut read).expect("volume");
            assert_eq!(volume.kind, kind);
            let entry = volume
                .find(&mut read, "efi/boot/bootx64.efi")
                .expect("lookup")
                .expect("loader");
            assert_eq!(entry.size, 5000);
            assert_eq!(
                volume.read_file(&mut read, &entry, 1 << 20).expect("read"),
                big
            );
            let walked: Vec<String> = volume
                .walk(&mut read)
                .expect("walk")
                .into_iter()
                .map(|(path, _)| path)
                .collect();
            assert!(
                walked.contains(&"EFI/BOOT/GRUB.CFG".to_owned()),
                "{walked:?}"
            );
            assert!(walked.contains(&"README.TXT".to_owned()));
            assert!(volume
                .find(&mut read, "efi/missing")
                .expect("lookup")
                .is_none());
        }
    }

    #[test]
    fn file_sectors_follow_the_cluster_chain() {
        let data = vec![7u8; 3 * 512 + 1];
        let bytes = image(FatKind::Fat32, b"NO NAME    ", &[("LDLINUX.SYS", &data)]);
        let mut read = reader(&bytes);
        let volume = FatVolume::open(&mut read).expect("volume");
        let entry = volume
            .find(&mut read, "LDLINUX.SYS")
            .expect("find")
            .expect("file");
        assert_eq!(&entry.short_name, b"LDLINUX SYS");
        let sectors = volume.file_sectors(&mut read, &entry).expect("sectors");
        assert_eq!(sectors.len(), 4);
        for pair in sectors.windows(2) {
            assert_eq!(pair[1], pair[0] + 1);
        }
        assert_eq!(&bytes[sectors[0] as usize * 512..][..512], &data[..512]);
    }

    #[test]
    fn long_names_and_lower_case_flags_are_decoded() {
        let mut bytes = image(FatKind::Fat16, b"NO NAME    ", &[("A.TXT", b"x")]);
        let volume = {
            let mut read = reader(&bytes);
            FatVolume::open(&mut read).expect("volume")
        };
        let root = volume.root_dir_sector() as usize * 512;
        // Turn the label slot into one long-name entry for the next entry.
        let short = *b"A       TXT";
        let checksum = short
            .iter()
            .fold(0u8, |sum, b| sum.rotate_right(1).wrapping_add(*b));
        let mut lfn = [0xffu8; 32];
        lfn[0] = 0x41;
        lfn[11] = 0x0f;
        lfn[12] = 0;
        lfn[13] = checksum;
        lfn[26] = 0;
        lfn[27] = 0;
        let name: Vec<u16> = "bootx64.efi".encode_utf16().chain([0]).collect();
        let slots = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        for (index, unit) in name.iter().enumerate() {
            lfn[slots[index]..slots[index] + 2].copy_from_slice(&unit.to_le_bytes());
        }
        bytes[root..root + 32].copy_from_slice(&lfn);
        let entries = volume.read_dir(&mut reader(&bytes), 0).expect("root");
        assert_eq!(entries[0].name, "bootx64.efi");
        // An 8.3 entry with the "lower case" flags.
        bytes[root + 32 + 12] = 0x18;
        bytes[root] = 0xe5;
        let mut read = reader(&bytes);
        let entries = volume.read_dir(&mut read, 0).expect("root");
        assert_eq!(entries[0].name, "a.txt");
    }

    #[test]
    fn malformed_volumes_are_refused() {
        assert!(FatVolume::parse(&[0u8; 512]).is_err());
        let mut bytes = image(FatKind::Fat16, b"NO NAME    ", &[("A.TXT", b"x")]);
        // A chain that loops back on itself.
        let fat = 512;
        let first = {
            let mut read = reader(&bytes);
            let volume = FatVolume::open(&mut read).expect("volume");
            volume
                .find(&mut read, "A.TXT")
                .expect("find")
                .expect("file")
                .cluster as usize
        };
        bytes[fat + first * 2..fat + first * 2 + 2].copy_from_slice(&(first as u16).to_le_bytes());
        let mut read = reader(&bytes);
        let volume = FatVolume::open(&mut read).expect("volume");
        assert!(volume.chain(&mut read, first as u32, 1000).is_err());
    }
}
