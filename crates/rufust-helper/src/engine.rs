//! Code shared by the udisks2 and Windows disk engines: progress reporting,
//! the target's blocking risks, the raw bad-block and read-back loops, and
//! the platform-neutral steps of ISO file-copy media (Windows and Linux).
//!
//! Each engine keeps its own device access, locking, mounting, and flushing.
//! The loops here reach the device only through closures the engine supplies,
//! with buffers it allocates (the Windows engine needs sector-aligned ones).

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

use rufust_boot::bios::{self, Geometry};
use rufust_boot::dos_locale::DosLocale;
use rufust_boot::fat::{DosTimestamp, FatKind, VolumeIo};
use rufust_boot::freedos;
use rufust_core::device::{BlockDevice, DeviceRisk};
use rufust_core::plan::{BadBlockPasses, BiosBootOptions, BootMode, FileSystem};
use rufust_helper_protocol::{FormatSpec, HelperEvent, WindowsCustomization};
use rufust_image::windows::InstallSplit;
use rufust_image::{ca2023, isofs};
use sha2::{Digest, Sha256};

use crate::linux_media;
use crate::windows_media::{self as winmedia, CopiedFile};
use crate::{
    check_cancel, emit, progress, uefi_validation, unattend, Cancellability, CancellationToken,
    EventSink, HelperError, JobId, ProgressStage, ProgressUnit,
};

pub(crate) const MIB: u64 = 1024 * 1024;

/// Risks that make a target unusable even after unmounting.
const BLOCKING_RISKS: [DeviceRisk; 8] = [
    DeviceRisk::ContainsRoot,
    DeviceRisk::ContainsBoot,
    DeviceRisk::ContainsSwap,
    DeviceRisk::ActiveRaidMember,
    DeviceRisk::ActiveVolumeMember,
    DeviceRisk::ReadOnly,
    DeviceRisk::HasDependents,
    DeviceRisk::IdentityUnstable,
];

/// Refuse a revalidated target that carries any blocking risk.
pub(crate) fn refuse_blocking_risks(block: &BlockDevice) -> Result<(), HelperError> {
    for risk in BLOCKING_RISKS {
        if block.has_risk(risk) {
            return Err(HelperError::Revalidation(format!(
                "target has blocking risk: {risk:?}"
            )));
        }
    }
    Ok(())
}

/// Stage and byte progress for one job.
pub(crate) struct Reporter<'a> {
    pub(crate) job_id: JobId,
    pub(crate) sink: &'a mut EventSink,
    pub(crate) step: u64,
    pub(crate) total: u64,
}

impl Reporter<'_> {
    pub(crate) fn stage(&mut self, stage: ProgressStage, detail: &str) {
        let event = progress(
            self.job_id,
            stage,
            self.step,
            Some(self.total),
            Some(detail.to_owned()),
        );
        emit(self.sink, event);
        self.step = (self.step + 1).min(self.total);
    }

    pub(crate) fn log(&mut self, line: impl Into<String>) {
        let event = HelperEvent::Log {
            job_id: self.job_id,
            line: line.into(),
        };
        emit(self.sink, event);
    }

    pub(crate) fn bytes(
        &mut self,
        stage: ProgressStage,
        meter: &mut Meter,
        done: u64,
        detail: &str,
    ) {
        if !meter.due(done) {
            return;
        }
        let event = HelperEvent::Progress {
            job_id: self.job_id,
            stage,
            unit: ProgressUnit::Bytes,
            completed: done,
            total: Some(meter.total),
            bytes_per_second: Some(meter.rate(done)),
            detail: Some(detail.to_owned()),
            cancellability: Cancellability::Immediate,
        };
        emit(self.sink, event);
    }
}

pub(crate) struct Meter {
    pub(crate) total: u64,
    started: Instant,
    last: Option<Instant>,
}

impl Meter {
    pub(crate) fn new(total: u64) -> Self {
        Self {
            total,
            started: Instant::now(),
            last: None,
        }
    }

    pub(crate) fn due(&mut self, done: u64) -> bool {
        let now = Instant::now();
        if done < self.total
            && self
                .last
                .is_some_and(|last| now.duration_since(last) < Duration::from_millis(200))
        {
            return false;
        }
        self.last = Some(now);
        true
    }

    pub(crate) fn rate(&self, done: u64) -> u64 {
        (done as f64 / self.started.elapsed().as_secs_f64().max(0.001)) as u64
    }
}

/// The Windows User Experience choices, prepared before anything is written.
pub(crate) struct CustomizationPlan {
    pub(crate) answer: unattend::AnswerFile,
    /// The Windows build of the install image.
    pub(crate) build: u32,
    /// The 'Windows UEFI CA 2023' signed files, already read from
    /// `sources/boot.wim`, when that option is chosen.
    pub(crate) ca2023: Option<ca2023::Bootloaders>,
}

/// Read the image's Windows details and refuse customization it cannot take.
pub(crate) fn customization_plan(
    iso: &mut File,
    listing: &isofs::IsoListing,
    options: &WindowsCustomization,
) -> Result<CustomizationPlan, HelperError> {
    let windows = rufust_image::windows::inspect(iso, listing)
        .filter(|windows| windows.is_windows_10_or_later())
        .ok_or_else(|| {
            HelperError::Operation(
                "Windows User Experience options need Windows 10 or later media".into(),
            )
        })?;
    if windows.has_panther_unattend || listing.has_file(unattend::ROOT_ANSWER_FILE) {
        return Err(HelperError::Operation(
            "this image already has its own answer file".into(),
        ));
    }
    if let Some(index) = options.silent_install_index {
        if !windows
            .editions
            .iter()
            .any(|edition| edition.index == index)
        {
            return Err(HelperError::Operation(format!(
                "this image has no Windows edition {index}"
            )));
        }
    }
    let arch = windows.arch.ok_or_else(|| {
        HelperError::Operation("the Windows architecture of this image is unknown".into())
    })?;
    let language = windows.setup_language.as_deref().unwrap_or("en-US");
    let ca2023 = if options.use_ca2023_bootloaders {
        // Upstream offers the option for these images only.
        if !(windows.is_windows_11() && windows.build >= ca2023::MIN_BUILD) {
            return Err(HelperError::Operation(format!(
                "the Windows CA 2023 bootloaders need Windows 11 media of build {} or later",
                ca2023::MIN_BUILD
            )));
        }
        // Read them now, so that an unreadable boot.wim stops the operation
        // before the target is touched.
        Some(ca2023::extract(iso, listing).map_err(|error| {
            HelperError::Operation(format!("Could not open '{}': {error}", ca2023::BOOT_WIM))
        })?)
    } else {
        None
    };
    Ok(CustomizationPlan {
        answer: unattend::answer_file(options, arch, language),
        build: windows.build,
        ca2023,
    })
}

/// Bytes per bad-block write and read; both buffers must be this long.
pub(crate) const BAD_BLOCK_CHUNK: usize = 4 * MIB as usize;
/// Upstream's `BADBLOCK_BLOCK_SIZE`: the unit its test counts failures in and
/// stamps with a block number.
const BAD_BLOCK_BLOCK: usize = 512 * 1024;
/// Upstream's `BB_BAD_BLOCKS_THRESHOLD`: the test stops at this many bad blocks.
const BAD_BLOCK_LIMIT: usize = 256;
/// Bytes of a block number stamped into a block, as upstream's `blk64_t`.
const BLOCK_STAMP: usize = 8;
/// Bytes per read-back verification read; the buffer must be this long.
pub(crate) const VERIFY_CHUNK: usize = 4 * MIB as usize;

/// Write all of the bytes at a device offset.
pub(crate) type WriteAt<'a> = dyn FnMut(u64, &[u8]) -> Result<(), HelperError> + 'a;
/// Fill the whole buffer from a device offset; a short read is an error.
pub(crate) type ReadAt<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), HelperError> + 'a;

