//! Windows installer media, laid out like upstream Rufus:
//!
//! * NTFS or exFAT data partition, plus a 1 MiB FAT `UEFI:NTFS` partition at
//!   the end of the disk whose signed bootloader chain-loads the data
//!   partition on UEFI systems. On GPT it is Microsoft basic data (never an
//!   ESP: two ESPs break Windows Setup) named `UEFI:NTFS` with the
//!   no-drive-letter attribute; on MBR it is type 0xEF.
//! * FAT32 needs no extra partition; the firmware boots it directly.
//! * BIOS targets get upstream's Rufus MBR (the Windows 7 MBR once the user
//!   disables the Rufus MBR), an active data partition, and the ms-sys
//!   NTFS/FAT32 boot records that load BOOTMGR.
//! * "Add fixes for old BIOSes" moves the data partition to two tracks in and
//!   adds a one-track type 0xEA partition at the end of the disk (see
//!   [`plan_old_bios_layout`]).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use md5::Md5;
use rufust_boot::bios::{self, Geometry};
use rufust_core::plan::{BiosBootOptions, BootMode, FileSystem, PartitionScheme};
use rufust_core::progress::CancellationToken;
use rufust_image::ca2023;
use rufust_image::isofs::{self, IsoEntry, IsoListing};
use rufust_image::wim_split::{IsoFileReader, SplitLimits};
use rufust_image::windows::{self, InstallSplit};
use sha2::{Digest, Sha256};

use crate::{autorun, check_cancel, HelperError};

const MIB: u64 = 1024 * 1024;
pub(crate) const UEFI_NTFS_SIZE: u64 = MIB;
pub(crate) const UEFI_NTFS_NAME: &str = "UEFI:NTFS";
pub(crate) const UEFI_NTFS_LABEL: &str = "UEFI_NTFS";
pub(crate) const MAIN_PARTITION_NAME: &str = "Main Data Partition";
#[cfg(target_os = "linux")]
pub(crate) const GPT_BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
/// GPT_BASIC_DATA_ATTRIBUTE_NO_DRIVE_LETTER.
pub(crate) const GPT_NO_DRIVE_LETTER: u64 = 1 << 63;
#[cfg(target_os = "linux")]
pub(crate) const MBR_ACTIVE: u64 = 0x80;

macro_rules! payload {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!("../assets/uefi-ntfs/", $path)))),*]
    };
}

/// Contents of upstream `res/uefi/uefi-ntfs.img` (UEFI:NTFS 2.8, ntfs-3g and
/// EfiFs drivers); see `assets/uefi-ntfs/PROVENANCE.md`.
pub(crate) const UEFI_NTFS_FILES: &[(&str, &[u8])] = payload!(
    "README.txt",
    "EFI/Boot/bootaa64.efi",
    "EFI/Boot/bootarm.efi",
    "EFI/Boot/bootia32.efi",
    "EFI/Boot/bootriscv64.efi",
    "EFI/Boot/bootx64.efi",
    "EFI/Rufus/exfat_aa64.efi",
    "EFI/Rufus/exfat_arm.efi",
    "EFI/Rufus/exfat_ia32.efi",
    "EFI/Rufus/exfat_riscv64.efi",
    "EFI/Rufus/exfat_x64.efi",
    "EFI/Rufus/ntfs_aa64.efi",
    "EFI/Rufus/ntfs_arm.efi",
    "EFI/Rufus/ntfs_ia32.efi",
    "EFI/Rufus/ntfs_riscv64.efi",
    "EFI/Rufus/ntfs_x64.efi",
);

const MBR_WIN7: &[u8] = include_bytes!("../assets/ms-sys/mbr_win7_0x0.bin");
const BR_NTFS_0X0: &[u8] = include_bytes!("../assets/ms-sys/br_ntfs_0x0.bin");
const BR_NTFS_0X54: &[u8] = include_bytes!("../assets/ms-sys/br_ntfs_0x54.bin");
const BR_FAT32_0X0: &[u8] = include_bytes!("../assets/ms-sys/br_fat32_0x0.bin");
const BR_FAT32PE_0X52: &[u8] = include_bytes!("../assets/ms-sys/br_fat32pe_0x52.bin");
const BR_FAT32PE_0X3F0: &[u8] = include_bytes!("../assets/ms-sys/br_fat32pe_0x3f0.bin");
const BR_FAT32PE_0X1800: &[u8] = include_bytes!("../assets/ms-sys/br_fat32pe_0x1800.bin");

/// Bytes of the data partition that hold boot code, read and patched as one.
pub(crate) const BOOT_AREA_BYTES: usize = 0x2600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub offset: u64,
    pub size: u64,
}

