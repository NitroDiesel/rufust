//! BIOS boot support shared by every disk engine that partitions an MBR
//! disk: upstream's Rufus MBR, and the partition layout of "Add fixes for old
//! BIOSes (extra partition, align, etc.)".
//!
//! Upstream references: `CreatePartition` in `src/drive.c` (the offsets and
//! the "BIOS Compatibility" partition), `WriteMBR` in `src/format.c` (the
//! boot-flag byte, `use_rufus_mbr`, and `write_rufus_mbr`),
//! `write_rufus_mbr`/`write_bootmark` in `src/ms-sys/br.c`, and the MBR source
//! in `res/mbr/mbr.S`.
//!
//! The engines own their disk access; this module only does the arithmetic
//! and the byte patching, so Linux and Windows write the same bytes.
//!
//! # The Rufus MBR and its BIOS ID
//!
//! The 440 bytes of boot code in [`MBR_RUFUS`] never change. The BIOS drive
//! ID is the *boot-flag byte of the first partition entry* (offset
//! [`BIOS_ID_OFFSET`], `0x1be`): the code reads it at run time as
//! `partition_table`, boots the partition's boot record with that drive number
//! in `DL`, and installs an INT 13h override that swaps drive `0x80` with it.
//! Upstream's `WriteMBR` sets it to `0x80`, or to `0x81` when
//! `needs_masquerading` (`HAS_WINPE(img_report) && !img_report.uses_minint`):
//! a Windows XP-era PE image (`ntdetect.com`, `setupldr.bin`, and
//! `txtsetup.sif` under `/i386`, `/amd64`, or `/minint`) whose
//! `txtsetup.sif` does not pass `/minint`. Such an image has no `bootmgr`, and
//! none of the media Rufust builds is one, so every engine here passes
//! `false`. Linux does not read a partition table whose boot flag is neither
//! `0x00` nor `0x80`, which is what the `0x81` costs there.

use rufust_core::plan::FileSystem;

use crate::BootError;

/// The boot flag, and so BIOS drive, of an ordinary bootable drive.
pub const BIOS_ID_DEFAULT: u8 = 0x80;
/// What upstream writes when the media needs to masquerade as a second disk.
pub const BIOS_ID_MASQUERADED: u8 = 0x81;

/// Upstream's Rufus MBR: the first 440 bytes of `res/mbr/mbr.S` as built into
/// `src/ms-sys/inc/mbr_rufus.h` (GPL-3.0-or-later, © Pete Batard).
pub const MBR_RUFUS: &[u8] = include_bytes!("../assets/ms-sys/mbr_rufus_0x0.bin");

/// Where the disk signature and partition table begin; boot code ends here.
pub const BOOT_CODE_LEN: usize = 0x1b8;
/// The first partition entry's boot-flag byte, which holds the BIOS ID.
pub const BIOS_ID_OFFSET: usize = 0x1be;
/// A table entry is 16 bytes; an MBR has four.
pub const ENTRY_LEN: usize = 16;
pub const ENTRIES: usize = 4;
/// The first entry's partition type and LBA fields.
const ENTRY_TYPE: usize = 4;
const ENTRY_LENGTH: usize = 12;

/// `RUFUS_EXTRA_PARTITION_TYPE` of upstream `src/drive.h`.
pub const EXTRA_PARTITION_TYPE: u8 = 0xea;
/// Name upstream gives the extra partition ("BIOS Compatibility").
pub const COMPAT_PARTITION_NAME: &str = "BIOS Compatibility";
/// Sectors per track when nothing better is known: what Windows reports for
/// USB flash drives, and what BIOSes translate to.
pub const DEFAULT_SECTORS_PER_TRACK: u32 = 63;
/// Room the data partition of Windows installer media needs at least.
pub const WINDOWS_MEDIA_MIN_DATA: u64 = 64 * 1024 * 1024;
/// The size of the embedded `uefi-ntfs.img` (`res/uefi/uefi-ntfs.img`).
pub const UEFI_NTFS_IMAGE_BYTES: u64 = 1024 * 1024;
const MIB: u64 = 1024 * 1024;

fn check_sector(sector: &[u8]) -> Result<(), BootError> {
    if sector.len() < 512 || sector.len() % 512 != 0 {
        return Err(BootError::Invalid(
            "the MBR buffer is not a whole number of 512-byte blocks".into(),
        ));
    }
    Ok(())
}

/// Upstream `write_bootmark`: the `55 AA` signature at the end of every
/// 512 bytes, which large-sector disks need at each logical block of 512.
pub fn write_boot_marks(sector: &mut [u8]) {
    for end in (0x200..=sector.len()).step_by(0x200) {
        sector[end - 2] = 0x55;
        sector[end - 1] = 0xaa;
    }
}