/// Positional access to the whole target device, supplied by an engine.
pub(crate) struct RawDisk<'a> {
    pub(crate) write_at: &'a mut WriteAt<'a>,
    pub(crate) read_at: &'a mut ReadAt<'a>,
    /// Make the writes durable so that the reads after it reach the device.
    pub(crate) flush: &'a mut dyn FnMut() -> Result<(), HelperError>,
}

/// Upstream's `pattern_fill`: repeat the pattern's big-endian bytes, without
/// its leading zero bytes, across the buffer.
fn fill_pattern(buffer: &mut [u8], pattern: u32) {
    let bytes = pattern.to_be_bytes();
    let unit = &bytes[(pattern.leading_zeros() as usize / 8).min(bytes.len() - 1)..];
    let first = unit.len().min(buffer.len());
    buffer[..first].copy_from_slice(&unit[..first]);
    // Double what is filled: its length is always a whole number of units, so
    // each copy continues the pattern in phase.
    let mut filled = first;
    while filled < buffer.len() {
        let count = filled.min(buffer.len() - filled);
        buffer.copy_within(..count, filled);
        filled += count;
    }
}

/// Write each block's number, at the same offset in every block, over the
/// pattern, as upstream does in its first pass when its fake-drive check is
/// on. Without it a drive that only has a fraction of the advertised space
/// and wraps around would read back every block as it was written.
fn stamp_block_numbers(buffer: &mut [u8], device_offset: u64, stamp_offset: usize) {
    let first = device_offset / BAD_BLOCK_BLOCK as u64;
    for (index, block) in buffer.chunks_mut(BAD_BLOCK_BLOCK).enumerate() {
        if let Some(slot) = block.get_mut(stamp_offset..stamp_offset + BLOCK_STAMP) {
            slot.copy_from_slice(&(first + index as u64).to_le_bytes());
        }
    }
}

/// Where in each block the numbers go: random, so a fake drive cannot be
/// built to keep them.
fn random_stamp_offset() -> usize {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    (random % (BAD_BLOCK_BLOCK - BLOCK_STAMP + 1) as u64) as usize
}

/// What a bad-block run found, in 512-byte sectors and upstream's blocks.
#[derive(Default)]
struct BadBlockTally {
    sectors: u64,
    blocks: std::collections::BTreeSet<u64>,
}

impl BadBlockTally {
    /// Compare one chunk read from `offset` with what was written.
    fn compare(&mut self, offset: u64, expected: &[u8], actual: &[u8]) {
        for (index, (want, got)) in expected.chunks(512).zip(actual.chunks(512)).enumerate() {
            if want != got {
                self.fail(offset + index as u64 * 512, 512);
            }
        }
    }

    /// Count `length` bytes at `offset` as unreadable or unwritable.
    fn fail(&mut self, offset: u64, length: u64) {
        let (first, last) = (
            offset / BAD_BLOCK_BLOCK as u64,
            (offset + length - 1) / BAD_BLOCK_BLOCK as u64,
        );
        self.sectors += length.div_ceil(512);
        self.blocks.extend(first..=last);
    }

    fn too_many(&self) -> bool {
        self.blocks.len() >= BAD_BLOCK_LIMIT
    }
}

/// Upstream's `BadBlocks`: for each pattern of the chosen passes, write it
/// over the first `size` bytes, flush, then read it back and compare. The
/// first pass also stamps every block with its number, so a drive that wraps
/// around is caught. Bad sectors are counted in 512-byte units, a failed
/// read counts every unit of its chunk as bad, a failed write ends the test,
/// and the test stops early at upstream's threshold of 256 bad 512 KiB blocks.
///
/// A device that passes has its first and last MiB zeroed again, as upstream
/// does before it repartitions, so the pattern left behind cannot be read as
/// a partition table.
pub(crate) fn test_bad_blocks(
    passes: BadBlockPasses,
    size: u64,
    written: &mut [u8],
    read: &mut [u8],
    disk: RawDisk<'_>,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    let chunk = BAD_BLOCK_CHUNK as u64;
    let patterns = passes.patterns();
    let stamp_offset = random_stamp_offset();
    report.stage(ProgressStage::TestingMedia, "Checking for bad blocks");
    report.log(format!("Bad-block test: {}", passes.label()));
    let mut meter = Meter::new(size * 2 * patterns.len() as u64);
    let mut done = 0u64;
    let mut tally = BadBlockTally::default();
    for (index, &pattern) in patterns.iter().enumerate() {
        let (number, stamped) = (index + 1, index == 0);
        let pass = format!("pass {number} of {}", patterns.len());
        report.log(format!("Bad-block test: {pass}, pattern 0x{pattern:02X}"));
        fill_pattern(written, pattern);
        let mut offset = 0;
        while offset < size {
            check_cancel(cancel)?;
            let length = chunk.min(size - offset) as usize;
            if stamped {
                stamp_block_numbers(&mut written[..length], offset, stamp_offset);
            }
            (disk.write_at)(offset, &written[..length])?;
            offset += length as u64;
            done += length as u64;
            let label = format!(
                "Bad-block test: {pass}, writing 0x{pattern:02X}{}",
                found(&tally)
            );
            report.bytes(ProgressStage::TestingMedia, &mut meter, done, &label);
        }
        (disk.flush)()?;
        let mut offset = 0;
        while offset < size {
            check_cancel(cancel)?;
            let length = chunk.min(size - offset) as usize;
            if stamped {
                stamp_block_numbers(&mut written[..length], offset, stamp_offset);
            }
            match (disk.read_at)(offset, &mut read[..length]) {
                Ok(()) => tally.compare(offset, &written[..length], &read[..length]),
                Err(_) => tally.fail(offset, length as u64),
            }
            offset += length as u64;
            done += length as u64;
            let label = format!(
                "Bad-block test: {pass}, reading 0x{pattern:02X}{}",
                found(&tally)
            );
            report.bytes(ProgressStage::TestingMedia, &mut meter, done, &label);
            stop_if_too_many(&tally)?;
        }
    }
    if tally.sectors > 0 {
        return Err(HelperError::Operation(format!(
            "bad-block test found {} unreliable sectors in {} blocks; this device should not be used",
            tally.sectors,
            tally.blocks.len()
        )));
    }
    // The pattern of the last pass is still on the device.
    let edge = size.min(MIB) as usize;
    written[..edge].fill(0);
    (disk.write_at)(0, &written[..edge])?;
    (disk.write_at)(size - edge as u64, &written[..edge])?;
    (disk.flush)()?;
    report.log("Bad-block test passed.");
    Ok(())
}

fn found(tally: &BadBlockTally) -> String {
    match tally.sectors {
        0 => String::new(),
        sectors => format!(", {sectors} bad sectors"),
    }
}

fn stop_if_too_many(tally: &BadBlockTally) -> Result<(), HelperError> {
    if tally.too_many() {
        return Err(HelperError::Operation(format!(
            "bad-block test found {} unreliable sectors in {BAD_BLOCK_LIMIT} blocks and was \
             stopped; this device should not be used",
            tally.sectors
        )));
    }
    Ok(())
}

/// Hash the first `size` bytes of the device and compare with `expected`.
/// Each read is rounded up to whole `align`-byte units (1 for none); only the
/// first `size` bytes are hashed. `progress` gets the bytes checked so far.
pub(crate) fn verify_hash(
    size: u64,
    expected: &[u8; 32],
    buffer: &mut [u8],
    align: u64,
    read_at: &mut ReadAt<'_>,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(), HelperError> {
    let chunk = VERIFY_CHUNK as u64;
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    while offset < size {
        check_cancel(cancel)?;
        let wanted = (size - offset).min(chunk);
        let length = wanted.div_ceil(align) * align;
        read_at(offset, &mut buffer[..length as usize])?;
        hasher.update(&buffer[..wanted as usize]);
        offset += wanted;
        progress(offset);
    }
    let actual: [u8; 32] = hasher.finalize().into();
    if actual != *expected {
        return Err(HelperError::Operation(
            "verification hash did not match the written image".into(),
        ));
    }
    Ok(())
}