impl Span {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn end(self) -> u64 {
        self.offset + self.size
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
    pub data: Span,
    pub uefi_ntfs: Option<Span>,
    /// The one-track "BIOS Compatibility" partition of the old-BIOS fixes.
    pub compat: Option<Span>,
}

impl Layout {
    /// The partitions after the data partition, in disk order.
    pub fn extras(&self) -> impl Iterator<Item = (Span, ExtraPartition)> {
        [
            self.uefi_ntfs.map(|span| (span, ExtraPartition::UefiNtfs)),
            self.compat.map(|span| (span, ExtraPartition::Compat)),
        ]
        .into_iter()
        .flatten()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtraPartition {
    UefiNtfs,
    Compat,
}

impl From<bios::Extent> for Span {
    fn from(extent: bios::Extent) -> Self {
        Self {
            offset: extent.offset,
            size: extent.size,
        }
    }
}

impl From<Span> for bios::Extent {
    fn from(span: Span) -> Self {
        Self {
            offset: span.offset,
            size: span.size,
        }
    }
}

/// The MBR entries of a layout, for an engine that writes the table itself
/// (the Windows engine hands the same layout to the disk IOCTLs instead):
/// the data partition first and active, then the extra partition, typed as
/// upstream types them (UEFI:NTFS 0xEF, the compatibility partition 0xEA).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn mbr_entries(
    layout: &Layout,
    filesystem: FileSystem,
    sector_size: u32,
) -> Result<Vec<bios::MbrPartition>, HelperError> {
    let kind = match filesystem {
        FileSystem::Fat => 0x0e,
        FileSystem::Fat32 => 0x0c,
        _ => 0x07,
    };
    let entry = |flag, kind, span: Span| {
        bios::MbrPartition::new(flag, kind, span.into(), sector_size)
            .map_err(|error| HelperError::Operation(error.to_string()))
    };
    let mut entries = vec![entry(0x80, kind, layout.data)?];
    for (span, extra) in layout.extras() {
        let kind = match extra {
            ExtraPartition::UefiNtfs => 0xef,
            ExtraPartition::Compat => bios::EXTRA_PARTITION_TYPE,
        };
        entries.push(entry(0, kind, span)?);
    }
    Ok(entries)
}

/// What a Windows target needs, decided before anything is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Requirements {
    pub uefi_ntfs: bool,
    pub bios_boot: bool,
}

pub(crate) fn requirements(
    filesystem: FileSystem,
    scheme: PartitionScheme,
    boot_mode: BootMode,
) -> Result<Requirements, HelperError> {
    if !matches!(
        filesystem,
        FileSystem::Ntfs | FileSystem::ExFat | FileSystem::Fat32
    ) {
        return Err(HelperError::Operation(
            "Windows installer media needs NTFS, exFAT, or FAT32".into(),
        ));
    }
    if scheme == PartitionScheme::SuperFloppy {
        return Err(HelperError::Operation(
            "Windows installer media needs an MBR or GPT partition table".into(),
        ));
    }
    let uefi = matches!(boot_mode, BootMode::Uefi | BootMode::Dual);
    let bios = matches!(boot_mode, BootMode::Bios | BootMode::Dual);
    if !uefi && !bios {
        return Err(HelperError::Operation(
            "Windows installer media must be bootable".into(),
        ));
    }
    if bios && scheme != PartitionScheme::Mbr {
        return Err(HelperError::Operation(
            "BIOS boot needs the MBR partition scheme".into(),
        ));
    }
    if bios && filesystem == FileSystem::ExFat {
        return Err(HelperError::Operation(
            "BIOS boot of Windows media needs NTFS or FAT32; exFAT boots through UEFI only".into(),
        ));
    }
    Ok(Requirements {
        uefi_ntfs: uefi && filesystem != FileSystem::Fat32,
        bios_boot: bios,
    })
}

/// Upstream's arithmetic with 1 MiB alignment: the data partition starts at
/// 1 MiB and UEFI:NTFS takes the last aligned MiB before the backup GPT.
pub(crate) fn plan_layout(
    disk_size: u64,
    sector_size: u64,
    scheme: PartitionScheme,
    uefi_ntfs: bool,
) -> Result<Layout, HelperError> {
    if scheme == PartitionScheme::Mbr && disk_size / sector_size.max(1) > u64::from(u32::MAX) {
        return Err(HelperError::Operation(
            "MBR cannot address a disk this large; choose GPT".into(),
        ));
    }
    let reserved_tail = match scheme {
        PartitionScheme::Gpt => 33 * sector_size,
        _ => 0,
    };
    let usable_end = disk_size.saturating_sub(reserved_tail) / MIB * MIB;
    let (data_end, uefi) = if uefi_ntfs {
        let start = usable_end.saturating_sub(UEFI_NTFS_SIZE);
        (
            start,
            Some(Span {
                offset: start,
                size: UEFI_NTFS_SIZE,
            }),
        )
    } else {
        (usable_end, None)
    };
    if data_end <= MIB + 64 * MIB {
        return Err(HelperError::Operation(
            "the device is too small for this media".into(),
        ));
    }
    Ok(Layout {
        data: Span {
            offset: MIB,
            size: data_end - MIB,
        },
        uefi_ntfs: uefi,
        compat: None,
    })
}

/// The layout with "Add fixes for old BIOSes" checked, from upstream's
/// `CreatePartition` arithmetic (shared in `rufust_boot::bios`). The extra
/// partition is UEFI:NTFS when the media has one and otherwise the
/// one-track compatibility partition, as upstream.
pub(crate) fn plan_old_bios_layout(
    disk_size: u64,
    geometry: Geometry,
    cluster_size: Option<u32>,
    uefi_ntfs: bool,
) -> Result<Layout, HelperError> {
    plan_old_bios_layout_for(
        disk_size,
        geometry,
        cluster_size,
        uefi_ntfs,
        bios::WINDOWS_MEDIA_MIN_DATA,
    )
}

/// [`plan_old_bios_layout`] for media that needs `min_data` bytes at least.
pub(crate) fn plan_old_bios_layout_for(
    disk_size: u64,
    geometry: Geometry,
    cluster_size: Option<u32>,
    uefi_ntfs: bool,
    min_data: u64,
) -> Result<Layout, HelperError> {
    let layout = bios::old_bios_layout_for(disk_size, geometry, cluster_size, uefi_ntfs, min_data)
        .map_err(|error| HelperError::Operation(error.to_string()))?;
    Ok(Layout {
        data: layout.main.into(),
        uefi_ntfs: layout.uefi_ntfs.map(Span::from),
        compat: layout.compat.map(Span::from),
    })
}

#[cfg(test)]
thread_local! {
    /// Smaller FAT32 limits so tests can split a WIM of a few megabytes.
    /// The engines run each job on the calling thread.
    pub(crate) static TEST_SPLIT_LIMITS: std::cell::Cell<Option<SplitLimits>> =
        const { std::cell::Cell::new(None) };
}

/// The largest FAT32 file and upstream's 4094 MiB split part size.
pub(crate) fn split_limits() -> SplitLimits {
    #[cfg(test)]
    if let Some(limits) = TEST_SPLIT_LIMITS.with(std::cell::Cell::get) {
        return limits;
    }
    SplitLimits::FAT32
}

/// How the image's files go onto the media, decided before writing.
pub(crate) struct CopyPlan {
    /// `sources/install.wim`, split into `.swm` parts for FAT32.
    pub split: Option<InstallSplit>,
    /// Bytes written to the media by [`copy_listing`].
    pub total_bytes: u64,
}

/// Reject what would fail half way: files FAT32 cannot hold (except an
/// `install.wim` that is split, as upstream does) and media that cannot hold
/// the files in clusters of `cluster_size` bytes. Runs before the first
/// destructive step.
pub(crate) fn plan_copy(
    iso: &mut File,
    listing: &IsoListing,
    filesystem: FileSystem,
    cluster_size: u32,
    data_bytes: u64,
) -> Result<CopyPlan, HelperError> {
    let split = if matches!(filesystem, FileSystem::Fat32 | FileSystem::Fat) {
        windows::fat32_split(iso, listing, split_limits()).map_err(HelperError::Operation)?
    } else {
        None
    };
    let total_bytes = match &split {
        Some(split) => listing.total_file_bytes() - split.entry.size + split.plan.total_bytes(),
        None => listing.total_file_bytes(),
    };
    let needed = space_needed(
        listing,
        split.as_ref(),
        filesystem,
        cluster_size,
        data_bytes,
    );
    if needed > data_bytes {
        return Err(HelperError::Operation(format!(
            "the device is too small: the image needs about {} MiB{}",
            needed / MIB,
            if cluster_size > DEFAULT_CLUSTER {
                format!(" in clusters of {} KiB", cluster_size / 1024)
            } else {
                String::new()
            }
        )));
    }
    Ok(CopyPlan { split, total_bytes })
}

/// The cluster size that needs no mention when the files do not fit.
const DEFAULT_CLUSTER: u32 = 4096;

/// About how much of a `data_bytes` volume the image's files take: every file
/// (or part of a split one) and directory in whole clusters, the file system's
/// own records, and room for what Rufust adds.
fn space_needed(
    listing: &IsoListing,
    split: Option<&InstallSplit>,
    filesystem: FileSystem,
    cluster_size: u32,
    data_bytes: u64,
) -> u64 {
    let cluster = u64::from(cluster_size.max(512));
    let allocated = |size: u64| size.div_ceil(cluster).saturating_mul(cluster);
    let mut files = 0u64;
    let mut entries = 0u64;
    // Bytes of directory entries by directory, starting with the root.
    let mut directories = HashMap::from([("", 0u64)]);
    for entry in &listing.entries {
        let (parent, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
        let directory = directories.entry(parent).or_default();
        let mut account = |length: usize, size: u64| {
            entries += 1;
            files = files.saturating_add(allocated(size));
            *directory += directory_entry(filesystem, length as u64);
        };
        if let Some(split) = split.filter(|split| split.entry.path == entry.path) {
            for index in 0..split.plan.part_count() {
                let part = split.part_path(index);
                let filename = part.rsplit('/').next().unwrap_or(&part);
                account(filename.len(), split.plan.part_size(index));
            }
        } else {
            account(name.len(), if entry.is_dir { 0 } else { entry.size });
        }
        if entry.is_dir {
            directories.entry(&entry.path).or_default();
        }
    }
    let directories = directories
        .values()
        .map(|bytes| allocated((*bytes).max(1)))
        .fold(0, u64::saturating_add);
    let clusters = data_bytes / cluster;
    let records = match filesystem {
        // Two tables of four bytes a cluster.
        FileSystem::Fat | FileSystem::Fat32 => clusters * 8,
        // One, and the allocation bitmap.
        FileSystem::ExFat => clusters * 4 + clusters / 8,
        // The bitmap, and an MFT record (4 KiB at most) for every file.
        _ => clusters / 8 + entries * 4096,
    };
    let total = files.saturating_add(directories);
    // Room for journals and the files added after the copy.
    total
        .saturating_add(records.max(total / 50))
        .saturating_add(64 * MIB)
}

/// The most a name of `length` bytes takes in its directory.
fn directory_entry(filesystem: FileSystem, length: u64) -> u64 {
    match filesystem {
        // The short entry (exFAT: two), then one for every 13 characters (15).
        FileSystem::Fat | FileSystem::Fat32 | FileSystem::ExFat => 32 * (2 + length.div_ceil(13)),
        // NTFS indexes the long and the short name, in blocks that may be
        // half empty.
        _ => 400 + 4 * length,
    }
}

/// One file on the media, with what was written to it. Every step that
/// writes or replaces a file must leave its record describing the final
/// bytes: read-back verification and `md5sum.txt` both trust it.
#[derive(Clone)]
pub(crate) struct CopiedFile {
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
    pub(crate) sha256: [u8; 32],
    /// MD5 of the bytes written, kept only when runtime UEFI media validation
    /// asked for it (hashing during the copy) or for files Rufust writes.
    pub(crate) md5: Option<[u8; 16]>,
    /// The bytes are the image's own. `false` for files Rufust generated or
    /// rewrote after the copy.
    pub(crate) from_image: bool,
    /// The path a generated `md5sum.txt` lists this file under (relative,
    /// `/`-separated, as the image names it). `None` is not listed.
    pub(crate) list_as: Option<String>,
}

impl CopiedFile {
    /// A record for bytes Rufust itself wrote to `path`. It is not listed in
    /// a generated `md5sum.txt` until a step gives it a name there.
    pub(crate) fn of(path: PathBuf, bytes: &[u8]) -> Self {
        Self {
            path,
            size: bytes.len() as u64,
            sha256: Sha256::digest(bytes).into(),
            md5: Some(Md5::digest(bytes).into()),
            from_image: false,
            list_as: None,
        }
    }

    /// The file's content was replaced by `bytes`: describe the new bytes,
    /// keep the path and the `md5sum.txt` name.
    pub(crate) fn rewrite(&mut self, bytes: &[u8]) {
        self.size = bytes.len() as u64;
        self.sha256 = Sha256::digest(bytes).into();
        self.md5 = Some(Md5::digest(bytes).into());
        self.from_image = false;
    }
}

/// What preallocating a file's final length did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preallocation {
    /// The file system reserved the space, so the data lands in one run.
    Allocated,
    /// The file system, or the call, did not take it, or it would have cost a
    /// second write of the file. The copy goes on without; the AMI NTFS
    /// workaround simply does not apply to that file.
    Skipped,
}

/// Give `file` its final length before any data is written, so NTFS
/// allocates one contiguous run of clusters. The AMI UEFI NTFS driver
/// returns wrong data for files with several runs when a read ends exactly
/// on a run boundary (<https://github.com/pbatard/AmiNtfsBug>), which makes
/// runtime UEFI media validation report healthy files as corrupt.
///
/// This is upstream's `CreatePreallocatedFile` (stdio.c): Rufus 4.16 sets
/// the end of file at the full size, then rewinds. Failure is no big deal
/// there either. On Windows `File::set_len` is that `SetEndOfFile`. On Linux
/// `ftruncate` could leave a sparse file with no clusters reserved on the
/// ntfs3 and ntfs-3g drivers, so this uses `fallocate(2)` mode 0, which
/// allocates. Where the file system has no `fallocate` (the call fails with
/// `EOPNOTSUPP` and the like), preallocation is skipped rather than
/// emulated: `posix_fallocate` would write the whole file with zeros first.
/// So would Linux's own FAT driver for mode 0, in one call nothing can cancel;
/// FAT and exFAT volumes are left alone there ([`fallocate_writes_zeros`]).
pub(crate) fn preallocate(file: &File, size: u64) -> Preallocation {
    if size == 0 {
        return Preallocation::Allocated;
    }
    preallocate_file(file, size)
}

#[cfg(windows)]
fn preallocate_file(file: &File, size: u64) -> Preallocation {
    match file.set_len(size) {
        Ok(()) => Preallocation::Allocated,
        Err(_) => Preallocation::Skipped,
    }
}

#[cfg(target_os = "linux")]
fn preallocate_file(file: &File, size: u64) -> Preallocation {
    use std::os::fd::AsRawFd;

    let Ok(length) = libc::off_t::try_from(size) else {
        return Preallocation::Skipped;
    };
    // Ask the volume itself: every writer of files comes through here, and not
    // all of them know the file system.
    // SAFETY: `statfs` is plain data, for which zeros are a valid value.
    let mut volume: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a descriptor this `File` owns and a live buffer of the right type.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut volume) } == 0
        && fallocate_writes_zeros(volume.f_type as u64)
    {
        return Preallocation::Skipped;
    }
    loop {
        // SAFETY: a plain system call on a descriptor this `File` owns; no
        // memory is passed to the kernel.
        let result = unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, length) };
        if result == 0 {
            return Preallocation::Allocated;
        }
        if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return Preallocation::Skipped;
        }
    }
}

/// Whether a Linux file system, by its `statfs` magic, fills a file with zeros
/// when `fallocate(2)` extends it: `vfat` does (`fat_fallocate` calls
/// `fat_cont_expand`), which writes every file twice, and exFAT has the same
/// valid-length rules where it has the call at all. Neither needs the AMI NTFS
/// workaround.
#[cfg(any(target_os = "linux", test))]
fn fallocate_writes_zeros(magic: u64) -> bool {
    const MSDOS_SUPER_MAGIC: u64 = 0x4d44;
    const EXFAT_SUPER_MAGIC: u64 = 0x2011_bab0;
    matches!(magic, MSDOS_SUPER_MAGIC | EXFAT_SUPER_MAGIC)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn preallocate_file(_file: &File, _size: u64) -> Preallocation {
    Preallocation::Skipped
}

/// What a copy asks for beyond the files themselves.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CopyOptions {
    /// Hash every file with MD5 while it is written, for `md5sum.txt`.
    pub(crate) md5: bool,
}

/// What a copy did that the log should say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyReport {
    pub(crate) preallocated: u64,
    pub(crate) not_preallocated: u64,
}

impl CopyReport {
    pub(crate) fn summary(&self) -> Option<String> {
        (self.not_preallocated != 0).then(|| {
            format!(
                "{} of {} files could not be preallocated on this file system; \
                 media validation may misread them on firmware with the AMI NTFS driver",
                self.not_preallocated,
                self.preallocated + self.not_preallocated
            )
        })
    }
}

/// Destination for one entry. `IsoEntry::path` is already made of safe
/// names; refuse anything else rather than trust it.
pub(crate) fn destination(root: &Path, relative: &str) -> Result<PathBuf, HelperError> {
    let relative = Path::new(relative);
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(HelperError::Operation(format!(
            "unsafe path in image: {}",
            relative.display()
        )));
    }
    // Push each name so the separators suit the platform; Windows volume
    // paths (`\?Volume{...}`) are verbatim and take no `/`.
    let mut path = root.to_owned();
    path.extend(relative.components());
    Ok(path)
}

pub(crate) fn create_new(path: &Path) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    // On Windows, CREATE_NEW already refuses an existing link.
    options.open(path)
}

/// A new file of `size` bytes with its space already reserved (upstream's
/// `CreatePreallocatedFile`); see [`preallocate`].
fn create_preallocated(path: &Path, size: u64) -> io::Result<(File, Preallocation)> {
    let file = create_new(path)?;
    let outcome = preallocate(&file, size);
    Ok((file, outcome))
}