/// Install upstream's Rufus MBR in sector 0 (`sector` holds the whole first
/// sector as read from the disk), keeping the disk signature and partition
/// table, and set the first partition's boot flag as `WriteMBR` does:
/// [`BIOS_ID_MASQUERADED`] when the media `needs_masquerading`, otherwise
/// [`BIOS_ID_DEFAULT`].
///
/// Upstream sets the byte and then calls `write_rufus_mbr`; the result is the
/// same bytes. The first partition must exist: the code boots it.
pub fn install_rufus_mbr(sector: &mut [u8], needs_masquerading: bool) -> Result<(), BootError> {
    check_sector(sector)?;
    let entry = &sector[BIOS_ID_OFFSET..BIOS_ID_OFFSET + ENTRY_LEN];
    if entry[ENTRY_TYPE] == 0
        || u32::from_le_bytes([
            entry[ENTRY_LENGTH],
            entry[ENTRY_LENGTH + 1],
            entry[ENTRY_LENGTH + 2],
            entry[ENTRY_LENGTH + 3],
        ]) == 0
    {
        return Err(BootError::Invalid(
            "the disk has no first MBR partition for the Rufus MBR to boot".into(),
        ));
    }
    sector[..MBR_RUFUS.len()].copy_from_slice(MBR_RUFUS);
    sector[BIOS_ID_OFFSET] = if needs_masquerading {
        BIOS_ID_MASQUERADED
    } else {
        BIOS_ID_DEFAULT
    };
    write_boot_marks(sector);
    Ok(())
}

/// Whether this sector 0 holds the Rufus MBR and which BIOS ID it carries
/// (upstream `is_rufus_mbr`, plus the ID byte).
pub fn rufus_mbr_id(sector: &[u8]) -> Option<u8> {
    (sector.len() >= 512
        && sector[..MBR_RUFUS.len()] == *MBR_RUFUS
        && sector[0x1fe..0x200] == [0x55, 0xaa])
    .then_some(sector[BIOS_ID_OFFSET])
}

/// The disk's translation geometry, which upstream aligns the old-BIOS layout
/// to (`SelectedDrive.SectorsPerTrack` times its sector size).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub sector_size: u32,
    pub sectors_per_track: u32,
}

impl Geometry {
    /// A geometry from what the platform reports; nothing reported (0) means
    /// [`DEFAULT_SECTORS_PER_TRACK`].
    pub fn new(sector_size: u32, sectors_per_track: u32) -> Self {
        Self {
            sector_size: sector_size.max(512),
            sectors_per_track: if sectors_per_track == 0 {
                DEFAULT_SECTORS_PER_TRACK
            } else {
                sectors_per_track
            },
        }
    }

    pub fn bytes_per_track(self) -> u64 {
        u64::from(self.sectors_per_track) * u64::from(self.sector_size)
    }
}

/// A byte range of the disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Extent {
    pub offset: u64,
    pub size: u64,
}

impl Extent {
    pub fn end(self) -> u64 {
        self.offset + self.size
    }
}

/// The partitions of an MBR disk made with the old-BIOS fixes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OldBiosLayout {
    /// The main data partition, which starts after two tracks.
    pub main: Extent,
    /// The 1 MiB-rounded UEFI:NTFS partition, when the media needs one.
    pub uefi_ntfs: Option<Extent>,
    /// The one-track "BIOS Compatibility" partition (type 0xEA), added only
    /// when there is no UEFI:NTFS partition: upstream's extra-partition
    /// choice is `ESP`, else `UEFI:NTFS`, else `BIOS Compatibility`.
    pub compat: Option<Extent>,
}

fn ceiling_align(value: u64, to: u64) -> u64 {
    value.div_ceil(to) * to
}

fn floor_align(value: u64, to: u64) -> u64 {
    value / to * to
}