/// The data partition's first sector as the boot record records it.
pub(crate) fn boot_record_start(data_offset: u64, sector: u64) -> Result<u32, HelperError> {
    u32::try_from(data_offset / sector)
        .map_err(|_| HelperError::Operation("partition start is beyond MBR reach".into()))
}

/// One partition reached through an engine's own raw access to the disk.
/// Offsets are relative to the partition and never pass its end.
pub(crate) struct VolumeAt<'a> {
    pub(crate) size: u64,
    pub(crate) read: &'a mut dyn FnMut(u64, &mut [u8]) -> std::io::Result<()>,
    pub(crate) write: &'a mut dyn FnMut(u64, &[u8]) -> std::io::Result<()>,
}

impl VolumeAt<'_> {
    fn check(&self, offset: u64, length: usize) -> std::io::Result<()> {
        if offset
            .checked_add(length as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(std::io::Error::other(
                "access beyond the end of the partition",
            ));
        }
        Ok(())
    }
}

impl VolumeIo for VolumeAt<'_> {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> std::io::Result<()> {
        self.check(offset, buffer.len())?;
        (self.read)(offset, buffer)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> std::io::Result<()> {
        self.check(offset, bytes.len())?;
        (self.write)(offset, bytes)
    }
}

/// DOS media keeps only 512-byte sectors.
pub(crate) fn require_dos_sectors(sector_size: u32) -> Result<(), HelperError> {
    if sector_size != 512 {
        return Err(HelperError::Operation(
            "FreeDOS needs a drive with 512-byte sectors".into(),
        ));
    }
    Ok(())
}

/// Install the FreeDOS boot record and files on a new FAT volume that starts
/// at sector `partition_start`, as upstream `WritePBR` and `ExtractFreeDOS`
/// do, and return the FAT type the volume came out as.
pub(crate) fn install_freedos(
    volume: &mut VolumeAt<'_>,
    partition_start: u32,
    locale: &DosLocale,
    log: &mut dyn FnMut(String),
) -> Result<FatKind, HelperError> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let stamp = DosTimestamp::from_unix(i64::try_from(now).unwrap_or(0));
    let installed = freedos::install(volume, partition_start, locale, stamp)?;
    log(format!(
        "Using the FreeDOS {} partition boot record",
        installed.kind.as_str()
    ));
    log(format!(
        "Wrote {} FreeDOS files ({} bytes)",
        installed.files, installed.bytes
    ));
    log(format!("Will use DOS {}", locale.describe()));
    Ok(installed.kind)
}

/// Read the boot record and every FreeDOS file back from the device.
pub(crate) fn verify_freedos(
    volume: &mut VolumeAt<'_>,
    locale: &DosLocale,
) -> Result<(), HelperError> {
    Ok(freedos::verify(volume, locale)?)
}

/// The MBR of FreeDOS media: the first partition active and typed for `kind`
/// (keeping the partition table), then the boot code `WriteMBR` falls back
/// to for it: upstream's Rufus MBR (`use_rufus_mbr`), or the Windows 7 MBR
/// once the Rufus MBR is disabled. Returns the name for the log.
pub(crate) fn patch_freedos_mbr(
    sector: &mut [u8],
    kind: FatKind,
    bios: &BiosBootOptions,
) -> Result<&'static str, HelperError> {
    freedos::mark_partition(sector, kind)?;
    winmedia::install_mbr(sector, bios)
}

/// Room FreeDOS media needs at least in its partition, besides the system
/// files: FormatEx refuses FAT32 under 32 MB anyway.
const FREEDOS_MIN_DATA: u64 = 2 * MIB;

/// The partitions of FreeDOS media. By default one partition from 1 MiB to the
/// last whole MiB; with "Add fixes for old BIOSes", which upstream enables for
/// every bootable MBR media, upstream's arithmetic: two tracks in, rounded up
/// to the file system's cluster size, and the one-track 0xEA partition last.
pub(crate) fn plan_freedos_layout(
    format: &FormatSpec,
    disk_size: u64,
    geometry: Geometry,
    log: &mut dyn FnMut(String),
) -> Result<winmedia::Layout, HelperError> {
    if !format.bios.old_bios_fixes {
        let end = disk_size / MIB * MIB;
        if end <= 2 * MIB {
            return Err(HelperError::Operation("the device is too small".into()));
        }
        return Ok(winmedia::Layout {
            data: winmedia::Span {
                offset: MIB,
                size: end - MIB,
            },
            uefi_ntfs: None,
            compat: None,
        });
    }
    let cluster = bios::effective_cluster_size(
        format.filesystem,
        format.cluster_size,
        disk_size,
        geometry.sector_size,
    );
    let layout = winmedia::plan_old_bios_layout_for(
        disk_size,
        geometry,
        Some(cluster),
        false,
        FREEDOS_MIN_DATA,
    )?;
    log(format!(
        "Old BIOS fixes: FreeDOS partition at sector {} (aligned to {cluster}-byte clusters), \
         BIOS Compatibility partition at sector {}",
        layout.data.offset / u64::from(geometry.sector_size),
        layout
            .compat
            .map_or(0, |span| span.offset / u64::from(geometry.sector_size))
    ));
    Ok(layout)
}

/// Windows installer media as planned before anything is written.
pub(crate) struct WindowsMediaPlan<'a> {
    pub(crate) needs: winmedia::Requirements,
    pub(crate) layout: winmedia::Layout,
    iso: File,
    listing: isofs::IsoListing,
    copy: winmedia::CopyPlan,
    customization: Option<(CustomizationPlan, &'a WindowsCustomization)>,
    /// Runtime UEFI media validation, when asked for.
    validation: Option<uefi_validation::Plan>,
    /// The data volume's file system: only NTFS has the contiguity problem
    /// preallocation works around.
    filesystem: FileSystem,
}

/// ISO file-copy media as planned before anything is written: Windows
/// installer media, or a Linux (or other) image with Syslinux/GRUB.
pub(crate) enum IsoMedia<'a> {
    Windows(Box<WindowsMediaPlan<'a>>),
    Linux(Box<linux_media::LinuxMediaPlan>),
}

impl IsoMedia<'_> {
    pub(crate) fn needs(&self) -> winmedia::Requirements {
        match self {
            Self::Windows(plan) => plan.needs,
            Self::Linux(plan) => plan.needs,
        }
    }

    pub(crate) fn layout(&self) -> winmedia::Layout {
        match self {
            Self::Windows(plan) => plan.layout,
            Self::Linux(plan) => plan.layout,
        }
    }

    pub(crate) fn is_windows(&self) -> bool {
        matches!(self, Self::Windows(_))
    }

    /// What the copy stage says it copies.
    pub(crate) fn copy_detail(&self) -> &'static str {
        if self.is_windows() {
            "Copying Windows files"
        } else {
            "Copying ISO files"
        }
    }
}

/// Whether an image listing is Windows installer media, as the image scan
/// decides it (an `install.wim`/`.esd`/`.swm` in `sources`).
fn lists_windows(listing: &isofs::IsoListing) -> bool {
    [
        "sources/install.wim",
        "sources/install.esd",
        "sources/install.swm",
    ]
    .iter()
    .any(|path| listing.has_file(path))
}