pub(crate) fn ensure_parent(path: &Path, root: &Path) -> Result<(), HelperError> {
    if let Some(parent) = path.parent() {
        if parent != root {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Copy every file of the image into `root`, hashing as it goes, and split
/// the planned `install.wim` into its parts instead of copying it.
/// `progress` gets the bytes written so far and what is being written.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn copy_listing(
    iso: &mut File,
    listing: &IsoListing,
    plan: &CopyPlan,
    root: &Path,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64, &str),
) -> Result<Vec<CopiedFile>, HelperError> {
    copy_listing_with(
        iso,
        listing,
        plan,
        root,
        cancel,
        CopyOptions::default(),
        progress,
    )
    .map(|(copied, _)| copied)
}

/// [`copy_listing`] with options, and a report of what the copy did. Every
/// file is created at its final length where [`preallocate`] can, then written
/// once and synchronized on its own, so a drive that fails is noticed at the
/// file it fails on (`measures_sync_and_preallocation` weighs the cost);
/// the SHA-256 (and the MD5, when asked) is of the bytes handed to the file
/// system.
pub(crate) fn copy_listing_with(
    iso: &mut File,
    listing: &IsoListing,
    plan: &CopyPlan,
    root: &Path,
    cancel: &CancellationToken,
    options: CopyOptions,
    progress: &mut dyn FnMut(u64, &str),
) -> Result<(Vec<CopiedFile>, CopyReport), HelperError> {
    let mut buffer = vec![0u8; 4 * MIB as usize];
    let mut copied = Vec::new();
    let mut report = CopyReport::default();
    let mut done = 0u64;
    for entry in &listing.entries {
        check_cancel(cancel)?;
        let path = destination(root, &entry.path)?;
        if entry.is_dir {
            std::fs::create_dir_all(&path)?;
            continue;
        }
        if let Some(split) = plan
            .split
            .as_ref()
            .filter(|split| split.entry.path == entry.path)
        {
            let detail = format!("Splitting {}", entry.path);
            copied.extend(split_entry(
                iso,
                split,
                root,
                options,
                &mut buffer,
                cancel,
                &mut |written| {
                    done += written;
                    progress(done, &detail);
                },
            )?);
            continue;
        }
        ensure_parent(&path, root)?;
        let detail = format!("Copying {}", entry.path);
        let (file, outcome) = copy_entry(
            iso,
            entry,
            &path,
            options,
            &mut buffer,
            cancel,
            &mut |written| {
                done += written;
                progress(done, &detail);
            },
        )?;
        match outcome {
            Preallocation::Allocated => report.preallocated += 1,
            Preallocation::Skipped => report.not_preallocated += 1,
        }
        copied.push(file);
    }
    Ok((copied, report))
}

/// Write `install.swm`, `install2.swm`, ... from the image's `install.wim`,
/// streaming its resources without decompressing them, as upstream's
/// `WimSplitFile` does through wimlib. Each part is recorded for read-back
/// verification like a copied file. Upstream's list leaves the split out;
/// here each part is listed in the place of `install.wim`, with the sum of the
/// bytes written, so validation covers it too. (Only FAT32 splits, where the
/// AMI NTFS bug does not apply, so the parts are not preallocated.)
fn split_entry(
    iso: &mut File,
    split: &InstallSplit,
    root: &Path,
    options: CopyOptions,
    buffer: &mut [u8],
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64),
) -> Result<Vec<CopiedFile>, HelperError> {
    let mut parts = Vec::with_capacity(split.plan.part_count());
    for index in 0..split.plan.part_count() {
        check_cancel(cancel)?;
        let relative = split.part_path(index);
        let path = destination(root, &relative)?;
        ensure_parent(&path, root)?;
        let mut output = create_new(&path).map_err(|error| {
            HelperError::Operation(format!("could not create {relative}: {error}"))
        })?;
        let mut sha256 = Sha256::new();
        let mut md5 = options.md5.then(Md5::new);
        let mut source = IsoFileReader {
            file: iso,
            entry: &split.entry,
        };
        split
            .plan
            .write_part(index, &mut source, buffer, &mut |chunk| {
                if cancel.is_requested() {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                output.write_all(chunk)?;
                sha256.update(chunk);
                if let Some(md5) = &mut md5 {
                    md5.update(chunk);
                }
                progress(chunk.len() as u64);
                Ok(())
            })
            .map_err(|error| {
                if cancel.is_requested() {
                    HelperError::Cancelled
                } else {
                    HelperError::Operation(format!("could not write {relative}: {error}"))
                }
            })?;
        output.sync_all()?;
        parts.push(CopiedFile {
            path,
            size: split.plan.part_size(index),
            sha256: sha256.finalize().into(),
            md5: md5.map(|md5| md5.finalize().into()),
            from_image: true,
            list_as: Some(relative),
        });
    }
    Ok(parts)
}

fn copy_entry(
    iso: &mut File,
    entry: &IsoEntry,
    path: &Path,
    options: CopyOptions,
    buffer: &mut [u8],
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(CopiedFile, Preallocation), HelperError> {
    let (mut output, outcome) = create_preallocated(path, entry.size).map_err(|error| {
        HelperError::Operation(format!("could not create {}: {error}", entry.path))
    })?;
    let mut sha256 = Sha256::new();
    let mut md5 = options.md5.then(Md5::new);
    isofs::copy_file(iso, entry, buffer, |chunk| {
        if cancel.is_requested() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        output.write_all(chunk)?;
        sha256.update(chunk);
        if let Some(md5) = &mut md5 {
            md5.update(chunk);
        }
        progress(chunk.len() as u64);
        Ok(())
    })
    .map_err(|error| {
        if cancel.is_requested() {
            HelperError::Cancelled
        } else {
            HelperError::Operation(format!("could not copy {}: {error}", entry.path))
        }
    })?;
    output.sync_all()?;
    Ok((
        CopiedFile {
            path: path.to_owned(),
            size: entry.size,
            sha256: sha256.finalize().into(),
            md5: md5.map(|md5| md5.finalize().into()),
            from_image: true,
            list_as: Some(entry.path.clone()),
        },
        outcome,
    ))
}

pub(crate) fn copied_bytes(copies: &[CopiedFile]) -> u64 {
    copies.iter().map(|copy| copy.size).sum()
}

/// Read every copied file back and compare it with what was written.
pub(crate) fn verify_copies(
    copies: &[CopiedFile],
    root_written: &Path,
    root_now: &Path,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(), HelperError> {
    let mut buffer = vec![0u8; 4 * MIB as usize];
    let mut done = 0u64;
    for copy in copies {
        let relative = copy.path.strip_prefix(root_written).map_err(|_| {
            HelperError::Operation("copied file is outside the target volume".into())
        })?;
        let mut input = File::open(root_now.join(relative))?;
        let mut hasher = Sha256::new();
        let mut read = 0u64;
        loop {
            check_cancel(cancel)?;
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            read += count as u64;
            done += count as u64;
            progress(done);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if read != copy.size || digest != copy.sha256 {
            return Err(HelperError::Operation(format!(
                "verification failed: {} differs from the image",
                relative.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn write_uefi_ntfs_files(root: &Path) -> Result<(), HelperError> {
    for (relative, bytes) in UEFI_NTFS_FILES {
        let path = destination(root, relative)?;
        ensure_parent(&path, root)?;
        let mut output = create_new(&path)?;
        output.write_all(bytes)?;
        output.sync_all()?;
    }
    Ok(())
}

const SETUP_WRAPPER_X64: &[u8] = include_bytes!("../assets/setup/setup_x64.exe");
const SETUP_WRAPPER_ARM64: &[u8] = include_bytes!("../assets/setup/setup_arm64.exe");
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;
/// Windows 11 24H2, whose in-place upgrades need the Setup wrapper.
const SETUP_WRAPPER_MIN_BUILD: u32 = 26000;

/// A file Rufust adds to the media after the copy, verified like the rest.
/// It is created at its final length like every copied file.
pub(crate) fn add_file(
    root: &Path,
    relative: &str,
    bytes: &[u8],
    copies: &mut Vec<CopiedFile>,
) -> Result<(), HelperError> {
    let path = destination(root, relative)?;
    ensure_parent(&path, root)?;
    let (mut output, _) = create_preallocated(&path, bytes.len() as u64)
        .map_err(|error| HelperError::Operation(format!("could not create {relative}: {error}")))?;
    output.write_all(bytes)?;
    output.sync_all()?;
    copies.push(CopiedFile::of(path, bytes));
    Ok(())
}

/// After a file was moved aside (to `backup`) and a new one created at its
/// old path, the new file takes the old one's name and place in a generated
/// `md5sum.txt`, as upstream rehashes the path it listed. The backup is
/// listed under `backup_listed_as`, after everything else, or not at all.
fn hand_over_listing(copies: &mut [CopiedFile], backup: &Path, backup_listed_as: Option<&str>) {
    let Some(last) = copies.len().checked_sub(1) else {
        return;
    };
    let Some(at) = copies.iter().position(|copy| copy.path == backup) else {
        return;
    };
    let taken = copies[at].list_as.take();
    copies[at].list_as = backup_listed_as.map(str::to_owned);
    copies[last].list_as = taken;
    // The new file sits where the original was; the backup goes to the end.
    copies.swap(at, last);
}

/// Upstream's `SetAutorun`: add `autorun.inf` with the full `label` and the
/// icon it names to the root of the mounted volume, unless the volume already
/// has an `autorun.inf` (an image's own stays, in any case of letters). The
/// files are verified with the others. Returns whether anything was added.
pub(crate) fn add_autorun_files(
    root: &Path,
    label: &str,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<bool, HelperError> {
    let exists = |name: &str| -> io::Result<bool> {
        for entry in std::fs::read_dir(root)? {
            if entry?
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
            {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if exists(autorun::INF)? {
        log(format!("{} already exists - keeping it", autorun::INF));
        return Ok(false);
    }
    add_file(root, autorun::INF, &autorun::inf(label), copies)?;
    if exists(autorun::ICON)? {
        log(format!("{} already exists - keeping it", autorun::ICON));
    } else {
        add_file(root, autorun::ICON, &autorun::icon(), copies)?;
    }
    log(format!("Created {} and {}", autorun::INF, autorun::ICON));
    Ok(true)
}

/// The copied file at `relative`, matched without regard to case as the
/// image's own file systems do.
fn find_copy<'a>(
    root: &Path,
    relative: &str,
    copies: &'a mut [CopiedFile],
) -> Option<&'a mut CopiedFile> {
    let wanted = destination(root, relative).ok()?;
    copies.iter_mut().find(|copy| {
        copy.path
            .to_str()
            .zip(wanted.to_str())
            .is_some_and(|(have, want)| have.eq_ignore_ascii_case(want))
    })
}

/// Rename a copied file, keeping its verification record.
fn rename_copy(
    root: &Path,
    relative: &str,
    new_name: &str,
    copies: &mut [CopiedFile],
) -> Result<Option<PathBuf>, HelperError> {
    let Some(copy) = find_copy(root, relative, copies) else {
        return Ok(None);
    };
    let original = copy.path.clone();
    let renamed = original.with_file_name(new_name);
    if std::fs::symlink_metadata(&renamed).is_ok() {
        return Err(HelperError::Operation(format!(
            "{} already exists on the media",
            renamed.display()
        )));
    }
    std::fs::rename(&original, &renamed)?;
    copy.path = renamed;
    Ok(Some(original))
}

fn pe_machine(bytes: &[u8]) -> Option<u16> {
    let at = u32::from_le_bytes(bytes.get(0x3c..0x40)?.try_into().ok()?) as usize;
    if bytes.get(at..at + 4)? != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes(
        bytes.get(at + 4..at + 6)?.try_into().ok()?,
    ))
}

/// Upstream's `ApplyWindowsCustomization` for installer media: the answer
/// file, and for the hardware bypass, an empty `appraiserres.dll` and the
/// Setup wrapper so in-place upgrades skip the checks too.
pub(crate) fn apply_customization(
    root: &Path,
    answer: &crate::unattend::AnswerFile,
    bypass_requirements: bool,
    build: u32,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    if bypass_requirements {
        // Setup extracts its own appraiserres.dll when the file is missing,
        // so it must be present and empty.
        if let Some(original) =
            rename_copy(root, "sources/appraiserres.dll", "appraiserres.bak", copies)?
        {
            log("Renamed 'sources/appraiserres.dll' → 'sources/appraiserres.bak'".into());
            let relative = original
                .strip_prefix(root)
                .map_err(|_| HelperError::Operation("file is outside the target volume".into()))?
                .to_string_lossy()
                .into_owned();
            add_file(root, &relative, &[], copies)?;
            // The backup is not validated; the empty placeholder is.
            hand_over_listing(copies, &original.with_file_name("appraiserres.bak"), None);
            log("Created 'sources/appraiserres.dll' placeholder".into());
        }
        if build >= SETUP_WRAPPER_MIN_BUILD {
            install_setup_wrapper(root, copies, log)?;
        }
    }
    add_file(root, answer.path, answer.xml.as_bytes(), copies)?;
    log(format!("Created '{}'", answer.path));
    Ok(())
}

/// Upstream's 'Windows CA 2023' step of `ApplyWindowsCustomization`: write
/// each 2023-signed file over its counterpart, or beside the existing
/// fonts, keeping the verification records current. Like upstream, a file
/// that cannot be written is a warning, and files that could not be
/// extracted leave the media as copied.
pub(crate) fn apply_ca2023_bootloaders(
    root: &Path,
    bootloaders: &ca2023::Bootloaders,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    for note in &bootloaders.notes {
        log(note.clone());
    }
    let files = match &bootloaders.files {
        Ok(files) => files,
        Err(reason) => {
            log(ca2023::IGNORED_LOG.into());
            log(format!("  {reason}"));
            return Ok(());
        }
    };
    let mut replaced = 0;
    for file in files {
        let result = match &file.contents {
            Ok(bytes) => replace_file(root, &file.destination, bytes, copies),
            Err(reason) => Err(reason.clone()),
        };
        match result {
            Ok(()) => replaced += 1,
            Err(reason) => log(file.warning(&reason)),
        }
    }
    if replaced != 0 {
        for line in ca2023::replaced_log(replaced) {
            log(line);
        }
    }
    Ok(())
}

/// Put `bytes` at `relative`, as upstream's `CopyFile` does: over a copied
/// file, or as a new file in a folder that exists. A replacement is written
/// beside the original and renamed over it, so a failed write leaves the
/// original intact.
fn replace_file(
    root: &Path,
    relative: &str,
    bytes: &[u8],
    copies: &mut Vec<CopiedFile>,
) -> Result<(), String> {
    // Created at its final length like every file on the media; upstream's
    // own comment here wonders whether CopyFile fragments the file for the AMI
    // NTFS driver, and this does not.
    let write_new = |path: &Path| -> io::Result<()> {
        let (mut output, _) = create_preallocated(path, bytes.len() as u64)?;
        output.write_all(bytes)?;
        output.sync_all()
    };
    if let Some(copy) = find_copy(root, relative, copies) {
        let mut name = copy
            .path
            .file_name()
            .ok_or("the file has no name")?
            .to_os_string();
        name.push(".rufust-new");
        let staged = copy.path.with_file_name(name);
        if let Err(error) = write_new(&staged).and_then(|()| std::fs::rename(&staged, &copy.path)) {
            let _ = std::fs::remove_file(&staged);
            return Err(error.to_string());
        }
        // The final bytes, under the same name in md5sum.txt (Rufus 4.16: the
        // CA 2023 files must be what runtime validation checks).
        copy.rewrite(bytes);
        return Ok(());
    }
    let path = destination(root, relative).map_err(|error| error.to_string())?;
    if !path.parent().is_some_and(Path::is_dir) {
        return Err("its folder does not exist on the media".into());
    }
    write_new(&path).map_err(|error| error.to_string())?;
    // A new file (the fonts beside the existing ones) is not in the image's
    // list, so it is not in md5sum.txt either.
    copies.push(CopiedFile::of(path, bytes));
    Ok(())
}

fn install_setup_wrapper(
    root: &Path,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    let Some(setup) = find_copy(root, "setup.exe", copies) else {
        return Ok(());
    };
    let mut file = File::open(&setup.path)?;
    let mut head = vec![0u8; 4096];
    let count = file.read(&mut head)?;
    let wrapper = match pe_machine(&head[..count]) {
        Some(IMAGE_FILE_MACHINE_AMD64) => SETUP_WRAPPER_X64,
        Some(IMAGE_FILE_MACHINE_ARM64) => SETUP_WRAPPER_ARM64,
        other => {
            log(format!(
                "WARNING: Unsupported arch {:#x} -- in-place upgrade wrapper will not be added",
                other.unwrap_or(0)
            ));
            return Ok(());
        }
    };
    let Some(original) = rename_copy(root, "setup.exe", "setup.dll", copies)? else {
        return Ok(());
    };
    let renamed = original.with_file_name("setup.dll");
    log("Renamed 'setup.exe' → 'setup.dll'".into());
    add_file(root, "setup.exe", wrapper, copies)?;
    // The wrapper takes setup.exe's place in md5sum.txt and the original,
    // now setup.dll, is listed last, as upstream does.
    hand_over_listing(copies, &renamed, Some("setup.dll"));
    log("Created 'setup.exe' bypass wrapper (from embedded)".into());
    Ok(())
}

/// Install the Windows 7 boot code into sector 0, keeping the disk
/// signature and partition table.
pub(crate) fn patch_mbr(sector: &mut [u8]) -> Result<(), HelperError> {
    if sector.len() < 512 {
        return Err(HelperError::Operation("MBR buffer is too short".into()));
    }
    sector[..MBR_WIN7.len()].copy_from_slice(MBR_WIN7);
    sector[0x1fe] = 0x55;
    sector[0x1ff] = 0xaa;
    Ok(())
}

/// Install the MBR boot code `WriteMBR` falls back to for Windows media
/// (`windows_mbr:`): upstream's Rufus MBR, which `use_rufus_mbr` makes the
/// default, or the Windows 7 MBR when the user disabled the Rufus MBR
/// (`SETTING_DISABLE_RUFUS_MBR`). `needs_masquerading` is for WinPE 1.x media
/// and is never true for the Windows installers built here, so the Rufus MBR
/// goes in with BIOS ID `0x80`. Returns the name for the log.
pub(crate) fn install_mbr(
    sector: &mut [u8],
    bios_options: &BiosBootOptions,
) -> Result<&'static str, HelperError> {
    if bios_options.disable_rufus_mbr {
        patch_mbr(sector)?;
        Ok("Windows 7 MBR")
    } else {
        bios::install_rufus_mbr(sector, false)
            .map_err(|error| HelperError::Operation(error.to_string()))?;
        Ok("Rufus MBR")
    }
}

fn put(area: &mut [u8], at: usize, bytes: &[u8]) {
    area[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The boot code finds its partition through the BPB "hidden sectors"
/// field, which mkfs leaves at 0 when the kernel reports no geometry (loop
/// and some card-reader devices). Windows formats with 63/255 geometry.
fn set_bpb_location(sector: &mut [u8], partition_start: u32) {
    sector[0x1c..0x20].copy_from_slice(&partition_start.to_le_bytes());
    if sector[0x18..0x1c] == [0, 0, 0, 0] {
        sector[0x18..0x1a].copy_from_slice(&63u16.to_le_bytes());
        sector[0x1a..0x1c].copy_from_slice(&255u16.to_le_bytes());
    }
}

/// Install the BOOTMGR-loading partition boot record, keeping the BIOS
/// Parameter Block written by mkfs. `area` is the first
/// [`BOOT_AREA_BYTES`] of the data partition, which starts at sector
/// `partition_start`.
pub(crate) fn patch_boot_record(
    area: &mut [u8],
    filesystem: FileSystem,
    partition_start: u32,
) -> Result<(), HelperError> {
    if area.len() < BOOT_AREA_BYTES {
        return Err(HelperError::Operation(
            "boot area buffer is too short".into(),
        ));
    }
    match filesystem {
        FileSystem::Ntfs => {
            if &area[3..11] != b"NTFS    " {
                return Err(HelperError::Operation(
                    "the new volume does not have an NTFS boot sector".into(),
                ));
            }
            put(area, 0, BR_NTFS_0X0);
            put(area, 0x54, BR_NTFS_0X54);
            set_bpb_location(area, partition_start);
        }
        FileSystem::Fat32 => {
            let reserved = u16::from_le_bytes([area[0x0e], area[0x0f]]) as usize;
            let backup = u16::from_le_bytes([area[0x32], area[0x33]]) as usize;
            let mut copies = vec![0usize];
            // Keep the backup boot sector in step when it sits where mkfs puts it.
            if backup == 6 && reserved * 512 >= 0xc00 + 0x1800 + 0x200 {
                copies.push(0xc00);
            }
            for base in copies {
                if &area[base + 0x52..base + 0x5a] != b"FAT32   " {
                    return Err(HelperError::Operation(
                        "the new volume does not have a FAT32 boot sector".into(),
                    ));
                }
                put(area, base, BR_FAT32_0X0);
                put(area, base + 0x52, BR_FAT32PE_0X52);
                put(area, base + 0x3f0, BR_FAT32PE_0X3F0);
                put(area, base + 0x1800, BR_FAT32PE_0X1800);
                // Physical drive number: first hard disk.
                area[base + 0x40] = 0x80;
                set_bpb_location(&mut area[base..], partition_start);
            }
        }
        _ => {
            return Err(HelperError::Operation(
                "BIOS boot records exist for NTFS and FAT32 only".into(),
            ))
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rufust_image::isofs::fixture::{self, Node};

    const GIB: u64 = 1024 * MIB;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rufust-winmedia-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&path).expect("temporary directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn layouts_match_upstream_partitioning() {
        let size = 16 * GIB + 12345;
        let gpt = plan_layout(size, 512, PartitionScheme::Gpt, true).expect("gpt layout");
        let uefi = gpt.uefi_ntfs.expect("UEFI:NTFS partition");
        assert_eq!(gpt.data.offset, MIB);
        assert_eq!(gpt.data.end(), uefi.offset);
        assert_eq!(uefi.size, MIB);
        assert_eq!(uefi.offset % MIB, 0);
        assert!(uefi.end() <= size - 33 * 512);

        let mbr = plan_layout(16 * GIB, 512, PartitionScheme::Mbr, true).expect("mbr layout");
        assert_eq!(mbr.uefi_ntfs.expect("UEFI:NTFS").end(), 16 * GIB);

        let fat = plan_layout(16 * GIB, 512, PartitionScheme::Mbr, false).expect("fat32");
        assert_eq!(fat.uefi_ntfs, None);
        assert_eq!(fat.data.end(), 16 * GIB);

        assert!(plan_layout(32 * MIB, 512, PartitionScheme::Gpt, true).is_err());
        assert!(plan_layout(3 * 1024 * GIB, 512, PartitionScheme::Mbr, true).is_err());
    }

    #[test]
    fn requirements_follow_the_target_system() {
        let uefi = requirements(FileSystem::Ntfs, PartitionScheme::Gpt, BootMode::Uefi)
            .expect("NTFS for UEFI");
        assert!(uefi.uefi_ntfs && !uefi.bios_boot);
        let fat = requirements(FileSystem::Fat32, PartitionScheme::Gpt, BootMode::Uefi)
            .expect("FAT32 for UEFI");
        assert!(!fat.uefi_ntfs);
        let dual = requirements(FileSystem::Ntfs, PartitionScheme::Mbr, BootMode::Dual)
            .expect("BIOS or UEFI");
        assert!(dual.uefi_ntfs && dual.bios_boot);
        assert!(requirements(FileSystem::Ntfs, PartitionScheme::Gpt, BootMode::Bios).is_err());
        assert!(requirements(FileSystem::ExFat, PartitionScheme::Mbr, BootMode::Dual).is_err());
        assert!(requirements(FileSystem::Ext4, PartitionScheme::Gpt, BootMode::Uefi).is_err());
    }

    fn listed(dir: &TempDir, root: Vec<Node>) -> (File, IsoListing) {
        let image_path = dir.0.join("windows.iso");
        std::fs::write(&image_path, fixture::udf(root)).expect("write fixture");
        let mut iso = File::open(&image_path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        (iso, listing)
    }

    #[test]
    fn fat32_rejects_files_over_four_gib_it_cannot_split_before_writing() {
        let dir = TempDir::new("oversize");
        let too_big = SplitLimits::FAT32.max_file + 1;
        // Large fixture files are zeros, which is not a WIM.
        let (mut iso, listing) = listed(
            &dir,
            vec![Node::Dir(
                "sources",
                vec![Node::File("install.wim", too_big)],
            )],
        );
        let error = plan_copy(&mut iso, &listing, FileSystem::Fat32, 4096, 64 * GIB)
            .err()
            .expect("FAT32 cannot hold the file")
            .to_string();
        assert!(
            error.contains("cannot be split") && error.contains("Choose NTFS"),
            "{error}"
        );
        let plan = plan_copy(&mut iso, &listing, FileSystem::Ntfs, 4096, 64 * GIB).expect("NTFS");
        assert!(plan.split.is_none());
        assert_eq!(plan.total_bytes, too_big);
        assert!(plan_copy(&mut iso, &listing, FileSystem::Ntfs, 4096, 4 * GIB).is_err());

        let (mut iso, listing) = listed(&dir, vec![Node::File("data.bin", too_big)]);
        let error = plan_copy(&mut iso, &listing, FileSystem::Fat32, 4096, 64 * GIB)
            .err()
            .expect("only install.wim is split")
            .to_string();
        assert!(error.contains("data.bin"), "{error}");
    }

    fn small_files(count: usize, size: u64) -> IsoListing {
        let entry = |path: String, size, is_dir| IsoEntry {
            path,
            size,
            is_dir,
            extents: Vec::new(),
        };
        let mut entries = vec![entry("packages".into(), 0, true)];
        entries.extend((0..count).map(|n| entry(format!("packages/{n:05}.bin"), size, false)));
        IsoListing {
            entries,
            udf: false,
        }
    }

    #[test]
    fn the_space_check_counts_whole_clusters() {
        let dir = TempDir::new("clusters");
        let (mut iso, _) = listed(&dir, vec![Node::File("unused", 1)]);
        // 10,000 one-byte files: a cluster each.
        let listing = small_files(10_000, 1);
        let mut plan = |filesystem, cluster, bytes| {
            plan_copy(&mut iso, &listing, filesystem, cluster, bytes).map(|plan| plan.total_bytes)
        };
        for filesystem in [FileSystem::Fat32, FileSystem::ExFat, FileSystem::Ntfs] {
            assert_eq!(plan(filesystem, 4096, 256 * MIB).expect("4 KiB"), 10_000);
            let error = plan(filesystem, 65_536, 640 * MIB)
                .expect_err("625 MiB of 64 KiB clusters and the file system's own")
                .to_string();
            assert!(error.contains("in clusters of 64 KiB"), "{error}");
            plan(filesystem, 65_536, 800 * MIB).expect("room for the clusters");
        }
        // A size that fills its clusters has no slack to add.
        let listing = small_files(100, 1024 * 1024);
        let needed = |cluster| space_needed(&listing, None, FileSystem::ExFat, cluster, GIB);
        assert!(needed(1024 * 1024) - needed(4096) < 4 * MIB);
        // The tables of a large FAT volume of small clusters are not small.
        let tables = |cluster| space_needed(&listing, None, FileSystem::Fat32, cluster, 32 * GIB);
        assert!(tables(512) > tables(4096) + 400 * MIB);
        // Nothing overflows on a listing that claims the impossible.
        let huge = small_files(3, u64::MAX / 2);
        assert_eq!(
            space_needed(&huge, None, FileSystem::Ntfs, 4096, GIB),
            u64::MAX
        );
    }

    #[test]
    fn the_space_check_counts_the_parts_of_a_split_file() {
        let dir = TempDir::new("split-space");
        let wim = split_fixture_wim();
        let (mut iso, listing) = listed(
            &dir,
            vec![Node::Dir(
                "sources",
                vec![Node::Bytes("install.wim", wim.bytes.clone())],
            )],
        );
        let split = windows::fat32_split(&mut iso, &listing, SMALL_SPLIT)
            .expect("splittable")
            .expect("split");
        let cluster = 32 * 1024 * 1024;
        let needed = |split| space_needed(&listing, split, FileSystem::ExFat, cluster, 64 * GIB);
        // One cluster for every part instead of one for the whole file (and
        // the two percent on top).
        let more = (split.plan.part_count() as u64 - 1) * u64::from(cluster);
        let grown = needed(Some(&split)) - needed(None);
        assert!(grown.abs_diff(more + more / 50) <= 1, "{grown} for {more}");
    }

    #[test]
    fn linux_fat_volumes_are_not_preallocated() {
        assert!(fallocate_writes_zeros(0x4d44), "vfat");
        assert!(fallocate_writes_zeros(0x2011_bab0), "exfat");
        // The NTFS drivers (ntfs3, and ntfs-3g through FUSE) are what
        // preallocation is for.
        assert!(!fallocate_writes_zeros(0x7366_746e), "ntfs3");
        assert!(!fallocate_writes_zeros(0x6573_5546), "fuseblk");
    }

    /// What per-file synchronization and preallocation cost on one volume.
    /// Nothing is asserted about the times. Mount the volume to measure (a
    /// USB drive with the file system in question), then run
    /// `RUFUST_BENCH_DIR=/mnt/usb cargo test --release -p rufust-helper --lib
    /// measures_sync -- --ignored --nocapture`.
    /// `RUFUST_BENCH_FILES` and `RUFUST_BENCH_LARGE_MIB` change the amounts.
    #[test]
    #[ignore = "a benchmark; set RUFUST_BENCH_DIR to a directory on the volume to measure"]
    fn measures_sync_and_preallocation() {
        use std::time::{Duration, Instant};

        let number = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .map_or(default, |value| value.parse().expect("a number"))
        };
        let directory = PathBuf::from(
            std::env::var_os("RUFUST_BENCH_DIR").expect("RUFUST_BENCH_DIR is not set"),
        );
        let files = number("RUFUST_BENCH_FILES", 2000);
        let large = number("RUFUST_BENCH_LARGE_MIB", 1024) as u64 * MIB;
        let path = directory.join(format!("rufust-bench-{}", std::process::id()));
        std::fs::create_dir(&path).expect("benchmark directory");
        let scratch = TempDir(path);

        let data = vec![0x5au8; 8 * 1024];
        let write_all = |name: &str, sync: bool| -> Duration {
            let root = scratch.0.join(name);
            std::fs::create_dir(&root).expect("directory");
            let started = Instant::now();
            let mut open = Vec::new();
            for n in 0..files {
                let path = root.join(format!("{n:05}.bin"));
                let (mut file, _) = create_preallocated(&path, data.len() as u64).expect("create");
                file.write_all(&data).expect("write");
                if sync {
                    file.sync_all().expect("sync");
                    continue;
                }
                // Within every platform's limit on open files.
                open.push(file);
                if open.len() == 256 || n + 1 == files {
                    for file in open.drain(..) {
                        file.sync_all().expect("sync");
                    }
                }
            }
            started.elapsed()
        };
        let per_file = write_all("per-file", true);
        let batched = write_all("batched", false);
        println!(
            "{files} files of 8 KiB: {:.2} s synchronized one by one (as shipped), {:.2} s in \
             batches of 256",
            per_file.as_secs_f64(),
            batched.as_secs_f64()
        );

        let chunk = vec![0xa5u8; 4 * MIB as usize];
        for reserve in [true, false] {
            let path = scratch.0.join(format!("large-{reserve}"));
            let started = Instant::now();
            let mut file = create_new(&path).expect("create");
            let outcome = reserve.then(|| preallocate(&file, large));
            let reserved = started.elapsed();
            for _ in 0..large / chunk.len() as u64 {
                file.write_all(&chunk).expect("write");
            }
            file.sync_all().expect("sync");
            println!(
                "one file of {} MiB, preallocation {outcome:?}: {:.2} s, the first {:.2} s of it \
                 without a chance to cancel",
                large / MIB,
                started.elapsed().as_secs_f64(),
                reserved.as_secs_f64()
            );
            drop(file);
            std::fs::remove_file(&path).expect("remove");
        }
    }

    /// A synthetic `install.wim` of about 60 KB with two images.
    pub(crate) fn split_fixture_wim() -> rufust_image::wim_split::fixture::Wim {
        use rufust_image::wim_split::fixture::{resource_bytes, wim, Resource};
        wim(
            vec![resource_bytes(90, 4000), resource_bytes(91, 3000)],
            (0..20)
                .map(|n| Resource {
                    bytes: resource_bytes(n, 1500 + n * 200),
                    compressed: n % 2 == 0,
                })
                .collect(),
            r#"<WIM><IMAGE INDEX="1"><NAME>Windows 11 Pro</NAME></IMAGE><IMAGE INDEX="2"><NAME>Windows 11 Home</NAME></IMAGE></WIM>"#,
            true,
            2,
        )
    }

    pub(crate) const SMALL_SPLIT: SplitLimits = SplitLimits {
        part_size: 16 * 1024,
        max_file: 16 * 1024,
    };

    pub(crate) fn wim_list(wim: &[u8]) -> Vec<u8> {
        let sum = crate::hex_lower(&crate::uefi_validation::md5_of(wim));
        format!("{sum}  ./sources/install.wim\n").into_bytes()
    }

    pub(crate) fn assert_split_list(root: &Path, parts: &[Vec<u8>]) {
        let list = std::fs::read_to_string(root.join("md5sum.txt")).expect("validation list");
        assert!(!list.contains("./sources/install.wim"));
        for (index, bytes) in parts.iter().enumerate() {
            let name = rufust_image::wim_split::part_name("install", index + 1);
            let sum = crate::hex_lower(&crate::uefi_validation::md5_of(bytes));
            let expected = format!("{sum}  ./sources/{name}");
            assert_eq!(
                list.lines().filter(|line| *line == expected).count(),
                1,
                "{name}"
            );
        }
    }

    /// Every part parses as a WIM of the same set, and their resources are
    /// the original's, byte for byte.
    pub(crate) fn assert_parts_rebuild(
        parts: &[Vec<u8>],
        original: &rufust_image::wim_split::fixture::Wim,
    ) {
        use rufust_image::wim_split::{read_blob_table, read_header, HDR_FLAG_SPANNED};
        let mut guid = None;
        let mut resources = Vec::new();
        let mut metadata = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let mut reader = part.clone();
            let header = read_header(&mut reader).expect("part header");
            assert_eq!(header.part_number as usize, index + 1);
            assert_eq!(header.total_parts as usize, parts.len());
            assert_ne!(header.flags & HDR_FLAG_SPANNED, 0);
            assert_eq!(*guid.get_or_insert(header.guid), header.guid);
            assert!(rufust_image::wim_split::fixture::integrity_matches(part));
            for blob in read_blob_table(&mut reader, &header, part.len() as u64).expect("table") {
                let at = blob.res.offset as usize;
                let stored = part[at..at + blob.res.size_in_wim as usize].to_vec();
                if blob.is_metadata() {
                    metadata.push(stored);
                } else {
                    resources.push((blob.hash, stored));
                }
            }
        }
        assert_eq!(metadata, original.metadata);
        assert_eq!(resources, original.resources);
    }

    #[test]
    fn fat32_media_gets_install_wim_as_verified_parts() {
        let dir = TempDir::new("split");
        let wim = split_fixture_wim();
        let (mut iso, listing) = listed(
            &dir,
            vec![
                Node::File("bootmgr", 1000),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("boot.wim", 5000),
                        Node::Bytes("install.wim", wim.bytes.clone()),
                    ],
                ),
            ],
        );
        TEST_SPLIT_LIMITS.with(|limits| limits.set(Some(SMALL_SPLIT)));
        let plan = plan_copy(&mut iso, &listing, FileSystem::Fat32, 4096, 64 * GIB).expect("plan");
        TEST_SPLIT_LIMITS.with(|limits| limits.set(None));
        let split = plan.split.as_ref().expect("install.wim is split");
        let parts = split.plan.part_count();
        assert!(parts >= 4, "{parts} parts");
        assert_eq!(
            plan.total_bytes,
            listing.total_file_bytes() - wim.bytes.len() as u64 + split.plan.total_bytes()
        );
        // NTFS and exFAT take install.wim whole.
        TEST_SPLIT_LIMITS.with(|limits| limits.set(Some(SMALL_SPLIT)));
        assert!(
            plan_copy(&mut iso, &listing, FileSystem::Ntfs, 4096, 64 * GIB)
                .expect("NTFS")
                .split
                .is_none()
        );
        TEST_SPLIT_LIMITS.with(|limits| limits.set(None));

        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume root");
        let cancel = CancellationToken::new();
        let mut last = 0;
        let mut details = Vec::new();
        let copies = copy_listing(
            &mut iso,
            &listing,
            &plan,
            &root,
            &cancel,
            &mut |done, detail| {
                last = done;
                if details.last().map(String::as_str) != Some(detail) {
                    details.push(detail.to_owned());
                }
            },
        )
        .expect("copy");
        assert_eq!(last, plan.total_bytes);
        assert!(
            details.contains(&"Splitting sources/install.wim".to_owned()),
            "{details:?}"
        );
        assert_eq!(copies.len(), 2 + parts);
        assert!(!root.join("sources/install.wim").exists());
        let written: Vec<Vec<u8>> = (0..parts)
            .map(|index| {
                let name = if index == 0 {
                    "install.swm".to_owned()
                } else {
                    format!("install{}.swm", index + 1)
                };
                let bytes = std::fs::read(root.join("sources").join(name)).expect("part");
                assert!(bytes.len() as u64 <= SMALL_SPLIT.max_file);
                bytes
            })
            .collect();
        assert_parts_rebuild(&written, &wim);
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");

        let mut corrupt = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("sources/install2.swm"))
            .expect("open part");
        corrupt.write_all(b"MSWIX").expect("corrupt part");
        let error = verify_copies(&copies, &root, &root, &cancel, &mut |_| {})
            .expect_err("a corrupt part must be detected")
            .to_string();
        assert!(error.contains("install2.swm"), "{error}");

        // Cancelling while a part is written stops the split.
        let cancelled_root = dir.0.join("cancelled");
        std::fs::create_dir(&cancelled_root).expect("second root");
        let result = copy_listing(
            &mut iso,
            &listing,
            &plan,
            &cancelled_root,
            &cancel,
            &mut |_, detail| {
                if detail.starts_with("Splitting") {
                    cancel.request();
                }
            },
        );
        assert!(matches!(result, Err(HelperError::Cancelled)));
        assert!(!cancelled_root.join("sources/install2.swm").exists());
    }

    #[test]
    fn copies_and_verifies_every_file_of_the_image() {
        let dir = TempDir::new("copy");
        let image_path = dir.0.join("windows.iso");
        std::fs::write(
            &image_path,
            fixture::udf(vec![
                Node::File("bootmgr", 1000),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("boot.wim", 70_000),
                        Node::File("install.wim", 200_000),
                    ],
                ),
                Node::Dir("efi", vec![Node::Dir("boot", vec![])]),
            ]),
        )
        .expect("write fixture");
        let mut iso = File::open(&image_path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        let whole = CopyPlan {
            split: None,
            total_bytes: listing.total_file_bytes(),
        };
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume root");

        let cancel = CancellationToken::new();
        let mut last = 0;
        let copies = copy_listing(
            &mut iso,
            &listing,
            &whole,
            &root,
            &cancel,
            &mut |done, _| last = done,
        )
        .expect("copy");
        assert_eq!(last, listing.total_file_bytes());
        assert_eq!(copies.len(), 3);
        assert!(root.join("efi/boot").is_dir());
        let bootmgr = std::fs::read(root.join("bootmgr")).expect("bootmgr");
        assert!(bootmgr
            .iter()
            .enumerate()
            .all(|(i, byte)| *byte == fixture::pattern(i as u64)));
        assert_eq!(
            std::fs::metadata(root.join("sources/install.wim"))
                .expect("install.wim")
                .len(),
            200_000
        );
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");

        let mut corrupt = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("sources/boot.wim"))
            .expect("open copy");
        corrupt.write_all(b"x").expect("corrupt copy");
        let error = verify_copies(&copies, &root, &root, &cancel, &mut |_| {})
            .expect_err("corruption must be detected")
            .to_string();
        assert!(error.contains("boot.wim"), "{error}");

        // A second copy never overwrites existing files.
        assert!(copy_listing(&mut iso, &listing, &whole, &root, &cancel, &mut |_, _| {}).is_err());
    }

    #[test]
    fn files_are_created_at_their_final_length_where_the_file_system_can() {
        let dir = TempDir::new("prealloc");
        let path = dir.0.join("file");
        let (mut file, outcome) = create_preallocated(&path, 300_000).expect("create");
        let length = file.metadata().expect("metadata").len();
        match outcome {
            // Windows sets the end of file; Linux allocates with fallocate(2).
            // (Whether the blocks are really reserved is the file system's
            // business, so this does not look at them.)
            Preallocation::Allocated => assert_eq!(length, 300_000),
            // A file system without fallocate leaves the file empty, never
            // half sized, and the copy goes on.
            Preallocation::Skipped => assert_eq!(length, 0),
        }
        // Either way the data lands in a file of exactly its size.
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        file.write_all(&data).expect("write");
        file.sync_all().expect("sync");
        drop(file);
        assert_eq!(std::fs::read(&path).expect("read"), data);
        // An existing file is never taken over.
        assert!(create_preallocated(&path, 10).is_err());
        // Nothing to reserve for an empty file.
        let (_, empty) = create_preallocated(&dir.0.join("empty"), 0).expect("empty");
        assert_eq!(empty, Preallocation::Allocated);
        assert_eq!(
            std::fs::metadata(dir.0.join("empty")).expect("empty").len(),
            0
        );
    }

    #[test]
    fn the_copy_hashes_md5_only_when_asked_and_reports_preallocation() {
        let dir = TempDir::new("copy-md5");
        let image_path = dir.0.join("windows.iso");
        std::fs::write(
            &image_path,
            fixture::udf(vec![
                Node::File("bootmgr", 1000),
                Node::Dir("sources", vec![Node::File("install.wim", 200_000)]),
            ]),
        )
        .expect("write fixture");
        let mut iso = File::open(&image_path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        let cancel = CancellationToken::new();
        let whole = CopyPlan {
            split: None,
            total_bytes: listing.total_file_bytes(),
        };

        let plain = dir.0.join("plain");
        std::fs::create_dir(&plain).expect("root");
        let (copies, report) = copy_listing_with(
            &mut iso,
            &listing,
            &whole,
            &plain,
            &cancel,
            CopyOptions::default(),
            &mut |_, _| {},
        )
        .expect("copy");
        assert!(copies.iter().all(|copy| copy.md5.is_none()));
        assert_eq!(report.preallocated + report.not_preallocated, 2);

        let hashed = dir.0.join("hashed");
        std::fs::create_dir(&hashed).expect("root");
        let (copies, _) = copy_listing_with(
            &mut iso,
            &listing,
            &whole,
            &hashed,
            &cancel,
            CopyOptions { md5: true },
            &mut |_, _| {},
        )
        .expect("copy");
        for copy in &copies {
            // The sum is of the bytes handed to the file system.
            let bytes = std::fs::read(&copy.path).expect("copy");
            let wanted: [u8; 16] = Md5::digest(&bytes).into();
            assert_eq!(copy.md5, Some(wanted), "{}", copy.path.display());
            assert!(copy.from_image);
        }
        assert_eq!(
            copies
                .iter()
                .filter_map(|copy| copy.list_as.as_deref())
                .collect::<Vec<_>>(),
            listing
                .entries
                .iter()
                .filter(|entry| !entry.is_dir)
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>()
        );
        // The summary names the shortfall and stays quiet otherwise.
        assert_eq!(CopyReport::default().summary(), None);
        assert!(CopyReport {
            preallocated: 3,
            not_preallocated: 1
        }
        .summary()
        .expect("summary")
        .starts_with("1 of 4 files"));
    }

    #[test]
    fn a_rewritten_file_keeps_its_place_and_gets_fresh_sums() {
        let mut record = CopiedFile::of(PathBuf::from("/media/a"), b"old");
        record.from_image = true;
        record.list_as = Some("a".into());
        record.rewrite(b"newer bytes");
        assert!(!record.from_image);
        assert_eq!(record.list_as.as_deref(), Some("a"));
        assert_eq!(record.size, 11);
        assert_eq!(
            record.sha256,
            <[u8; 32]>::from(Sha256::digest(b"newer bytes"))
        );
        assert_eq!(
            record.md5,
            Some(<[u8; 16]>::from(Md5::digest(b"newer bytes")))
        );
    }

    fn pe_stub(machine: u16) -> Vec<u8> {
        let mut bytes = vec![0u8; 0x200];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&machine.to_le_bytes());
        bytes
    }

    #[test]
    fn customization_adds_the_answer_file_and_upgrade_bypasses_and_stays_verifiable() {
        let dir = TempDir::new("customize");
        let image_path = dir.0.join("windows.iso");
        std::fs::write(
            &image_path,
            fixture::udf(vec![
                Node::Bytes("setup.exe", pe_stub(IMAGE_FILE_MACHINE_AMD64)),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("appraiserres.dll", 3000),
                        Node::File("install.wim", 5000),
                    ],
                ),
            ]),
        )
        .expect("write fixture");
        let mut iso = File::open(&image_path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        let whole = CopyPlan {
            split: None,
            total_bytes: listing.total_file_bytes(),
        };
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume root");
        let cancel = CancellationToken::new();
        let mut copies =
            copy_listing(&mut iso, &listing, &whole, &root, &cancel, &mut |_, _| {}).expect("copy");

        let options = rufust_helper_protocol::WindowsCustomization {
            bypass_requirements: true,
            no_online_account: true,
            ..Default::default()
        };
        let answer = crate::unattend::answer_file(
            &options,
            rufust_image::windows::WindowsArch::Amd64,
            "en-US",
        );
        let mut log = Vec::new();
        apply_customization(&root, &answer, true, 26100, &mut copies, &mut |line| {
            log.push(line)
        })
        .expect("customize");

        assert_eq!(
            std::fs::read_to_string(root.join("autounattend.xml")).expect("answer file"),
            answer.xml
        );
        assert_eq!(
            std::fs::metadata(root.join("sources/appraiserres.dll"))
                .expect("placeholder")
                .len(),
            0
        );
        assert_eq!(
            std::fs::metadata(root.join("sources/appraiserres.bak"))
                .expect("backup")
                .len(),
            3000
        );
        assert_eq!(
            std::fs::read(root.join("setup.dll")).expect("original setup"),
            pe_stub(IMAGE_FILE_MACHINE_AMD64)
        );
        assert_eq!(
            std::fs::read(root.join("setup.exe")).expect("wrapper"),
            SETUP_WRAPPER_X64
        );
        assert!(log.iter().any(|line| line.contains("bypass wrapper")));
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
        assert_eq!(
            copied_bytes(&copies),
            listing.total_file_bytes() + SETUP_WRAPPER_X64.len() as u64 + answer.xml.len() as u64
        );
    }

    /// Copy a Windows-like image whose `boot.wim` is a wimlib-built fixture.
    fn ca2023_media(dir: &TempDir, fonts: bool) -> (PathBuf, File, IsoListing, Vec<CopiedFile>) {
        use rufust_image::wim_read::fixture as wim;
        let microsoft = if fonts {
            vec![Node::Dir(
                "boot",
                vec![Node::Dir("fonts", vec![Node::File("wgl4_boot.ttf", 500)])],
            )]
        } else {
            vec![Node::Dir("boot", vec![])]
        };
        let image_path = dir.0.join("windows.iso");
        std::fs::write(
            &image_path,
            fixture::udf(vec![
                Node::File("bootmgr.efi", 2000),
                Node::Dir(
                    "efi",
                    vec![
                        Node::Dir("boot", vec![Node::File("bootx64.efi", 3000)]),
                        Node::Dir("microsoft", microsoft),
                    ],
                ),
                Node::Dir(
                    "sources",
                    vec![Node::Bytes("boot.wim", wim::BOOT_LZX.to_vec())],
                ),
            ]),
        )
        .expect("write fixture");
        let mut iso = File::open(&image_path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume root");
        let cancel = CancellationToken::new();
        let whole = CopyPlan {
            split: None,
            total_bytes: listing.total_file_bytes(),
        };
        let copies =
            copy_listing(&mut iso, &listing, &whole, &root, &cancel, &mut |_, _| {}).expect("copy");
        (root, iso, listing, copies)
    }

    fn setup_file(path: &str) -> Vec<u8> {
        rufust_image::wim_read::fixture::setup_files(true)
            .into_iter()
            .find(|(name, _)| *name == path)
            .expect("fixture file")
            .1
    }

    #[test]
    fn ca2023_bootloaders_replace_the_boot_files_and_stay_verifiable() {
        let dir = TempDir::new("ca2023");
        let (root, mut iso, listing, mut copies) = ca2023_media(&dir, true);
        let bootloaders = ca2023::extract(&mut iso, &listing).expect("boot.wim");
        let mut log = Vec::new();
        apply_ca2023_bootloaders(&root, &bootloaders, &mut copies, &mut |line| log.push(line))
            .expect("apply");

        let read = |path: &str| std::fs::read(root.join(path)).expect(path);
        assert_eq!(
            read("efi/boot/bootx64.efi"),
            setup_file("Windows/Boot/EFI_EX/bootmgfw_EX.efi")
        );
        assert_eq!(
            read("bootmgr.efi"),
            setup_file("Windows/Boot/EFI_EX/bootmgr_EX.efi")
        );
        assert_eq!(
            read("efi/microsoft/boot/fonts/wgl4_boot.ttf"),
            setup_file("Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf")
        );
        assert_eq!(
            read("efi/microsoft/boot/fonts/segmono_boot.ttf"),
            setup_file("Windows/Boot/Fonts_EX/segmono_boot_EX.ttf")
        );
        assert_eq!(
            log[0],
            "Replaced 4 EFI bootloader files with 'Windows UEFI CA 2023' compatible versions."
        );
        assert!(log[3].contains("Mosby"));

        // The records follow the new contents, so read-back verification
        // covers the replaced files, and no staging file is left behind.
        let cancel = CancellationToken::new();
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
        let new_bytes: u64 = [
            "Windows/Boot/EFI_EX/bootmgfw_EX.efi",
            "Windows/Boot/EFI_EX/bootmgr_EX.efi",
            "Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf",
            "Windows/Boot/Fonts_EX/segmono_boot_EX.ttf",
        ]
        .iter()
        .map(|path| setup_file(path).len() as u64)
        .sum();
        assert_eq!(
            copied_bytes(&copies),
            listing.total_file_bytes() - 3000 - 2000 - 500 + new_bytes
        );
        let staged = std::fs::read_dir(root.join("efi/boot"))
            .expect("efi/boot")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("rufust"))
            .count();
        assert_eq!(staged, 0);
    }

    #[test]
    fn ca2023_fonts_need_their_folder_and_failed_extraction_ignores_the_option() {
        let dir = TempDir::new("ca2023-nofonts");
        let (root, mut iso, listing, mut copies) = ca2023_media(&dir, false);
        let bootloaders = ca2023::extract(&mut iso, &listing).expect("boot.wim");
        let mut log = Vec::new();
        apply_ca2023_bootloaders(&root, &bootloaders, &mut copies, &mut |line| log.push(line))
            .expect("apply");
        assert!(
            log[0]
                .starts_with("WARNING: Could not copy 'efi/microsoft/boot/fonts/segmono_boot.ttf'"),
            "{log:?}"
        );
        assert!(log[1].starts_with("WARNING: Could not copy"), "{log:?}");
        assert!(
            log[2].starts_with("Replaced 2 EFI bootloader files"),
            "{log:?}"
        );
        assert!(!root.join("efi/microsoft/boot/fonts").exists());

        let original = std::fs::read(root.join("bootmgr.efi")).expect("bootmgr.efi");
        let ignored = ca2023::Bootloaders {
            image_index: 1,
            notes: vec!["WARNING: This image appears to be an UNOFFICIAL Windows ISO!".into()],
            files: Err("boot.wim image 1 has no Windows/Boot/EFI_EX".into()),
        };
        let mut log = Vec::new();
        apply_ca2023_bootloaders(&root, &ignored, &mut copies, &mut |line| log.push(line))
            .expect("apply");
        assert_eq!(log[1], ca2023::IGNORED_LOG);
        assert!(log[2].contains("EFI_EX"));
        assert_eq!(
            std::fs::read(root.join("bootmgr.efi")).expect("bootmgr.efi"),
            original
        );
        let cancel = CancellationToken::new();
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn older_builds_and_unknown_setup_architectures_keep_the_original_setup() {
        let dir = TempDir::new("no-wrapper");
        let root = dir.0.clone();
        let setup = pe_stub(0x014c);
        std::fs::write(root.join("setup.exe"), &setup).expect("setup");
        let mut copies = vec![CopiedFile::of(root.join("setup.exe"), &setup)];
        let answer = crate::unattend::answer_file(
            &rufust_helper_protocol::WindowsCustomization {
                no_data_collection: true,
                ..Default::default()
            },
            rufust_image::windows::WindowsArch::X86,
            "en-US",
        );
        let mut log = Vec::new();
        apply_customization(&root, &answer, true, 26100, &mut copies, &mut |line| {
            log.push(line)
        })
        .expect("customize");
        assert_eq!(std::fs::read(root.join("setup.exe")).expect("setup"), setup);
        assert!(log
            .iter()
            .any(|line| line.contains("Unsupported arch 0x14c")));
        assert!(root.join("sources/$OEM$/$$/Panther/unattend.xml").is_file());
        let cancel = CancellationToken::new();
        verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn setup_wrapper_matches_the_pinned_upstream_files() {
        let digest = |bytes: &[u8]| crate::hex_lower(&Sha256::digest(bytes));
        assert_eq!(
            digest(SETUP_WRAPPER_X64),
            "11df838dc69378187e1e1aaf32d34384157642d07096c6e49c1d0e7375634544"
        );
        assert_eq!(
            digest(SETUP_WRAPPER_ARM64),
            "14bd07f559513890a0f6565df3927392b4fe6b8e6fc3f5e832e9d69c8b7bb7eb"
        );
        assert_eq!(
            pe_machine(SETUP_WRAPPER_X64),
            Some(IMAGE_FILE_MACHINE_AMD64)
        );
        assert_eq!(
            pe_machine(SETUP_WRAPPER_ARM64),
            Some(IMAGE_FILE_MACHINE_ARM64)
        );
    }

    #[test]
    fn unsafe_destinations_are_refused() {
        let root = Path::new("/media/target");
        assert!(destination(root, "../escape").is_err());
        assert!(destination(root, "/etc/passwd").is_err());
        assert!(destination(root, "").is_err());
        assert_eq!(
            destination(root, "sources/boot.wim").expect("normal path"),
            root.join("sources/boot.wim")
        );
    }

    #[test]
    fn uefi_ntfs_payload_matches_the_pinned_upstream_files() {
        let mut hasher = Sha256::new();
        for (path, bytes) in UEFI_NTFS_FILES {
            hasher.update(path.as_bytes());
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        let total: usize = UEFI_NTFS_FILES.iter().map(|(_, bytes)| bytes.len()).sum();
        // Must fit the 1 MiB partition with FAT12 metadata.
        assert!(total < 1000 * 1024, "{total}");
        let digest: [u8; 32] = hasher.finalize().into();
        assert_eq!(
            crate::hex_lower(&digest),
            "110ae917ea8b33c6f0f13150d3eb0f8d1a3d987c20a21b62f01dd72a0f2476a7"
        );
        let dir = TempDir::new("uefi");
        write_uefi_ntfs_files(&dir.0).expect("write payload");
        assert_eq!(
            std::fs::read(dir.0.join("EFI/Boot/bootx64.efi")).expect("bootx64"),
            UEFI_NTFS_FILES
                .iter()
                .find(|(path, _)| *path == "EFI/Boot/bootx64.efi")
                .expect("bootx64 entry")
                .1
        );
    }

    #[test]
    fn mbr_boot_code_keeps_signature_and_partition_table() {
        let mut sector = [0u8; 512];
        sector[0x1b8..0x1bc].copy_from_slice(&[1, 2, 3, 4]);
        sector[0x1be] = 0x80;
        sector[0x1c2] = 0x07;
        patch_mbr(&mut sector).expect("patch MBR");
        assert_eq!(&sector[..MBR_WIN7.len()], MBR_WIN7);
        assert_eq!(&sector[0x1b8..0x1bc], &[1, 2, 3, 4]);
        assert_eq!((sector[0x1be], sector[0x1c2]), (0x80, 0x07));
        assert_eq!(&sector[0x1fe..], &[0x55, 0xaa]);
    }

    #[test]
    fn boot_records_keep_the_bios_parameter_block() {
        let mut ntfs = vec![0u8; BOOT_AREA_BYTES];
        ntfs[3..11].copy_from_slice(b"NTFS    ");
        ntfs[0x0b..0x54].fill(0xbb);
        ntfs[0x18..0x20].fill(0);
        patch_boot_record(&mut ntfs, FileSystem::Ntfs, 2048).expect("NTFS record");
        assert!(ntfs[0x0b..0x18].iter().all(|byte| *byte == 0xbb));
        assert!(ntfs[0x20..0x54].iter().all(|byte| *byte == 0xbb));
        assert_eq!(&ntfs[0x18..0x20], &[63, 0, 255, 0, 0, 8, 0, 0]);
        assert_eq!(&ntfs[0x54..0x54 + BR_NTFS_0X54.len()], BR_NTFS_0X54);
        assert_eq!(&ntfs[0x1fe..0x200], &[0x55, 0xaa]);

        let mut fat = vec![0u8; BOOT_AREA_BYTES];
        fat[0x0e..0x10].copy_from_slice(&32u16.to_le_bytes());
        fat[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        fat[0x47..0x52].copy_from_slice(b"CCCOMA_X64F");
        fat[0x52..0x5a].copy_from_slice(b"FAT32   ");
        fat[0xc52..0xc5a].copy_from_slice(b"FAT32   ");
        fat[0x18..0x1c].copy_from_slice(&[32, 0, 64, 0]);
        patch_boot_record(&mut fat, FileSystem::Fat32, 2048).expect("FAT32 record");
        assert_eq!(&fat[0x47..0x52], b"CCCOMA_X64F");
        assert_eq!(&fat[0x18..0x1c], &[32, 0, 64, 0], "real geometry is kept");
        for base in [0, 0xc00] {
            assert_eq!(&fat[base + 3..base + 11], b"MSWIN4.1");
            assert_eq!(fat[base + 0x40], 0x80);
            assert_eq!(&fat[base + 0x1c..base + 0x20], &2048u32.to_le_bytes());
            assert_eq!(&fat[base + 0x1800..base + 0x1a00], BR_FAT32PE_0X1800);
        }

        let mut blank = vec![0u8; BOOT_AREA_BYTES];
        assert!(patch_boot_record(&mut blank, FileSystem::Ntfs, 2048).is_err());
        assert!(patch_boot_record(&mut blank, FileSystem::Fat32, 2048).is_err());
    }

    #[test]
    fn the_bundled_rufus_mbr_is_the_upstream_array() {
        // SHA-256 of `mbr_rufus_0x0` from upstream Rufus 4.16 `mbr_rufus.h`.
        assert_eq!(
            crate::hex_lower(&Sha256::digest(bios::MBR_RUFUS)),
            "4fca7dcfac9f90390d00ab42c2e814952fbce41c83aa87c5c696e663efd60259"
        );
    }

    fn mbr_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0x1b8..0x1bc].copy_from_slice(&[9, 8, 7, 6]);
        sector[0x1be] = 0x80;
        sector[0x1c2] = 0x07;
        sector[0x1c6..0x1ca].copy_from_slice(&126u32.to_le_bytes());
        sector[0x1ca..0x1ce].copy_from_slice(&200_000u32.to_le_bytes());
        sector[0x1fe] = 0x55;
        sector[0x1ff] = 0xaa;
        sector
    }

    #[test]
    fn the_rufus_mbr_is_the_default_and_the_windows_7_mbr_its_opt_out() {
        // `use_rufus_mbr = TRUE`: no setting means the Rufus MBR.
        let mut sector = mbr_sector();
        let table = sector[0x1b8..0x1fe].to_vec();
        assert_eq!(
            install_mbr(&mut sector, &BiosBootOptions::default()).expect("Rufus MBR"),
            "Rufus MBR"
        );
        assert_eq!(&sector[..bios::BOOT_CODE_LEN], bios::MBR_RUFUS);
        // The first partition is marked for BIOS drive 0x80, not masqueraded.
        assert_eq!(sector[0x1be], 0x80);
        assert_eq!(&sector[0x1bf..0x1fe], &table[7..], "partition data kept");
        assert_eq!(&sector[0x1b8..0x1bc], &[9, 8, 7, 6], "disk signature kept");
        assert_eq!(bios::rufus_mbr_id(&sector), Some(0x80));

        // `DisableRufusMBR`: the Windows 7 MBR, with the table untouched.
        let options = BiosBootOptions {
            old_bios_fixes: false,
            disable_rufus_mbr: true,
        };
        let mut sector = mbr_sector();
        assert_eq!(
            install_mbr(&mut sector, &options).expect("Windows 7 MBR"),
            "Windows 7 MBR"
        );
        assert_eq!(&sector[..MBR_WIN7.len()], MBR_WIN7);
        assert_eq!(&sector[0x1b8..0x1fe], &table[..]);
        assert_eq!(bios::rufus_mbr_id(&sector), None);

        // The old-BIOS fixes do not choose the MBR.
        let fixes = BiosBootOptions {
            old_bios_fixes: true,
            disable_rufus_mbr: false,
        };
        let mut sector = mbr_sector();
        assert_eq!(install_mbr(&mut sector, &fixes).expect("MBR"), "Rufus MBR");

        // No partition for the Rufus MBR to boot is an error, not a blank MBR.
        assert!(install_mbr(&mut [0u8; 512], &BiosBootOptions::default()).is_err());
    }

    #[test]
    fn the_old_bios_layout_adds_the_extra_partition_to_the_mbr_entries() {
        let geometry = Geometry::new(512, 63);
        let disk = 100_000 * 63 * 512;
        let compat = plan_old_bios_layout(disk, geometry, None, false).expect("layout");
        assert_eq!(compat.data.offset, 126 * 512);
        assert_eq!(compat.uefi_ntfs, None);
        assert_eq!(compat.compat.expect("compat").size, 63 * 512);
        let entries = mbr_entries(&compat, FileSystem::Ntfs, 512).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!((entries[0].flag, entries[0].kind), (0x80, 0x07));
        assert_eq!(entries[0].first_sector, 126);
        assert_eq!((entries[1].flag, entries[1].kind), (0, 0xea));
        assert_eq!(entries[1].first_sector, 99_999 * 63);
        assert_eq!(entries[1].sectors, 63);
        assert_eq!(
            u64::from(entries[0].first_sector + entries[0].sectors),
            compat.compat.expect("compat").offset / 512,
            "the data partition runs right up to the extra one"
        );

        let uefi = plan_old_bios_layout(disk, geometry, None, true).expect("layout");
        let entries = mbr_entries(&uefi, FileSystem::Ntfs, 512).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1].kind, 0xef,
            "UEFI:NTFS replaces the compat partition"
        );
        assert!(uefi.compat.is_none());
        let fat = mbr_entries(&compat, FileSystem::Fat32, 512).expect("entries");
        assert_eq!(fat[0].kind, 0x0c);

        // The layout without the fixes is untouched: one MiB in, nothing extra.
        let plain = plan_layout(disk, 512, PartitionScheme::Mbr, false).expect("layout");
        assert_eq!((plain.data.offset, plain.compat), (MIB, None));
    }

    #[test]
    fn plans_use_the_old_bios_layout_only_when_asked() {
        use crate::engine::{plan_iso_media, IsoMedia, IsoOptions, Reporter, WindowsMediaPlan};

        fn windows(
            media: Result<IsoMedia<'_>, HelperError>,
        ) -> Result<Box<WindowsMediaPlan<'_>>, HelperError> {
            media.map(|media| match media {
                IsoMedia::Windows(plan) => plan,
                IsoMedia::Linux(_) => panic!("a Windows image"),
            })
        }
        use rufust_core::progress::JobId;
        use rufust_helper_protocol::FormatSpec;

        let dir = TempDir::new("old-bios");
        let iso_path = dir.0.join("windows.iso");
        std::fs::write(
            &iso_path,
            fixture::udf(vec![
                Node::File("bootmgr", 4096),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 9000)])],
                ),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("boot.wim", 70_000),
                        Node::File("install.wim", 3_000_000),
                    ],
                ),
            ]),
        )
        .expect("write ISO fixture");
        let source = File::open(&iso_path).expect("open ISO");
        let mut sink: crate::EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 9,
        };
        let mut format = FormatSpec {
            scheme: PartitionScheme::Mbr,
            boot_mode: BootMode::Dual,
            filesystem: FileSystem::Fat32,
            label: "WIN".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: BiosBootOptions::default(),
            extended_label: None,
        };
        let geometry = Geometry::new(512, 63);
        let disk = 4 * GIB / (63 * 512) * (63 * 512);
        let plain = windows(plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            disk,
            geometry,
            &mut report,
        ))
        .expect("plain plan");
        assert_eq!(plain.layout.data.offset, MIB);
        assert_eq!(plain.layout.compat, None);

        format.bios.old_bios_fixes = true;
        let fixed = windows(plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            disk,
            geometry,
            &mut report,
        ))
        .expect("old-BIOS plan");
        // Upstream aligns to the cluster size the file system defaults to (4 KB
        // for FAT32 here), not to 512: two 4096-aligned tracks, 128 sectors.
        assert_eq!(fixed.layout.data.offset, 65_536);
        assert_eq!(fixed.layout.data.size % 4096, 0);
        assert_eq!(fixed.layout.compat.expect("compat").offset, disk - 63 * 512);
        assert_eq!(fixed.layout.uefi_ntfs, None, "FAT32 needs no UEFI:NTFS");

        // A chosen cluster size is what it aligns to: 512 gives 126 sectors.
        format.cluster_size = Some(512);
        let small = windows(plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            disk,
            geometry,
            &mut report,
        ))
        .expect("512-byte cluster plan");
        assert_eq!(small.layout.data.offset, 126 * 512);
        format.cluster_size = None;

        // NTFS for BIOS or UEFI keeps UEFI:NTFS, and so drops the extra partition.
        format.filesystem = FileSystem::Ntfs;
        let ntfs = windows(plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            disk,
            geometry,
            &mut report,
        ))
        .expect("NTFS plan");
        assert!(ntfs.layout.uefi_ntfs.is_some());
        assert_eq!(ntfs.layout.compat, None);
        // NTFS needs the partition to start on a multiple of its 4096-byte
        // clusters or Windows refuses to format it.
        assert_eq!(ntfs.layout.data.offset, 65_536);
        assert_eq!(ntfs.layout.data.offset % 4096, 0);
        assert_eq!(ntfs.layout.data.size % 4096, 0);

        // The options only make sense where a BIOS boots the disk.
        format.boot_mode = BootMode::Uefi;
        assert!(windows(plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            disk,
            geometry,
            &mut report,
        ))
        .is_err());
    }
}