/// The cluster size Rufus's drive properties list as "(Default)" for a file
/// system on a disk of this size: `SetClusterSizes` and the tables above it in
/// `src/rufus.c`. The combo box carries that size as the entry's data, so it
/// is the `ClusterSize` that `CreatePartition` aligns to when the user has not
/// picked another one. `0` is upstream's "no default" (the file system is not
/// offered); UDF and ext use `1`.
pub fn default_cluster_size(filesystem: FileSystem, disk_size: u64, sector_size: u32) -> u32 {
    const KB: u64 = 1024;
    const GB: u64 = 1024 * MIB;
    const TB: u64 = 1024 * GB;
    // FAT32 steps up slightly above each power of two (`FAT32_CLUSTER_THRESHOLD`).
    const FAT32_THRESHOLD: f32 = 1.011;
    let below = |limit: u64| (disk_size as f32) < limit as f32 * FAT32_THRESHOLD;
    let default = match filesystem {
        FileSystem::Fat => {
            // FAT16, below 4 GB: 16 bytes per MB of the next power of two.
            (disk_size < 4 * GB)
                .then(|| {
                    (5..=12u32)
                        .map(|shift| 1u64 << shift)
                        .find(|megabytes| disk_size < megabytes * MIB)
                })
                .flatten()
                .map_or(0, |megabytes| (16 * megabytes) as u32)
        }
        FileSystem::Fat32 => {
            if (32 * MIB..2 * TB).contains(&disk_size) {
                let mut default = 0;
                if let Some(megabytes) = (5..=15u32)
                    .map(|shift| 1u64 << shift)
                    .find(|megabytes| below(megabytes * MIB))
                {
                    default = 8 * megabytes as u32;
                }
                // 256 MB to 32 GB do not follow that rule.
                if (256 * MIB..32 * GB).contains(&disk_size) {
                    if let Some(gigabytes) = [8u64, 16, 32].into_iter().find(|g| below(g * GB)) {
                        default = (gigabytes / 2 * KB) as u32;
                    }
                }
                if disk_size >= 32 * GB {
                    default = 0x8000;
                }
                default
            } else {
                0
            }
        }
        FileSystem::Ntfs => (4..=8u32)
            .map(|shift| 1u64 << shift)
            .find(|terabytes| disk_size < terabytes * TB)
            .map_or(0, |terabytes| (terabytes / 4 * KB) as u32),
        FileSystem::ExFat => {
            if disk_size < 256 * MIB {
                4096
            } else if disk_size < 32 * GB {
                32 * 1024
            } else {
                128 * 1024
            }
        }
        FileSystem::Udf | FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 => 1,
        FileSystem::Refs => {
            if disk_size < 16 * TB {
                4096
            } else {
                64 * 1024
            }
        }
    };
    // "Remove all cluster sizes that are below the sector size", and move a
    // default that way to the smallest one left.
    if default > 1 && default < sector_size {
        sector_size
    } else {
        default
    }
}

/// The cluster size `CreatePartition` aligns to: the one chosen, or else the
/// default the drive properties show, or 512 when there is none
/// (`if (ClusterSize == 0) ClusterSize = 0x200`).
///
/// Using 512 for a default of 4096 is what makes Windows' NTFS formatter
/// refuse the partition: it reports `FCC_ALIGNMENT_VIOLATION`, "Partition
/// start offset is not aligned to the cluster size".
pub fn effective_cluster_size(
    filesystem: FileSystem,
    chosen: Option<u32>,
    disk_size: u64,
    sector_size: u32,
) -> u32 {
    match chosen.unwrap_or_else(|| default_cluster_size(filesystem, disk_size, sector_size)) {
        0 => 0x200,
        size => size,
    }
}

/// Upstream's arithmetic for the MBR partitions when "Add fixes for old
/// BIOSes" is checked (`CreatePartition`, `src/drive.c`):
///
/// * the main partition starts at `CEILING_ALIGN(bytes_per_track,
///   ClusterSize) * 2`, where `ClusterSize` is the cluster size of the file
///   system in the drive properties, [`effective_cluster_size`] (`None` here
///   counts as 512 bytes, upstream's fallback);
/// * the extra partition is aligned to a track: one track for the
///   compatibility partition, the UEFI:NTFS image rounded up to a whole
///   number of tracks for UEFI:NTFS, placed with
///   `FLOOR_ALIGN(end - size, bytes_per_track)` from the end of the disk;
/// * the main partition then fills the space between, floored to a track and,
///   when the cluster size is a multiple of the sector size, to a cluster.
///
/// Upstream's MBR layout never reserves space at the end of the disk.
pub fn old_bios_layout(
    disk_size: u64,
    geometry: Geometry,
    cluster_size: Option<u32>,
    uefi_ntfs: bool,
) -> Result<OldBiosLayout, BootError> {
    old_bios_layout_for(
        disk_size,
        geometry,
        cluster_size,
        uefi_ntfs,
        WINDOWS_MEDIA_MIN_DATA,
    )
}

/// [`old_bios_layout`] for media whose data partition may be smaller than
/// Windows installer media's: at least `min_data` bytes must be left for it.
pub fn old_bios_layout_for(
    disk_size: u64,
    geometry: Geometry,
    cluster_size: Option<u32>,
    uefi_ntfs: bool,
    min_data: u64,
) -> Result<OldBiosLayout, BootError> {
    let sector = u64::from(geometry.sector_size);
    if disk_size / sector > u64::from(u32::MAX) {
        return Err(BootError::Incompatible(
            "MBR cannot address a disk this large; choose GPT".into(),
        ));
    }
    let track = geometry.bytes_per_track();
    let cluster = u64::from(cluster_size.unwrap_or(0x200).max(1));
    let main_offset = ceiling_align(track, cluster) * 2;

    let (extra_size, kind) = if uefi_ntfs {
        (ceiling_align(UEFI_NTFS_IMAGE_BYTES, track), true)
    } else {
        (track, false)
    };
    let extra_offset = floor_align(disk_size.saturating_sub(extra_size), track);
    let mut main_size = extra_offset.saturating_sub(main_offset);
    main_size = floor_align(main_size, track);
    if cluster % sector == 0 {
        main_size = floor_align(main_size, cluster);
    }
    if main_size < min_data {
        return Err(BootError::Incompatible(
            "the device is too small for this media with the old-BIOS fixes".into(),
        ));
    }
    let extra = Extent {
        offset: extra_offset,
        size: extra_size,
    };
    Ok(OldBiosLayout {
        main: Extent {
            offset: main_offset,
            size: main_size,
        },
        uefi_ntfs: kind.then_some(extra),
        compat: (!kind).then_some(extra),
    })
}