/// What the request asks of ISO file-copy media besides the layout.
#[derive(Clone, Copy)]
pub(crate) struct IsoOptions<'a> {
    /// The Windows User Experience choices, for Windows installer media.
    pub(crate) customization: Option<&'a WindowsCustomization>,
    /// Runtime UEFI media validation: it needs a UEFI loader to put the
    /// validator in front of.
    pub(crate) validate: bool,
}

/// Check the image and the target and plan the layout, before the first
/// write: Windows installer media or a Linux (or other) image. `geometry` is
/// the engine's logical sector size and sectors per track, which the layout of
/// the old-BIOS fixes aligns to, and `source_path` the image path the request
/// named (only its file name is used, as upstream does for netinstall media).
pub(crate) fn plan_iso_media<'a>(
    source: &File,
    source_path: &Path,
    format: &FormatSpec,
    options: IsoOptions<'a>,
    disk_size: u64,
    geometry: Geometry,
    report: &mut Reporter<'_>,
) -> Result<IsoMedia<'a>, HelperError> {
    let mut iso = source.try_clone()?;
    let listing = isofs::list(&mut iso)?
        .ok_or_else(|| HelperError::Operation("the ISO file system could not be read".into()))?;
    if lists_windows(&listing) {
        return plan_windows_media(iso, listing, format, options, disk_size, geometry, report)
            .map(|plan| IsoMedia::Windows(Box::new(plan)));
    }
    if options.customization.is_some() {
        return Err(HelperError::Operation(
            "Windows User Experience options need Windows installer media".into(),
        ));
    }
    let name = source_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let plan = linux_media::plan(
        iso,
        listing,
        format,
        linux_media::Source {
            name: &name,
            validate: options.validate,
        },
        disk_size,
        geometry,
        &mut |line| report.log(line),
    )?;
    Ok(IsoMedia::Linux(Box::new(plan)))
}

/// The cluster size the data volume will have: the chosen one, or the file
/// system's default for the drive.
pub(crate) fn data_cluster_size(format: &FormatSpec, disk_size: u64, geometry: Geometry) -> u32 {
    bios::effective_cluster_size(
        format.filesystem,
        format.cluster_size,
        disk_size,
        geometry.sector_size,
    )
}

/// The partitions of ISO file-copy media, Windows or Linux alike: upstream's
/// default layout, or with "Add fixes for old BIOSes" (which upstream offers
/// for any image a BIOS boots from MBR) its track- and cluster-aligned one
/// with the extra partition at the end.
pub(crate) fn plan_iso_layout(
    format: &FormatSpec,
    needs: winmedia::Requirements,
    disk_size: u64,
    geometry: Geometry,
    log: &mut dyn FnMut(String),
) -> Result<winmedia::Layout, HelperError> {
    if !format.bios.old_bios_fixes {
        return winmedia::plan_layout(
            disk_size,
            u64::from(geometry.sector_size),
            format.scheme,
            needs.uefi_ntfs,
        );
    }
    if !needs.bios_boot {
        return Err(HelperError::Operation(
            "the old-BIOS fixes need a target system that a BIOS boots".into(),
        ));
    }
    // `CreatePartition` aligns to the cluster size the drive properties show,
    // which is the file system's default unless another one was chosen. NTFS
    // refuses a partition that does not start on a multiple of its clusters.
    let cluster = data_cluster_size(format, disk_size, geometry);
    let layout =
        winmedia::plan_old_bios_layout(disk_size, geometry, Some(cluster), needs.uefi_ntfs)?;
    log(format!(
        "Old BIOS fixes: data partition at sector {} (aligned to {cluster}-byte clusters){}",
        layout.data.offset / u64::from(geometry.sector_size),
        match layout.compat {
            Some(span) => format!(
                ", BIOS Compatibility partition at sector {}",
                span.offset / u64::from(geometry.sector_size)
            ),
            None => String::new(),
        }
    ));
    Ok(layout)
}