/// One MBR partition table entry, as `IOCTL_DISK_SET_DRIVE_LAYOUT_EX` and
/// parted would record it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MbrPartition {
    /// The boot flag: `0x80` for the active partition, `0` otherwise.
    pub flag: u8,
    pub kind: u8,
    pub first_sector: u32,
    pub sectors: u32,
}

impl MbrPartition {
    /// An entry for `extent` on a disk with this sector size.
    pub fn new(flag: u8, kind: u8, extent: Extent, sector_size: u32) -> Result<Self, BootError> {
        let sector = u64::from(sector_size);
        let too_far = || BootError::Incompatible("a partition is beyond MBR reach".into());
        if extent.offset % sector != 0 || extent.size % sector != 0 || extent.size == 0 {
            return Err(BootError::Invalid(
                "partitions must be whole sectors".into(),
            ));
        }
        Ok(Self {
            flag,
            kind,
            first_sector: u32::try_from(extent.offset / sector).map_err(|_| too_far())?,
            sectors: u32::try_from(extent.size / sector).map_err(|_| too_far())?,
        })
    }
}

/// The BIOS cylinder/head/sector bytes of an LBA, translated with 255 heads
/// and 63 sectors per track like Windows and parted do, saturated at the
/// largest address (cylinder 1023, head 254, sector 63).
pub fn chs(lba: u64) -> [u8; 3] {
    const HEADS: u64 = 255;
    const SECTORS: u64 = 63;
    let (cylinder, head, sector) = if lba >= 1024 * HEADS * SECTORS {
        (1023, HEADS - 1, SECTORS)
    } else {
        (
            lba / (HEADS * SECTORS),
            lba / SECTORS % HEADS,
            lba % SECTORS + 1,
        )
    };
    [
        head as u8,
        (sector as u8 & 0x3f) | ((cylinder >> 2) as u8 & 0xc0),
        cylinder as u8,
    ]
}

/// Replace the four partition entries of an MBR sector (the disk signature
/// at `0x1b8` and any boot code are kept), and the `55 AA` signature.
pub fn write_partition_table(
    sector: &mut [u8],
    partitions: &[MbrPartition],
) -> Result<(), BootError> {
    check_sector(sector)?;
    if partitions.is_empty() || partitions.len() > ENTRIES {
        return Err(BootError::Invalid(
            "an MBR holds one to four partitions".into(),
        ));
    }
    sector[BIOS_ID_OFFSET..BIOS_ID_OFFSET + ENTRIES * ENTRY_LEN].fill(0);
    for (index, partition) in partitions.iter().enumerate() {
        let at = BIOS_ID_OFFSET + index * ENTRY_LEN;
        let last =
            u64::from(partition.first_sector) + u64::from(partition.sectors).saturating_sub(1);
        sector[at] = partition.flag;
        sector[at + 1..at + 4].copy_from_slice(&chs(u64::from(partition.first_sector)));
        sector[at + 4] = partition.kind;
        sector[at + 5..at + 8].copy_from_slice(&chs(last));
        sector[at + 8..at + 12].copy_from_slice(&partition.first_sector.to_le_bytes());
        sector[at + 12..at + 16].copy_from_slice(&partition.sectors.to_le_bytes());
    }
    write_boot_marks(sector);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACK: u64 = 63 * 512;

    fn geometry() -> Geometry {
        Geometry::new(512, 63)
    }

    /// A disk of exactly 100,000 tracks, so every number below is a short
    /// multiple of the track size.
    const DISK: u64 = 100_000 * TRACK;

    /// Upstream's `CEILING_ALIGN`/`FLOOR_ALIGN` macros and the sequence of
    /// `CreatePartition`, restated on signed 64-bit integers like the C.
    fn upstream(
        disk: i64,
        sector: i64,
        sectors_per_track: i64,
        cluster: i64,
        extra: Option<i64>,
    ) -> (i64, i64, Option<(i64, i64)>) {
        let ceiling = |x: i64, y: i64| (x + y - 1) / y * y;
        let floor = |x: i64, y: i64| x / y * y;
        let bytes_per_track = sectors_per_track * sector;
        let cluster = if cluster == 0 { 0x200 } else { cluster };
        let mut main_offset = ceiling(bytes_per_track, cluster);
        main_offset *= 2;
        let mut last = disk;
        let mut extra_partition = None;
        if let Some(size) = extra {
            let size = ceiling(size, bytes_per_track);
            let offset = floor(last - size, bytes_per_track);
            last = offset;
            extra_partition = Some((offset, size));
        }
        let mut main_size = floor(last - main_offset, bytes_per_track);
        if cluster % sector == 0 {
            main_size = floor(main_size, cluster);
        }
        (main_offset, main_size, extra_partition)
    }

    #[test]
    fn the_rufus_mbr_is_upstreams_440_bytes() {
        assert_eq!(MBR_RUFUS.len(), BOOT_CODE_LEN);
        // "AKEO" is the first instructions of res/mbr/mbr.S.
        assert_eq!(&MBR_RUFUS[..4], b"AKEO");
        let prompt = b"Press any key to boot from USB.";
        assert!(MBR_RUFUS
            .windows(prompt.len())
            .any(|window| window == prompt));
        // The code reads the BIOS ID through 0x7c00 + 0x1be (`mov al, cs:[0x7dbe]`),
        // which is the first partition entry's boot flag.
        assert!(MBR_RUFUS
            .windows(5)
            .any(|window| window == [0x2e, 0xa0, 0xbe, 0x7d, 0x80]));
    }

    fn mbr_with_one_partition() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0x1b8..0x1bc].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        write_partition_table(
            &mut sector,
            &[MbrPartition::new(
                0x80,
                0x07,
                Extent {
                    offset: 64_512,
                    size: 100 * MIB,
                },
                512,
            )
            .expect("entry")],
        )
        .expect("table");
        sector
    }

    #[test]
    fn rufus_mbr_carries_upstreams_boot_flag_and_keeps_the_table() {
        // `needs_masquerading ? 0x81 : 0x80`, as `WriteMBR` sets it.
        for (masquerade, id) in [(false, 0x80u8), (true, 0x81)] {
            let mut sector = mbr_with_one_partition();
            let table = sector[0x1b8..0x1fe].to_vec();
            install_rufus_mbr(&mut sector, masquerade).expect("install");
            assert_eq!(&sector[..BOOT_CODE_LEN], MBR_RUFUS);
            assert_eq!(sector[BIOS_ID_OFFSET], id, "masquerade {masquerade}");
            // Only the boot-flag byte differs from the table that was there.
            assert_eq!(&sector[0x1b8..0x1be], &table[..6]);
            assert_eq!(&sector[0x1bf..0x1fe], &table[7..]);
            assert_eq!(&sector[0x1fe..], &[0x55, 0xaa]);
            assert_eq!(rufus_mbr_id(&sector), Some(id));
        }
        assert_eq!((BIOS_ID_DEFAULT, BIOS_ID_MASQUERADED), (0x80, 0x81));
    }

    #[test]
    fn rufus_mbr_replaces_whatever_boot_code_was_there() {
        let mut sector = mbr_with_one_partition();
        sector[..BOOT_CODE_LEN].fill(0xcc);
        install_rufus_mbr(&mut sector, false).expect("install");
        assert_eq!(&sector[..BOOT_CODE_LEN], MBR_RUFUS);
        // Installing again changes nothing.
        let once = sector;
        install_rufus_mbr(&mut sector, false).expect("install");
        assert_eq!(sector, once);
    }

    #[test]
    fn rufus_mbr_needs_a_partition_to_boot_and_whole_sectors() {
        let mut empty = [0u8; 512];
        assert!(install_rufus_mbr(&mut empty, false).is_err());
        assert!(install_rufus_mbr(&mut [0u8; 100], false).is_err());
        assert_eq!(rufus_mbr_id(&empty), None);
    }

    #[test]
    fn large_sectors_get_a_boot_mark_at_every_512_bytes() {
        // Upstream `write_bootmark`: 0x1fe, 0x3fe, ... up to the sector size.
        let mut sector = vec![0u8; 4096];
        sector[BIOS_ID_OFFSET + 4] = 0x07;
        sector[BIOS_ID_OFFSET + 12] = 1;
        install_rufus_mbr(&mut sector, false).expect("install");
        for end in (0x200..=4096).step_by(0x200) {
            assert_eq!(&sector[end - 2..end], &[0x55, 0xaa], "mark ending at {end}");
        }
    }

    #[test]
    fn without_the_fixes_nothing_changes_for_the_caller() {
        // The caller keeps its MiB layout; the old-BIOS arithmetic is only
        // for the checked option. Spot-check the geometry helper.
        assert_eq!(geometry().bytes_per_track(), 32_256);
        assert_eq!(Geometry::new(512, 0).sectors_per_track, 63);
        assert_eq!(Geometry::new(4096, 63).bytes_per_track(), 258_048);
        assert_eq!(Geometry::new(0, 32).sector_size, 512);
    }

    #[test]
    fn the_old_bios_layout_has_upstreams_offsets_and_one_track_partition() {
        let layout = old_bios_layout(DISK, geometry(), None, false).expect("layout");
        // Two tracks (126 sectors) in, one track at the very end.
        assert_eq!(layout.main.offset, 64_512);
        assert_eq!(layout.main.offset / 512, 126);
        let compat = layout.compat.expect("BIOS Compatibility partition");
        assert_eq!(compat.size, TRACK);
        assert_eq!(compat.offset, DISK - TRACK);
        assert_eq!(compat.offset, 99_999 * TRACK);
        assert_eq!(layout.main.size, 99_997 * TRACK);
        assert_eq!(layout.main.size, 3_225_503_232);
        assert_eq!(layout.main.end(), compat.offset);
        assert_eq!(layout.uefi_ntfs, None);
    }

    #[test]
    fn the_cluster_size_moves_the_start_and_trims_the_end() {
        let layout = old_bios_layout(DISK, geometry(), Some(4096), false).expect("layout");
        // CEILING_ALIGN(32256, 4096) = 32768, doubled.
        assert_eq!(layout.main.offset, 65_536);
        assert_eq!(layout.main.size, 3_225_468_928);
        assert_eq!(layout.main.size % 4096, 0);
        assert!(layout.main.end() <= layout.compat.expect("compat").offset);
        // A cluster size of 512 is the unset default.
        assert_eq!(
            old_bios_layout(DISK, geometry(), Some(512), false).expect("layout"),
            old_bios_layout(DISK, geometry(), None, false).expect("layout")
        );
    }

    #[test]
    fn uefi_ntfs_replaces_the_compatibility_partition_like_upstream() {
        let layout = old_bios_layout(DISK, geometry(), None, true).expect("layout");
        assert_eq!(layout.compat, None, "extra partitions are exclusive");
        let uefi = layout.uefi_ntfs.expect("UEFI:NTFS");
        // 1 MiB rounded up to whole tracks: 33 of them.
        assert_eq!(uefi.size, 33 * TRACK);
        assert!(uefi.size >= UEFI_NTFS_IMAGE_BYTES);
        assert_eq!(uefi.offset, 99_967 * TRACK);
        assert_eq!(uefi.end(), DISK);
        assert_eq!(layout.main.size, 99_965 * TRACK);
        assert_eq!(layout.main.end(), uefi.offset);
    }

    #[test]
    fn layouts_agree_with_a_restatement_of_upstreams_c() {
        let sizes = [
            64 * MIB + 3 * TRACK,
            1_000_000_007u64 / 512 * 512,
            4_000_000_000u64 / 512 * 512,
            DISK,
            16 * 1024 * MIB + 12_345 * 512,
            1999 * 1024 * MIB,
        ];
        for sector in [512u32, 4096] {
            for spt in [32u32, 63] {
                for cluster in [None, Some(512), Some(1024), Some(4096), Some(65_536)] {
                    for uefi in [false, true] {
                        for size in sizes {
                            let geometry = Geometry::new(sector, spt);
                            let expected = upstream(
                                size as i64,
                                i64::from(sector),
                                i64::from(spt),
                                cluster.map_or(0, i64::from),
                                Some(if uefi {
                                    UEFI_NTFS_IMAGE_BYTES as i64
                                } else {
                                    i64::from(sector) * i64::from(spt)
                                }),
                            );
                            let actual = old_bios_layout(size, geometry, cluster, uefi);
                            let Ok(actual) = actual else {
                                // Only a disk too small for the media.
                                assert!(expected.1 < 64 * MIB as i64, "{size} {sector} {spt}");
                                continue;
                            };
                            assert_eq!(actual.main.offset as i64, expected.0);
                            assert_eq!(actual.main.size as i64, expected.1);
                            let extra = actual.uefi_ntfs.or(actual.compat).expect("extra");
                            assert_eq!(
                                (extra.offset as i64, extra.size as i64),
                                expected.2.expect("extra")
                            );
                            // Every partition is whole sectors and they do not overlap.
                            for part in [actual.main, extra] {
                                assert_eq!(part.offset % u64::from(sector), 0);
                                assert_eq!(part.size % u64::from(sector), 0);
                            }
                            assert!(actual.main.end() <= extra.offset);
                            assert!(extra.end() <= size);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn four_k_sectors_align_to_four_k_tracks() {
        let geometry = Geometry::new(4096, 63);
        let disk = 1000 * geometry.bytes_per_track();
        let layout = old_bios_layout(disk, geometry, None, false).expect("layout");
        // 63 * 4096 = 258048 is already a multiple of the default 512
        // cluster; doubled that is 126 sectors of 4096 bytes.
        assert_eq!(layout.main.offset, 2 * 258_048);
        assert_eq!(layout.main.offset / 4096, 126);
        // 512 is not a multiple of 4096, so the size is only track-aligned.
        assert_eq!(layout.main.size % geometry.bytes_per_track(), 0);
    }

    #[test]
    fn disks_too_small_or_too_big_are_refused() {
        assert!(old_bios_layout(32 * MIB, geometry(), None, false).is_err());
        assert!(old_bios_layout(3 * 1024 * 1024 * MIB, geometry(), None, false).is_err());
    }

    #[test]
    fn default_cluster_sizes_follow_the_drive_properties_tables() {
        const KB: u32 = 1024;
        const GIB: u64 = 1024 * MIB;
        const TIB: u64 = 1024 * GIB;
        let default = |filesystem, size| default_cluster_size(filesystem, size, 512);
        // NTFS: 4 KB up to 16 TB, then a doubling per doubling of the disk.
        for size in [8 * MIB, 2 * GIB, 64 * GIB, 16 * TIB - 512] {
            assert_eq!(default(FileSystem::Ntfs, size), 4 * KB, "{size}");
        }
        assert_eq!(default(FileSystem::Ntfs, 16 * TIB), 8 * KB);
        assert_eq!(default(FileSystem::Ntfs, 200 * TIB), 64 * KB);
        assert_eq!(default(FileSystem::Ntfs, 300 * TIB), 0);
        // FAT32: the commented table in `rufus.c`, with its 1.1% threshold.
        assert_eq!(default(FileSystem::Fat32, 16 * MIB), 0, "below 32 MB");
        assert_eq!(default(FileSystem::Fat32, 64 * MIB), 512);
        assert_eq!(default(FileSystem::Fat32, 127 * MIB), 1024);
        assert_eq!(default(FileSystem::Fat32, 512 * MIB), 4 * KB);
        assert_eq!(default(FileSystem::Fat32, 2 * GIB), 4 * KB);
        assert_eq!(default(FileSystem::Fat32, 16 * GIB), 8 * KB);
        assert_eq!(default(FileSystem::Fat32, 31 * GIB), 16 * KB);
        assert_eq!(default(FileSystem::Fat32, 64 * GIB), 32 * KB);
        assert_eq!(default(FileSystem::Fat32, 3 * TIB), 0, "above 2 TB");
        // FAT16 is only offered below 4 GB.
        assert_eq!(default(FileSystem::Fat, 16 * MIB), 512);
        assert_eq!(default(FileSystem::Fat, 2 * GIB), 64 * KB);
        assert_eq!(default(FileSystem::Fat, 8 * GIB), 0);
        // exFAT, and the file systems with a single, unnamed size.
        assert_eq!(default(FileSystem::ExFat, 128 * MIB), 4 * KB);
        assert_eq!(default(FileSystem::ExFat, 2 * GIB), 32 * KB);
        assert_eq!(default(FileSystem::ExFat, 64 * GIB), 128 * KB);
        assert_eq!(default(FileSystem::Udf, 2 * GIB), 1);
        // A default below the sector size becomes the sector size.
        assert_eq!(
            default_cluster_size(FileSystem::Fat32, 64 * MIB, 4096),
            4096
        );
        assert_eq!(default_cluster_size(FileSystem::Ntfs, 2 * GIB, 4096), 4096);
    }

    #[test]
    fn the_effective_cluster_size_is_the_chosen_one_else_the_default_else_512() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let effective =
            |filesystem, chosen| effective_cluster_size(filesystem, chosen, 2 * GIB, 512);
        assert_eq!(effective(FileSystem::Ntfs, None), 4096);
        assert_eq!(effective(FileSystem::Ntfs, Some(65_536)), 65_536);
        assert_eq!(effective(FileSystem::Fat32, None), 4096);
        // No default (FAT16 above 4 GB) is `ClusterSize == 0`, which is 512.
        assert_eq!(
            effective_cluster_size(FileSystem::Fat, None, 8 * GIB, 512),
            512
        );
    }

    /// The layout that Windows' NTFS formatter refused on a 2 GiB VHDX:
    /// with 512 for the unset NTFS cluster size the partition started at
    /// 64,512 bytes, which is not a multiple of NTFS's 4,096-byte clusters
    /// (`FCC_ALIGNMENT_VIOLATION`, "Partition start offset is not aligned to
    /// the cluster size"). Upstream aligns to the default cluster size.
    #[test]
    fn the_data_partition_is_aligned_to_the_clusters_it_will_hold() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let disk = 2 * GIB;
        for (filesystem, uefi_ntfs) in [
            (FileSystem::Ntfs, true),
            (FileSystem::Ntfs, false),
            (FileSystem::Fat32, false),
        ] {
            let cluster = effective_cluster_size(filesystem, None, disk, 512);
            assert_eq!(cluster, 4096);
            let layout =
                old_bios_layout(disk, geometry(), Some(cluster), uefi_ntfs).expect("layout");
            // CEILING_ALIGN(32256, 4096) * 2.
            assert_eq!(layout.main.offset, 65_536);
            assert_eq!(layout.main.offset % u64::from(cluster), 0);
            assert_eq!(layout.main.size % u64::from(cluster), 0);
            assert_eq!(layout.main.end() % u64::from(cluster), 0);
            // Still on the track grid at the far end, as upstream.
            let extra = layout.uefi_ntfs.or(layout.compat).expect("extra partition");
            assert_eq!(extra.offset % TRACK, 0);
            assert!(layout.main.end() <= extra.offset);
        }
        // With 512 as the cluster size the start is the unaligned 126 sectors.
        let old = old_bios_layout(disk, geometry(), None, true).expect("layout");
        assert_eq!(old.main.offset, 64_512);
        assert_ne!(old.main.offset % 4096, 0);
    }

    #[test]
    fn chs_follows_the_bios_translation() {
        // LBA 0 is cylinder 0, head 0, sector 1.
        assert_eq!(chs(0), [0, 1, 0]);
        // Sector 63 of the first track; the next LBA is head 1, sector 1.
        assert_eq!(chs(62), [0, 63, 0]);
        assert_eq!(chs(63), [1, 1, 0]);
        // 126 sectors is two tracks in: head 2, sector 1 (upstream's start).
        assert_eq!(chs(126), [2, 1, 0]);
        // The first LBA of cylinder 1.
        assert_eq!(chs(255 * 63), [0, 1, 1]);
        // Cylinder 300 = 0x12c: low byte 0x2c, bits 8-9 in the top of byte 1.
        assert_eq!(chs(300 * 255 * 63), [0, 1 | 0x40, 0x2c]);
        // Past 8 GiB the address saturates at 1023/254/63.
        assert_eq!(chs(1024 * 255 * 63), [0xfe, 0xff, 0xff]);
        assert_eq!(chs(u64::from(u32::MAX)), [0xfe, 0xff, 0xff]);
    }

    #[test]
    fn partition_tables_record_lba_chs_and_flags() {
        let layout = old_bios_layout(DISK, geometry(), None, false).expect("layout");
        let mut sector = [0u8; 512];
        sector[0x1b8..0x1bc].copy_from_slice(&[1, 2, 3, 4]);
        write_partition_table(
            &mut sector,
            &[
                MbrPartition::new(0x80, 0x07, layout.main, 512).expect("main"),
                MbrPartition::new(0, EXTRA_PARTITION_TYPE, layout.compat.expect("compat"), 512)
                    .expect("compat"),
            ],
        )
        .expect("table");
        assert_eq!(&sector[0x1b8..0x1bc], &[1, 2, 3, 4], "disk signature kept");
        let main = &sector[0x1be..0x1ce];
        assert_eq!(main[0], 0x80);
        assert_eq!(&main[1..4], &[2, 1, 0], "first CHS is LBA 126");
        assert_eq!(main[4], 0x07);
        assert_eq!(&main[8..12], &126u32.to_le_bytes());
        assert_eq!(&main[12..16], &6_299_811u32.to_le_bytes());
        // Last sector 6,299,936: cylinder 392, head 38, sector 63.
        assert_eq!(&main[5..8], &[38, 63 | 0x40, 0x88]);
        let compat = &sector[0x1ce..0x1de];
        assert_eq!(compat[0], 0);
        assert_eq!(compat[4], 0xea);
        assert_eq!(&compat[8..12], &(99_999u32 * 63).to_le_bytes());
        assert_eq!(&compat[12..16], &63u32.to_le_bytes());
        // LBA 6,299,937: cylinder 392, head 39, sector 1.
        assert_eq!(&compat[1..4], &[39, 1 | 0x40, 0x88]);
        assert_eq!(
            &sector[0x1de..0x1fe],
            &[0u8; 32],
            "unused entries are empty"
        );
        assert_eq!(&sector[0x1fe..], &[0x55, 0xaa]);
    }

    #[test]
    fn table_entries_reject_what_an_mbr_cannot_hold() {
        let whole = |offset, size| Extent { offset, size };
        assert!(MbrPartition::new(0, 7, whole(100, 512), 512).is_err());
        assert!(MbrPartition::new(0, 7, whole(512, 0), 512).is_err());
        assert!(MbrPartition::new(0, 7, whole(512 * (1 << 32), 512), 512).is_err());
        assert!(write_partition_table(&mut [0u8; 512], &[]).is_err());
        let entry = MbrPartition::new(0, 7, whole(512, 512), 512).expect("entry");
        assert!(write_partition_table(&mut [0u8; 512], &[entry; 5]).is_err());
    }
}