/// Windows media: the boot files the target system needs, a layout and file
/// system the files fit in, and customization the image can take.
fn plan_windows_media<'a>(
    mut iso: File,
    listing: isofs::IsoListing,
    format: &FormatSpec,
    options: IsoOptions<'a>,
    disk_size: u64,
    geometry: Geometry,
    report: &mut Reporter<'_>,
) -> Result<WindowsMediaPlan<'a>, HelperError> {
    let IsoOptions {
        customization,
        validate,
    } = options;
    let needs = winmedia::requirements(format.filesystem, format.scheme, format.boot_mode)?;
    let has = |path: &str| listing.has_file(path);
    if needs.bios_boot && !has("bootmgr") {
        return Err(HelperError::Operation(
            "this image has no BIOS boot manager; choose UEFI".into(),
        ));
    }
    if format.boot_mode != BootMode::Bios
        && ![
            "efi/boot/bootx64.efi",
            "efi/boot/bootia32.efi",
            "efi/boot/bootaa64.efi",
        ]
        .iter()
        .any(|path| has(path))
    {
        return Err(HelperError::Operation(
            "this image has no UEFI boot loader; choose BIOS".into(),
        ));
    }
    let layout = plan_iso_layout(format, needs, disk_size, geometry, &mut |line| {
        report.log(line)
    })?;
    let cluster = data_cluster_size(format, disk_size, geometry);
    let copy = winmedia::plan_copy(
        &mut iso,
        &listing,
        format.filesystem,
        cluster,
        layout.data.size,
    )?;
    let customization = match customization {
        Some(options) => Some((customization_plan(&mut iso, &listing, options)?, options)),
        None => None,
    };
    // Upstream disables the option for Windows media that only boots BIOS.
    let validation = if validate {
        if format.boot_mode == BootMode::Bios {
            return Err(HelperError::Operation(
                "runtime UEFI media validation needs a UEFI target system".into(),
            ));
        }
        Some(plan_validation(
            &listing,
            copy.split.as_ref(),
            false,
            &mut |line| report.log(line),
        )?)
    } else {
        None
    };
    report.log(format!(
        "Windows media: {} files, {} MiB, {}{}",
        listing.entries.iter().filter(|entry| !entry.is_dir).count(),
        listing.total_file_bytes() / MIB,
        format.filesystem.as_str(),
        if needs.uefi_ntfs { " + UEFI:NTFS" } else { "" }
    ));
    if let Some(split) = &copy.split {
        report.log(format!(
            "{} is too large for {}; it will be split into {}",
            split.entry.path,
            format.filesystem.as_str(),
            (0..split.plan.part_count())
                .map(|index| split.part_path(index))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(WindowsMediaPlan {
        needs,
        layout,
        iso,
        listing,
        copy,
        customization,
        validation,
        filesystem: format.filesystem,
    })
}

/// Plan runtime UEFI media validation for `listing` and say what it will do.
/// `efi_image` is set when the media gets UEFI loaders from the image's FAT
/// boot image, which the listing does not show. A split `install.wim` is
/// listed as its parts.
pub(crate) fn plan_validation(
    listing: &isofs::IsoListing,
    split: Option<&InstallSplit>,
    efi_image: bool,
    log: &mut dyn FnMut(String),
) -> Result<uefi_validation::Plan, HelperError> {
    let parts = split.map(|split| {
        (
            split.entry.path.clone(),
            (0..split.plan.part_count())
                .map(|index| split.part_path(index))
                .collect(),
        )
    });
    let plan = uefi_validation::plan(listing, parts, efi_image)?;
    if plan.archs.is_empty() {
        log(
            "Runtime UEFI media validation: the boot loaders come from the image's EFI boot image"
                .into(),
        );
    } else {
        log(format!(
            "Runtime UEFI media validation: {} boot loader{} ({})",
            plan.archs.len(),
            if plan.archs.len() == 1 { "" } else { "s" },
            plan.archs.join(", ")
        ));
    }
    for arch in uefi_validation::unsupported(listing) {
        log(format!(
            "WARNING: there is no validation boot loader for {arch}; boot{arch}.efi is left as it is"
        ));
    }
    Ok(plan)
}

/// Install runtime UEFI media validation once every file is on the volume at
/// `root`: the loaders move aside, the validators take their place, and
/// `md5sum.txt` covers the files as they now are. Does nothing without a plan.
pub(crate) fn install_validation(
    validation: Option<&uefi_validation::Plan>,
    root: &Path,
    copies: &mut Vec<CopiedFile>,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    let Some(validation) = validation else {
        return Ok(());
    };
    check_cancel(cancel)?;
    report.stage(
        ProgressStage::InstallingBootloader,
        "Installing the UEFI media validation boot loaders",
    );
    uefi_validation::finalize(root, validation, copies, &mut |line| report.log(line))
}

/// Copy the image's files into the mounted data volume at `root`, then
/// apply the Windows customization or add what the Linux boot loaders need.
/// The caller has already reported the copy stage and mounted the volume.
pub(crate) fn copy_iso_files(
    plan: &mut IsoMedia<'_>,
    root: &Path,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<Vec<CopiedFile>, HelperError> {
    match plan {
        IsoMedia::Windows(plan) => copy_windows_files(plan, root, cancel, report),
        IsoMedia::Linux(plan) => {
            let mut meter = Meter::new(plan.total_file_bytes());
            let mut lines = Vec::new();
            let copies = {
                let mut on_progress = |done: u64, detail: &str| {
                    report.bytes(ProgressStage::ExtractingFiles, &mut meter, done, detail)
                };
                plan.copy_files(root, cancel, &mut on_progress, &mut |line| lines.push(line))
            };
            for line in lines {
                report.log(line);
            }
            let mut copies = copies?;
            install_validation(plan.validation(), root, &mut copies, cancel, report)?;
            Ok(copies)
        }
    }
}

fn copy_windows_files(
    plan: &mut WindowsMediaPlan<'_>,
    root: &Path,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<Vec<CopiedFile>, HelperError> {
    let mut meter = Meter::new(plan.copy.total_bytes);
    let (mut copies, copy_report) = {
        let mut on_progress = |done: u64, detail: &str| {
            report.bytes(ProgressStage::ExtractingFiles, &mut meter, done, detail)
        };
        winmedia::copy_listing_with(
            &mut plan.iso,
            &plan.listing,
            &plan.copy,
            root,
            cancel,
            winmedia::CopyOptions {
                md5: plan.validation.is_some(),
            },
            &mut on_progress,
        )?
    };
    if plan.filesystem == FileSystem::Ntfs {
        if let Some(line) = copy_report.summary() {
            report.log(format!("WARNING: {line}"));
        }
    }
    if let Some((customization, options)) = &plan.customization {
        report.stage(
            ProgressStage::ApplyingCustomization,
            "Applying Windows customization",
        );
        for line in &customization.answer.log {
            report.log(line.clone());
        }
        winmedia::apply_customization(
            root,
            &customization.answer,
            options.bypass_requirements,
            customization.build,
            &mut copies,
            &mut |line| report.log(line),
        )?;
        if let Some(bootloaders) = &customization.ca2023 {
            winmedia::apply_ca2023_bootloaders(root, bootloaders, &mut copies, &mut |line| {
                report.log(line)
            })?;
        }
    }
    install_validation(plan.validation.as_ref(), root, &mut copies, cancel, report)?;
    Ok(copies)
}

/// Add the extended label files to the volume mounted at `root`: upstream's
/// "Create extended label and icon files". Like upstream, a failure to write
/// them only reaches the log (`SetAutorun` warns that a security product may
/// be blocking `autorun.inf`); the media itself is complete without them.
pub(crate) fn add_extended_label(
    root: &Path,
    label: &str,
    copies: &mut Vec<CopiedFile>,
    report: &mut Reporter<'_>,
) {
    let result = winmedia::add_autorun_files(root, label, copies, &mut |line| report.log(line));
    if let Err(error) = result {
        report.log(format!(
            "Could not create the extended label files: {error}. Security software can block \
             autorun.inf."
        ));
    }
}

/// Read the copied files back from the volume, now mounted at `read_root`,
/// and compare them with what was written under `written_root`. The caller
/// has already reported the stage and remounted the volume.
pub(crate) fn verify_copied_files(
    copies: &[CopiedFile],
    written_root: &Path,
    read_root: &Path,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    let mut meter = Meter::new(winmedia::copied_bytes(copies));
    let mut on_progress = |done: u64| {
        report.bytes(
            ProgressStage::Verifying,
            &mut meter,
            done,
            "Verifying copied files",
        )
    };
    winmedia::verify_copies(copies, written_root, read_root, cancel, &mut on_progress)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// An in-memory device; `broken` is a byte range whose content never
    /// reads back as written, and `wrap` makes it a fake that only has that
    /// many bytes behind the capacity it claims.
    struct Memory {
        bytes: RefCell<Vec<u8>>,
        broken: Option<std::ops::Range<usize>>,
        wrap: Option<usize>,
    }

    impl Memory {
        fn new(size: usize) -> Self {
            Self {
                bytes: RefCell::new(vec![0x11; size]),
                broken: None,
                wrap: None,
            }
        }

        fn write(&self, offset: u64, data: &[u8]) -> Result<(), HelperError> {
            let mut bytes = self.bytes.borrow_mut();
            let mut done = 0;
            while done < data.len() {
                let (at, room) = self.segment(offset as usize + done, bytes.len());
                let count = room.min(data.len() - done);
                bytes[at..at + count].copy_from_slice(&data[done..done + count]);
                done += count;
            }
            Ok(())
        }

        fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), HelperError> {
            let start = offset as usize;
            let bytes = self.bytes.borrow();
            // A wrapping fake claims the size its caller tests, not its storage.
            if self.wrap.is_none() && start + buffer.len() > bytes.len() {
                return Err(HelperError::Operation("short read".into()));
            }
            let mut done = 0;
            while done < buffer.len() {
                let (at, room) = self.segment(start + done, bytes.len());
                let count = room.min(buffer.len() - done);
                buffer[done..done + count].copy_from_slice(&bytes[at..at + count]);
                done += count;
            }
            if let Some(broken) = &self.broken {
                let end = start + buffer.len();
                for index in broken.clone().filter(|index| (start..end).contains(index)) {
                    buffer[index - start] ^= 0xff;
                }
            }
            Ok(())
        }

        /// Where `offset` lands in storage, and how many bytes follow it
        /// before storage ends or wraps.
        fn segment(&self, offset: usize, stored: usize) -> (usize, usize) {
            let limit = self.wrap.unwrap_or(stored);
            let at = offset % limit;
            (at, limit - at)
        }
    }

    /// What one bad-block run did.
    struct Run {
        result: Result<(), HelperError>,
        /// The device as it stood at each flush: after every write pass,
        /// then once more after the zeroed edges.
        flushed: Vec<Vec<u8>>,
        events: Vec<HelperEvent>,
    }

    fn run_bad_blocks(
        passes: BadBlockPasses,
        device: &Memory,
        size: u64,
        cancel: &CancellationToken,
    ) -> Run {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = std::sync::Arc::clone(&events);
        let mut sink: EventSink =
            Box::new(move |event| collected.lock().expect("events").push(event));
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 1,
        };
        let flushed = RefCell::new(Vec::new());
        let result = test_bad_blocks(
            passes,
            size,
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            RawDisk {
                write_at: &mut |offset, bytes| device.write(offset, bytes),
                read_at: &mut |offset, buffer| device.read(offset, buffer),
                flush: &mut || {
                    flushed.borrow_mut().push(device.bytes.borrow().clone());
                    Ok(())
                },
            },
            cancel,
            &mut report,
        );
        let events = events.lock().expect("events").clone();
        Run {
            result,
            flushed: flushed.into_inner(),
            events,
        }
    }

    fn bad_blocks(passes: BadBlockPasses, device: &Memory) -> Run {
        let size = device.bytes.borrow().len() as u64;
        run_bad_blocks(passes, device, size, &CancellationToken::new())
    }

    /// The device content after a pass of `pattern`: chunk by chunk, as the
    /// pattern buffer is refilled from its start for each chunk.
    fn pattern_content(pattern: u32, size: usize) -> Vec<u8> {
        let mut content = vec![0u8; size];
        for chunk in content.chunks_mut(BAD_BLOCK_CHUNK) {
            fill_pattern(chunk, pattern);
        }
        content
    }

    #[test]
    fn patterns_repeat_like_upstream_pattern_fill() {
        let fill = |pattern, length| {
            let mut buffer = vec![0xeeu8; length];
            fill_pattern(&mut buffer, pattern);
            buffer
        };
        assert_eq!(fill(0x55, 4), [0x55; 4]);
        assert_eq!(fill(0x00, 4), [0x00; 4]);
        assert_eq!(fill(0xff, 2), [0xff; 2]);
        // Big-endian bytes, repeated, ending wherever the buffer does.
        assert_eq!(
            fill(0x1c71c7, 8),
            [0x1c, 0x71, 0xc7, 0x1c, 0x71, 0xc7, 0x1c, 0x71]
        );
        assert_eq!(
            fill(0xe38e38, 7),
            [0xe3, 0x8e, 0x38, 0xe3, 0x8e, 0x38, 0xe3]
        );
        assert_eq!(fill(0x0102_0304, 5), [1, 2, 3, 4, 1]);
        assert!(fill(0x55, 0).is_empty());
    }

    #[test]
    fn every_choice_writes_its_patterns_in_order_over_the_whole_device() {
        // Not a multiple of the chunk, so the last write is a short one.
        let size = BAD_BLOCK_CHUNK + 4096;
        for passes in BadBlockPasses::ALL {
            let device = Memory::new(size);
            let run = bad_blocks(passes, &device);
            run.result.expect("healthy device");
            let patterns = passes.patterns();
            assert_eq!(run.flushed.len(), patterns.len() + 1, "{passes:?}");
            for (index, pattern) in patterns.iter().enumerate() {
                let expected = pattern_content(*pattern, size);
                let found = if run.flushed[index] == expected {
                    0
                } else {
                    run.flushed[index]
                        .iter()
                        .zip(&expected)
                        .filter(|(got, want)| got != want)
                        .count()
                };
                if index == 0 {
                    // Only the first pass carries the block numbers.
                    assert!(found <= (size / BAD_BLOCK_BLOCK + 1) * BLOCK_STAMP);
                } else {
                    assert_eq!(found, 0, "{passes:?} pass {}", index + 1);
                }
            }
            // The last pattern is left in place, apart from zeroed edges (and
            // the block numbers, when the only pass was the stamped one).
            let last = pattern_content(*patterns.last().expect("pattern"), size);
            let device = device.bytes.borrow();
            assert!(device[..MIB as usize].iter().all(|byte| *byte == 0));
            assert!(device[size - MIB as usize..].iter().all(|byte| *byte == 0));
            let end = size - MIB as usize;
            let changed = device[MIB as usize..end]
                .iter()
                .zip(&last[MIB as usize..end])
                .filter(|(got, want)| got != want)
                .count();
            if patterns.len() == 1 {
                assert!(changed <= size / BAD_BLOCK_BLOCK * BLOCK_STAMP);
            } else {
                assert_eq!(changed, 0, "{passes:?}");
            }
        }
    }

    #[test]
    fn the_first_pass_stamps_each_block_with_its_number() {
        let size = BAD_BLOCK_CHUNK + 4096;
        let device = Memory::new(size);
        let run = bad_blocks(BadBlockPasses::Two, &device);
        run.result.expect("healthy device");
        let expected = pattern_content(0x55, size);
        let first = &run.flushed[0];
        let differing = |block: usize| -> Vec<usize> {
            let start = block * BAD_BLOCK_BLOCK;
            (start..(start + BAD_BLOCK_BLOCK).min(size))
                .filter(|at| first[*at] != expected[*at])
                .map(|at| at - start)
                .collect()
        };
        // The same eight-byte slot in every whole block, holding its number.
        // (Block numbers are small, so no byte of the slot equals the 0x55
        // pattern and the slot is exactly where the content differs.)
        let slot = differing(0);
        assert_eq!(slot.len(), BLOCK_STAMP, "{slot:?}");
        for block in 0..size / BAD_BLOCK_BLOCK {
            assert_eq!(differing(block), slot);
            let start = block * BAD_BLOCK_BLOCK + slot[0];
            let number = u64::from_le_bytes(first[start..start + 8].try_into().expect("slot"));
            assert_eq!(number, block as u64);
        }
        // The second pass writes the bare pattern again.
        assert_eq!(run.flushed[1][..], pattern_content(0xaa, size)[..]);
    }

    #[test]
    fn a_drive_that_wraps_around_is_caught_by_the_block_numbers() {
        // Claims 8 MiB, stores 2: a constant pattern would read back fine.
        let mut device = Memory::new(2 * MIB as usize);
        device.wrap = Some(2 * MIB as usize);
        let run = run_bad_blocks(
            BadBlockPasses::One,
            &device,
            8 * MIB,
            &CancellationToken::new(),
        );
        let error = run.result.expect_err("fake capacity");
        assert!(error.to_string().contains("unreliable sectors"), "{error}");
    }

    #[test]
    fn bad_block_test_counts_unreliable_sectors_in_every_pass() {
        for (passes, expected) in [
            (BadBlockPasses::One, 2),
            (BadBlockPasses::Two, 4),
            (BadBlockPasses::FourTlc, 8),
        ] {
            let mut device = Memory::new(BAD_BLOCK_CHUNK + 4096);
            // Three bytes in two different 512-byte sectors.
            device.broken = Some(1022..1025);
            let error = bad_blocks(passes, &device).result.expect_err("bad media");
            assert!(
                error
                    .to_string()
                    .contains(&format!("found {expected} unreliable sectors")),
                "{passes:?}: {error}"
            );
        }
    }

    #[test]
    fn bad_block_test_stops_after_upstreams_threshold_of_bad_blocks() {
        // 4 GiB that never reads back: eight blocks fail per chunk.
        let reads = RefCell::new(0u64);
        let mut sink: EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 1,
        };
        let error = test_bad_blocks(
            BadBlockPasses::FourSlc,
            4096 * MIB,
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            RawDisk {
                write_at: &mut |_, _| Ok(()),
                read_at: &mut |_, _| {
                    *reads.borrow_mut() += 1;
                    Err(HelperError::Operation("unreadable".into()))
                },
                flush: &mut || Ok(()),
            },
            &CancellationToken::new(),
            &mut report,
        )
        .expect_err("a dead device");
        assert!(error.to_string().contains("was stopped"), "{error}");
        assert_eq!(
            *reads.borrow(),
            (BAD_BLOCK_LIMIT * BAD_BLOCK_BLOCK / BAD_BLOCK_CHUNK) as u64
        );
    }

    #[test]
    fn progress_names_each_pass_and_reaches_the_end() {
        let size = BAD_BLOCK_CHUNK + 4096;
        let device = Memory::new(size);
        let run = bad_blocks(BadBlockPasses::FourMlc, &device);
        run.result.expect("healthy device");
        let details: Vec<(u64, u64, String)> = run
            .events
            .iter()
            .filter_map(|event| match event {
                HelperEvent::Progress {
                    stage: ProgressStage::TestingMedia,
                    unit: ProgressUnit::Bytes,
                    completed,
                    total: Some(total),
                    detail: Some(detail),
                    ..
                } => Some((*completed, *total, detail.clone())),
                _ => None,
            })
            .collect();
        let total = size as u64 * 2 * 4;
        assert!(details.iter().all(|(_, of, _)| *of == total));
        assert!(details.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        assert_eq!(details.last().expect("progress").0, total);
        // Updates are rate limited, so a test this fast sees the first and
        // the last; the log has every pass.
        assert!(
            details[0].2.contains("pass 1 of 4, writing 0x00"),
            "{details:?}"
        );
        let last = details.last().expect("progress");
        assert!(last.2.contains("pass 4 of 4, reading 0xCC"), "{details:?}");
        let logged: Vec<String> = run
            .events
            .iter()
            .filter_map(|event| match event {
                HelperEvent::Log { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            logged,
            [
                "Bad-block test: 4 passes for MLC NAND",
                "Bad-block test: pass 1 of 4, pattern 0x00",
                "Bad-block test: pass 2 of 4, pattern 0xFF",
                "Bad-block test: pass 3 of 4, pattern 0x33",
                "Bad-block test: pass 4 of 4, pattern 0xCC",
                "Bad-block test passed.",
            ]
        );
    }

    #[test]
    fn bad_block_test_stops_when_cancelled_before_writing() {
        let device = Memory::new(8192);
        let cancel = CancellationToken::new();
        cancel.request();
        let run = run_bad_blocks(BadBlockPasses::FourSlc, &device, 8192, &cancel);
        assert!(matches!(run.result, Err(HelperError::Cancelled)));
        assert!(device.bytes.borrow().iter().all(|byte| *byte == 0x11));
    }

    #[test]
    fn bad_block_test_stops_in_the_middle_of_a_later_pass() {
        let size = 2 * BAD_BLOCK_CHUNK;
        let device = Memory::new(size);
        let cancel = CancellationToken::new();
        let writes = RefCell::new(0u32);
        let mut sink: EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 1,
        };
        let result = test_bad_blocks(
            BadBlockPasses::Two,
            size as u64,
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            &mut vec![0u8; BAD_BLOCK_CHUNK],
            RawDisk {
                write_at: &mut |offset, bytes| {
                    // Two chunks per pass: this is the first chunk of pass 2.
                    *writes.borrow_mut() += 1;
                    if *writes.borrow() == 3 {
                        cancel.request();
                    }
                    device.write(offset, bytes)
                },
                read_at: &mut |offset, buffer| device.read(offset, buffer),
                flush: &mut || Ok(()),
            },
            &cancel,
            &mut report,
        );
        assert!(matches!(result, Err(HelperError::Cancelled)));
        assert_eq!(*writes.borrow(), 3);
    }

    fn verify(
        device: &Memory,
        size: u64,
        expected: &[u8; 32],
        align: u64,
        cancel: &CancellationToken,
    ) -> (Result<(), HelperError>, Vec<u64>) {
        let mut seen = Vec::new();
        let result = verify_hash(
            size,
            expected,
            &mut vec![0u8; VERIFY_CHUNK],
            align,
            &mut |offset, buffer| device.read(offset, buffer),
            cancel,
            &mut |done| seen.push(done),
        );
        (result, seen)
    }

    #[test]
    fn verification_hashes_only_the_written_bytes() {
        // The image ends mid-sector; the device continues past it.
        let size = VERIFY_CHUNK as u64 + 700;
        let device = Memory::new(VERIFY_CHUNK + 1024);
        for (index, byte) in device.bytes.borrow_mut().iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        let expected: [u8; 32] = Sha256::digest(&device.bytes.borrow()[..size as usize]).into();
        let cancel = CancellationToken::new();
        for align in [1, 512] {
            let (result, seen) = verify(&device, size, &expected, align, &cancel);
            result.expect("matching hash");
            assert_eq!(seen, [VERIFY_CHUNK as u64, size]);
        }

        // One changed byte after the image passes; one inside it fails.
        device.bytes.borrow_mut()[size as usize] ^= 1;
        verify(&device, size, &expected, 512, &cancel)
            .0
            .expect("bytes after the image are not hashed");
        device.bytes.borrow_mut()[size as usize - 1] ^= 1;
        let error = verify(&device, size, &expected, 512, &cancel)
            .0
            .expect_err("mismatch");
        assert!(error.to_string().contains("did not match"), "{error}");
    }

    #[test]
    fn verification_reports_short_reads_and_cancellation() {
        let device = Memory::new(1024);
        let cancel = CancellationToken::new();
        // The image claims more bytes than the device holds.
        assert!(verify(&device, 4096, &[0; 32], 1, &cancel).0.is_err());
        cancel.request();
        let (result, seen) = verify(&device, 1024, &[0; 32], 1, &cancel);
        assert!(matches!(result, Err(HelperError::Cancelled)));
        assert!(seen.is_empty());
    }

    #[test]
    fn boot_record_start_is_the_partition_sector() {
        assert_eq!(boot_record_start(MIB, 512).expect("start"), 2048);
        assert_eq!(boot_record_start(MIB, 4096).expect("start"), 256);
        assert!(boot_record_start(u64::from(u32::MAX) * 512 + 512, 512).is_err());
    }

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rufust-engine-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            std::fs::create_dir(&path).expect("scratch directory");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn windows_image(dir: &Scratch, with_loader: bool) -> File {
        use rufust_image::isofs::fixture::{self, Node};
        let mut nodes = vec![
            Node::File("bootmgr", 1000),
            Node::Dir("sources", vec![Node::File("install.wim", 70_000)]),
        ];
        if with_loader {
            nodes.push(Node::Dir(
                "efi",
                vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4096)])],
            ));
        }
        let path = dir.0.join("windows.iso");
        std::fs::write(&path, fixture::udf(nodes)).expect("write fixture");
        File::open(path).expect("open fixture")
    }

    fn uefi_format(boot_mode: BootMode) -> FormatSpec {
        FormatSpec {
            scheme: rufust_core::plan::PartitionScheme::Gpt,
            boot_mode,
            filesystem: FileSystem::Ntfs,
            label: "WIN".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: BiosBootOptions::default(),
            extended_label: None,
        }
    }

    /// Plan ISO media for a fixture, as an engine does.
    fn plan_for<'a>(
        image: &File,
        format: &FormatSpec,
        validate: bool,
        report: &mut Reporter<'_>,
    ) -> Result<IsoMedia<'a>, HelperError> {
        plan_iso_media(
            image,
            Path::new("windows.iso"),
            format,
            IsoOptions {
                customization: None,
                validate,
            },
            8 * 1024 * MIB,
            Geometry::new(512, 63),
            report,
        )
    }

    #[test]
    fn validation_is_refused_before_writing_when_the_image_cannot_carry_it() {
        let dir = Scratch::new("refuse");
        let mut sink: EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 9,
        };
        // Windows media that only boots BIOS (MBR) has no UEFI loader to put
        // the validator in front of; upstream disables the option there.
        let image = windows_image(&dir, true);
        let mut bios = uefi_format(BootMode::Bios);
        bios.scheme = rufust_core::plan::PartitionScheme::Mbr;
        let error = plan_for(&image, &bios, true, &mut report)
            .err()
            .expect("BIOS-only target")
            .to_string();
        assert!(error.contains("UEFI target system"), "{error}");
        // The same media is fine without the option, and with a UEFI target.
        assert!(plan_for(&image, &bios, false, &mut report).is_ok());
        assert!(plan_for(&image, &uefi_format(BootMode::Uefi), true, &mut report).is_ok());
    }

    #[test]
    fn media_with_validation_lists_what_was_copied_and_still_verifies() {
        let dir = Scratch::new("validate");
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = events.clone();
        let mut sink: EventSink = Box::new(move |event| {
            if let HelperEvent::Log { line, .. } = event {
                collected.lock().expect("log").push(line);
            }
        });
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 9,
        };
        let image = windows_image(&dir, true);
        let mut plan =
            plan_for(&image, &uefi_format(BootMode::Uefi), true, &mut report).expect("plan");
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let cancel = CancellationToken::new();
        let copies =
            copy_iso_files(&mut plan, &root, &cancel, &mut report).expect("copy and finalize");

        let list = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let mut lines = list.lines();
        assert_eq!(
            lines.next(),
            Some(format!("# md5sum_totalbytes = 0x{:x}", 1000 + 70_000 + 4096).as_str())
        );
        let names: Vec<_> = lines
            .map(|line| line.split_once("  ./").expect("md5sum line").1)
            .collect();
        assert!(names.contains(&"efi/boot/bootx64_original.efi"));
        assert!(!names.contains(&"efi/boot/bootx64.efi"));
        assert_eq!(names.len(), 3);
        assert!(root.join("efi/boot/bootx64_original.efi").is_file());
        verify_copied_files(&copies, &root, &root, &cancel, &mut report).expect("verify");
        let log = events.lock().expect("log").join("\n");
        assert!(
            log.contains("Runtime UEFI media validation: 1 boot loader (x64)"),
            "{log}"
        );
        assert!(log.contains("Created md5sum.txt"), "{log}");
    }

    #[test]
    fn blocking_risks_are_refused_and_mounted_volumes_are_not() {
        use rufust_core::device::{DeviceClass, DeviceFingerprint, DeviceNumber, Transport};

        let mut device = BlockDevice {
            node: "/dev/sdz".into(),
            display_name: "Test".into(),
            vendor: None,
            model: None,
            class: DeviceClass::Removable,
            transport: Transport::Usb,
            fingerprint: DeviceFingerprint {
                number: DeviceNumber::new(8, 16),
                canonical_sysfs_path: "/sys/devices/example".into(),
                size_bytes: 1 << 30,
                logical_block_size: 512,
                serial: None,
                wwn: None,
            },
            risks: vec![DeviceRisk::MountedChildren],
        };
        refuse_blocking_risks(&device).expect("mounted volumes are released later");
        for risk in BLOCKING_RISKS {
            device.risks = vec![risk];
            let error = refuse_blocking_risks(&device).expect_err("blocked");
            assert!(error.to_string().contains(&format!("{risk:?}")), "{error}");
        }
    }

    /// A sector 0 with one FAT partition, as the engines leave it after mkfs.
    fn dos_sector() -> [u8; 512] {
        let mut sector = [0u8; 512];
        sector[0x1b8..0x1bc].copy_from_slice(&[4, 3, 2, 1]);
        sector[0x1c2] = 0x83;
        sector[0x1c6..0x1ca].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x1ca..0x1ce].copy_from_slice(&100_000u32.to_le_bytes());
        sector[0x1fe..].copy_from_slice(&[0x55, 0xaa]);
        sector
    }

    #[test]
    fn freedos_gets_the_mbr_that_write_mbr_falls_back_to() {
        use rufust_boot::fat::FatKind;
        // `use_rufus_mbr` is on by default and applies to FreeDOS too.
        let mut sector = dos_sector();
        let name = patch_freedos_mbr(&mut sector, FatKind::Fat32, &BiosBootOptions::default())
            .expect("Rufus MBR");
        assert_eq!(name, "Rufus MBR");
        assert_eq!(&sector[..bios::BOOT_CODE_LEN], bios::MBR_RUFUS);
        assert_eq!(
            &sector[..bios::BOOT_CODE_LEN],
            freedos::MBR_RUFUS,
            "one copy"
        );
        assert_eq!((sector[0x1be], sector[0x1c2]), (0x80, 0x0c));
        assert_eq!(&sector[0x1b8..0x1bc], &[4, 3, 2, 1], "disk signature kept");

        // Disabled with Alt+A: the Windows 7 MBR, with the partition still
        // active and typed for FAT LBA.
        let disabled = BiosBootOptions {
            old_bios_fixes: false,
            disable_rufus_mbr: true,
        };
        let mut sector = dos_sector();
        let name = patch_freedos_mbr(&mut sector, FatKind::Fat16, &disabled).expect("Windows 7");
        assert_eq!(name, "Windows 7 MBR");
        let mut expected = [0u8; 512];
        winmedia::patch_mbr(&mut expected).expect("Windows 7 MBR");
        assert_eq!(
            &sector[..bios::BOOT_CODE_LEN],
            &expected[..bios::BOOT_CODE_LEN]
        );
        assert_eq!((sector[0x1be], sector[0x1c2]), (0x80, 0x0e));
        assert_eq!(&sector[0x1b8..0x1bc], &[4, 3, 2, 1]);
        assert_eq!(&sector[0x1fe..], &[0x55, 0xaa]);

        // No partition, nothing to boot.
        assert!(
            patch_freedos_mbr(&mut [0u8; 512], FatKind::Fat32, &BiosBootOptions::default())
                .is_err()
        );
    }

    #[test]
    fn freedos_layouts_follow_the_old_bios_fixes() {
        use rufust_core::plan::FileSystem;
        let geometry = Geometry::new(512, 63);
        let format = |filesystem, old_bios_fixes| FormatSpec {
            scheme: rufust_core::plan::PartitionScheme::Mbr,
            boot_mode: BootMode::Bios,
            filesystem,
            label: "FREEDOS".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: BiosBootOptions {
                old_bios_fixes,
                disable_rufus_mbr: false,
            },
            extended_label: None,
        };
        let disk = 4 * 1024 * MIB / (63 * 512) * (63 * 512);
        let mut lines = Vec::new();
        let plain = plan_freedos_layout(
            &format(FileSystem::Fat32, false),
            disk,
            geometry,
            &mut |line| lines.push(line),
        )
        .expect("plain layout");
        // One partition from 1 MiB to the last whole MiB, nothing else.
        assert_eq!(plain.data.offset, MIB);
        assert_eq!(plain.data.end(), disk / MIB * MIB);
        assert_eq!((plain.uefi_ntfs, plain.compat), (None, None));
        assert!(lines.is_empty());

        // FAT32 on 4 GiB defaults to 4 KB clusters: 128 sectors in, and the
        // one-track 0xEA partition ends the disk.
        let fixed = plan_freedos_layout(
            &format(FileSystem::Fat32, true),
            disk,
            geometry,
            &mut |line| lines.push(line),
        )
        .expect("old-BIOS layout");
        assert_eq!(fixed.data.offset, 65_536);
        assert_eq!(fixed.data.size % 4096, 0);
        let extra = fixed.compat.expect("BIOS Compatibility partition");
        assert_eq!(extra.offset, disk - 63 * 512);
        assert_eq!(extra.size, 63 * 512);
        assert!(fixed.data.end() <= extra.offset);
        assert_eq!(fixed.uefi_ntfs, None);
        assert!(lines.iter().any(|line| line.contains("sector 128")));
        // FAT16 defaults to 32 KB clusters just under 2 GiB and 64 KB from
        // 2 GiB, which moves the start.
        for (size, start) in [(2 * 1024 * MIB - 512, 65_536), (2 * 1024 * MIB, 131_072)] {
            let fat =
                plan_freedos_layout(&format(FileSystem::Fat, true), size, geometry, &mut |_| {})
                    .expect("FAT16 layout");
            assert_eq!(fat.data.offset, start, "{size}");
        }
        // Tiny disks have no room for either layout.
        assert!(plan_freedos_layout(
            &format(FileSystem::Fat32, true),
            2 * MIB,
            geometry,
            &mut |_| {}
        )
        .is_err());
        assert!(plan_freedos_layout(
            &format(FileSystem::Fat32, false),
            2 * MIB,
            geometry,
            &mut |_| {}
        )
        .is_err());
    }
}
