//! Plug-and-play execution: the desktop user drives the system udisks2
//! daemon, which performs the privileged steps under its own polkit policy.
//! Nothing extra is installed and no code of ours runs as root.
//!
//! Formatting, partitioning, and Windows media need no password on an active
//! local session; reading or writing raw sectors (disk images, bad-block
//! tests, BIOS boot code) asks once through the desktop's polkit agent.

use fs2::FileExt as _;
use std::os::unix::fs::FileExt;
use std::path::Path;

use rufust_boot::bios::{self, Geometry, DEFAULT_SECTORS_PER_TRACK};
use rufust_boot::dos_locale::DosLocale;
use rufust_core::plan::{BadBlockPasses, BiosBootOptions, ImageSourceKind};
use rufust_helper_protocol::WindowsCustomization;

use super::*;
use crate::engine::{
    self, boot_record_start, copy_iso_files, plan_iso_media, verify_copied_files, IsoMedia,
    IsoOptions, RawDisk, Reporter, BAD_BLOCK_CHUNK, MIB, VERIFY_CHUNK,
};
use crate::linux_media::{self, BootDisk, LinuxMediaPlan};
use crate::udisks::{ObjectPath, Udisks};
use crate::windows_media::{self as winmedia, CopiedFile, Layout, Span};

const GPT_LINUX_DATA: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";

/// Version of the reachable udisks2 daemon, or why it cannot be used.
pub fn udisks_readiness() -> Result<String, String> {
    if unsafe { libc::geteuid() } == 0 {
        return Err("udisks2 mode runs as the desktop user".into());
    }
    Udisks::connect()
        .and_then(|udisks| udisks.version())
        .map_err(|error| error.to_string())
}

/// Validate a request for udisks2 execution without touching the target.
pub fn validate_udisks_request(request: &HelperRequest) -> Result<(), HelperError> {
    let udisks = Udisks::connect()?;
    validate_with(request, &udisks)
}

fn validate_with(request: &HelperRequest, udisks: &Udisks) -> Result<(), HelperError> {
    request.validate()?;
    match &request.operation {
        HelperOperation::WriteMedia {
            write_mode,
            source,
            format,
            install_bootloader,
            windows_customization,
            ..
        } => {
            // (The protocol already refuses UEFI media validation for any
            // other write mode.)
            if windows_customization.is_some() && *write_mode != WriteMode::IsoFileCopy {
                return Err(HelperError::Operation(
                    "Windows customization needs Windows installer media".into(),
                ));
            }
            if install_bootloader.is_some() || format.persistence_bytes != 0 {
                return Err(HelperError::Operation(
                    "bootloader and persistence operations are not enabled".into(),
                ));
            }
            match write_mode {
                WriteMode::DdImage => match source.kind {
                    ImageSourceKind::Raw | ImageSourceKind::IsoHybrid => {}
                    ImageSourceKind::CompressedRaw => {
                        decompressor_for(&source.path)?;
                    }
                    ImageSourceKind::Vhd | ImageSourceKind::Vhdx => virtual_disk::require_tools()?,
                    _ => {
                        return Err(HelperError::Operation(
                            "source kind cannot be safely raw-written".into(),
                        ))
                    }
                },
                WriteMode::IsoFileCopy => {
                    if !matches!(
                        source.kind,
                        ImageSourceKind::Iso | ImageSourceKind::IsoHybrid
                    ) {
                        return Err(HelperError::Operation(
                            "file-copy media needs an ISO image".into(),
                        ));
                    }
                    // Windows media also refuses exFAT for BIOS once the image is listed.
                    let needs = linux_media::requirements(
                        format.filesystem,
                        format.scheme,
                        format.boot_mode,
                    )?;
                    require_format(udisks, format.filesystem)?;
                    if needs.uefi_ntfs {
                        require_format(udisks, FileSystem::Fat32)?;
                    }
                    mkfs_arguments(udisks, format)?;
                }
                _ => {
                    return Err(HelperError::Operation(
                        "this write mode is not available yet".into(),
                    ))
                }
            }
        }
        HelperOperation::FormatMedia { format, .. } => {
            require_format(udisks, format.filesystem)?;
            mkfs_arguments(udisks, format)?;
        }
        HelperOperation::CaptureImage { .. } => {
            return Err(HelperError::Operation(
                "image capture is not available yet".into(),
            ))
        }
    }
    Ok(())
}

fn udisks_kind(filesystem: FileSystem) -> Result<&'static str, HelperError> {
    Ok(match filesystem {
        FileSystem::Fat | FileSystem::Fat32 => "vfat",
        FileSystem::ExFat => "exfat",
        FileSystem::Ntfs => "ntfs",
        FileSystem::Udf => "udf",
        FileSystem::Ext2 => "ext2",
        FileSystem::Ext3 => "ext3",
        FileSystem::Ext4 => "ext4",
        FileSystem::Refs => {
            return Err(HelperError::Operation(
                "ReFS creation is not available on Linux".into(),
            ))
        }
    })
}

fn require_format(udisks: &Udisks, filesystem: FileSystem) -> Result<(), HelperError> {
    let kind = udisks_kind(filesystem)?;
    udisks.can_format(kind)?.map_err(|missing| {
        HelperError::MissingTool(format!(
            "{} formatting needs {missing}",
            filesystem.as_str()
        ))
    })
}

/// Formatter arguments udisks2 has no dedicated option for.
fn mkfs_arguments(udisks: &Udisks, format: &FormatSpec) -> Result<Vec<String>, HelperError> {
    let mut arguments = Vec::new();
    match format.filesystem {
        FileSystem::Fat => arguments.extend(["-F".to_owned(), "16".to_owned()]),
        FileSystem::Fat32 => arguments.extend(["-F".to_owned(), "32".to_owned()]),
        _ => {}
    }
    if let Some(cluster) = format.cluster_size {
        match format.filesystem {
            FileSystem::Fat | FileSystem::Fat32 => {
                arguments.extend(["-s".to_owned(), (cluster / 512).max(1).to_string()])
            }
            FileSystem::ExFat | FileSystem::Ntfs => {
                arguments.extend(["-c".to_owned(), cluster.to_string()])
            }
            FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 => {
                if !matches!(cluster, 1024 | 2048 | 4096) {
                    return Err(HelperError::Operation(
                        "ext filesystems support 1 KiB, 2 KiB, or 4 KiB block sizes".into(),
                    ));
                }
                arguments.extend(["-b".to_owned(), cluster.to_string()]);
            }
            FileSystem::Udf | FileSystem::Refs => {}
        }
    }
    if !arguments.is_empty() && !udisks.supports_mkfs_args()? {
        return Err(HelperError::Operation(
            "this choice needs udisks 2.10 or newer; choose FAT32 or the default cluster size"
                .into(),
        ));
    }
    Ok(arguments)
}

fn partition_type(filesystem: FileSystem, scheme: PartitionScheme) -> &'static str {
    let linux = matches!(
        filesystem,
        FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4
    );
    match (scheme, filesystem) {
        (PartitionScheme::Gpt, _) if linux => GPT_LINUX_DATA,
        (PartitionScheme::Gpt, _) => winmedia::GPT_BASIC_DATA,
        (_, FileSystem::Fat) => "0x0e",
        (_, FileSystem::Fat32) => "0x0c",
        _ if linux => "0x83",
        _ => "0x07",
    }
}

fn table_kind(scheme: PartitionScheme) -> &'static str {
    match scheme {
        PartitionScheme::Mbr => "dos",
        _ => "gpt",
    }
}

/// Unmounts through udisks2 when dropped, so failures never leave the
/// target mounted.
struct Mounted<'a> {
    udisks: &'a Udisks,
    block: ObjectPath,
    path: PathBuf,
    active: bool,
}

impl<'a> Mounted<'a> {
    fn new(udisks: &'a Udisks, block: &ObjectPath, options: &str) -> Result<Self, HelperError> {
        let path = match udisks.mount_points(block)?.into_iter().next() {
            // A desktop automounter got there first; it mounted as this user.
            Some(existing) if options.is_empty() => existing,
            Some(_) => {
                udisks.unmount(block)?;
                udisks.mount(block, options)?
            }
            None => udisks.mount(block, options)?,
        };
        Ok(Self {
            udisks,
            block: block.clone(),
            path,
            active: true,
        })
    }

    fn unmount(mut self) -> Result<(), HelperError> {
        sync_filesystem(&self.path)?;
        self.active = false;
        self.udisks.unmount(&self.block)
    }
}

impl Drop for Mounted<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.udisks.unmount(&self.block);
        }
    }
}

fn sync_filesystem(path: &Path) -> Result<(), HelperError> {
    let directory = File::open(path)?;
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

/// Execute a request as the desktop user through udisks2.
pub fn execute_with_udisks(
    mut request: HelperRequest,
    options: ExecutionOptions,
    mut sink: EventSink,
) -> Result<HelperResult, HelperError> {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return Err(HelperError::Operation(
            "udisks2 mode runs as the desktop user, never as root".into(),
        ));
    }
    let cancel = options.cancel.clone();
    let udisks = Udisks::connect()?;
    validate_with(&request, &udisks)?;
    let user = InvokingUser::from_uid(uid)?;
    let source_file = match &request.operation {
        HelperOperation::WriteMedia { source, .. } => Some(bind_source(source, &user)?),
        _ => None,
    };
    if let (HelperOperation::WriteMedia { source, .. }, Some(file)) =
        (&mut request.operation, source_file.as_ref())
    {
        if let Some(entry) =
            crate::zip_image::check_source(file, source, request.target.fingerprint.size_bytes)?
        {
            source.decompressed_size_bytes = Some(entry.size);
        }
        if virtual_disk::is_virtual(source.kind) {
            let size = virtual_disk::inspect(
                file,
                source.kind,
                &user,
                &cancel,
                request.target.fingerprint.size_bytes,
            )?;
            if source
                .decompressed_size_bytes
                .is_some_and(|expected| expected != size)
            {
                return Err(HelperError::Operation(
                    "virtual disk size changed since selection".into(),
                ));
            }
            source.decompressed_size_bytes = Some(size);
        }
    }

    emit(
        &mut sink,
        HelperEvent::Accepted {
            job_id: request.job_id,
        },
    );
    let mut report = Reporter {
        job_id: request.job_id,
        sink: &mut sink,
        step: 0,
        total: 9,
    };
    report.log(format!("Using udisks2 {}", udisks.version()?));
    report.stage(ProgressStage::Preparing, "Checking the target device");
    let identity = revalidate_target(&request.target)?;
    if let (HelperOperation::WriteMedia { source, .. }, Some(file)) =
        (&request.operation, source_file.as_ref())
    {
        if source_is_on_target(file, &identity)? {
            return Err(HelperError::Revalidation(
                "source image is stored on the target device".into(),
            ));
        }
        if source.decompressed_size_bytes.unwrap_or(source.size_bytes) > identity.size_bytes {
            return Err(HelperError::Operation(
                "image is larger than the target device".into(),
            ));
        }
    }
    let disk = udisks.block_for_device(identity.major, identity.minor)?;
    check_udisks_identity(&udisks, &disk, &request.target)?;
    check_cancel(&cancel)?;

    report.stage(ProgressStage::Unmounting, "Unmounting the target");
    unmount_all(&udisks, &disk)?;
    let identity = revalidate_target(&request.target)?;
    check_cancel(&cancel)?;

    let target = Target {
        udisks: &udisks,
        disk: &disk,
        identity: &identity,
        cancel: &cancel,
    };
    match &request.operation {
        HelperOperation::WriteMedia {
            write_mode: WriteMode::DdImage,
            source,
            verification,
            bad_blocks,
            ..
        } => {
            let file = source_file
                .as_ref()
                .ok_or_else(|| HelperError::Operation("bound source descriptor missing".into()))?;
            write_disk_image(
                &target,
                WriteSource {
                    file,
                    spec: source,
                    invoking_user: Some(&user),
                },
                *verification,
                *bad_blocks,
                &mut report,
            )?;
        }
        HelperOperation::WriteMedia {
            source,
            format,
            verification,
            bad_blocks,
            windows_customization,
            uefi_media_validation,
            ..
        } => {
            let file = source_file
                .as_ref()
                .ok_or_else(|| HelperError::Operation("bound source descriptor missing".into()))?;
            write_iso_media(
                &target,
                file,
                MediaOptions {
                    source_path: &source.path,
                    format,
                    verification: *verification,
                    bad_blocks: *bad_blocks,
                    uefi_validation: *uefi_media_validation,
                    customization: windows_customization
                        .as_deref()
                        .filter(|options| !options.is_empty()),
                },
                &mut report,
            )?;
        }
        HelperOperation::FormatMedia {
            format,
            bad_blocks,
            freedos: None,
        } => {
            format_media(&target, format, *bad_blocks, &mut report)?;
        }
        HelperOperation::FormatMedia {
            format,
            bad_blocks,
            freedos: Some(options),
        } => {
            write_freedos_media(
                &target,
                format,
                *bad_blocks,
                &options.locale()?,
                &mut report,
            )?;
        }
        HelperOperation::CaptureImage { .. } => {
            return Err(HelperError::Operation(
                "image capture is not available yet".into(),
            ))
        }
    }
    let _ = udisks.rescan(&disk);

    report.step = report.total;
    report.stage(ProgressStage::Finalizing, "Complete");
    let result = HelperResult::Success;
    emit(
        &mut sink,
        HelperEvent::Finished {
            job_id: request.job_id,
            result: result.clone(),
        },
    );
    Ok(result)
}

struct Target<'a> {
    udisks: &'a Udisks,
    disk: &'a ObjectPath,
    identity: &'a DeviceIdentity,
    cancel: &'a CancellationToken,
}

impl Target<'_> {
    /// Exclusive read-write descriptor for the whole disk (asks once for
    /// authorization). Fails while any of its partitions is mounted.
    fn open_raw(&self) -> Result<File, HelperError> {
        let file = self
            .udisks
            .open(self.disk, "rw", libc::O_EXCL | libc::O_CLOEXEC)?;
        let opened = file.metadata()?;
        if !opened.file_type().is_block_device()
            || libc::major(opened.rdev()) != self.identity.major
            || libc::minor(opened.rdev()) != self.identity.minor
        {
            return Err(HelperError::Revalidation(
                "udisks2 opened a different device than the one selected".into(),
            ));
        }
        Ok(file)
    }
}

fn check_udisks_identity(
    udisks: &Udisks,
    disk: &ObjectPath,
    expected: &TargetIdentity,
) -> Result<(), HelperError> {
    if udisks.size(disk)? != expected.fingerprint.size_bytes {
        return Err(HelperError::Revalidation(
            "udisks2 reports a different device size".into(),
        ));
    }
    if udisks.read_only(disk)? {
        return Err(HelperError::Revalidation("device is read-only".into()));
    }
    let serial = udisks.drive_serial(disk)?;
    if !expected.serial.is_empty() && !serial.is_empty() && serial != expected.serial {
        return Err(HelperError::Revalidation(
            "udisks2 reports a different serial number".into(),
        ));
    }
    Ok(())
}

fn unmount_all(udisks: &Udisks, disk: &ObjectPath) -> Result<(), HelperError> {
    let mut blocks = udisks.partitions(disk)?;
    blocks.push(disk.clone());
    for block in blocks {
        if !udisks.mount_points(&block)?.is_empty() {
            udisks.unmount(&block)?;
        }
    }
    Ok(())
}

fn write_disk_image(
    target: &Target<'_>,
    source: WriteSource<'_>,
    verification: VerificationLevel,
    bad_blocks: Option<BadBlockPasses>,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    report.stage(ProgressStage::Authorizing, "Opening the device");
    let device = target.open_raw()?;
    device.try_lock_exclusive().map_err(|error| {
        HelperError::Operation(format!("target is busy or could not be locked: {error}"))
    })?;
    if let Some(passes) = bad_blocks {
        test_bad_blocks(
            passes,
            &device,
            target.identity.size_bytes,
            target.cancel,
            report,
        )?;
    }
    report.stage(ProgressStage::WritingImage, "Writing the image");
    let receipt = write_image(
        &device,
        source,
        WriteMode::DdImage,
        target.cancel,
        target.identity.size_bytes,
        report.job_id,
        &mut *report.sink,
    )?;
    report.stage(ProgressStage::Syncing, "Flushing");
    device.sync_all()?;
    if verification == VerificationLevel::FullReadback {
        report.stage(ProgressStage::Verifying, "Reading the device back");
        verify_file_hash(
            &device,
            receipt.bytes_written,
            &receipt.sha256,
            target.cancel,
        )?;
    }
    Ok(())
}

/// Upstream's bad-block test: each pass writes a pattern over the device, then
/// reads it back.
pub(super) fn test_bad_blocks(
    passes: BadBlockPasses,
    device: &File,
    size: u64,
    cancel: &CancellationToken,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    engine::test_bad_blocks(
        passes,
        size,
        &mut vec![0u8; BAD_BLOCK_CHUNK],
        &mut vec![0u8; BAD_BLOCK_CHUNK],
        RawDisk {
            write_at: &mut |offset, bytes| Ok(device.write_all_at(bytes, offset)?),
            read_at: &mut |offset, buffer| Ok(device.read_exact_at(buffer, offset)?),
            flush: &mut || {
                device.sync_all()?;
                drop_cached_pages(device)
            },
        },
        cancel,
        report,
    )
}

fn drop_cached_pages(file: &File) -> Result<(), HelperError> {
    let status = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status).into());
    }
    Ok(())
}

/// Hash `size` bytes from the device itself rather than the page cache.
pub(crate) fn verify_file_hash(
    device: &File,
    size: u64,
    expected: &[u8; 32],
    cancel: &CancellationToken,
) -> Result<(), HelperError> {
    drop_cached_pages(device)?;
    engine::verify_hash(
        size,
        expected,
        &mut vec![0u8; VERIFY_CHUNK],
        1,
        &mut |offset, buffer| Ok(device.read_exact_at(buffer, offset)?),
        cancel,
        &mut |_| {},
    )
}

fn format_volume(
    udisks: &Udisks,
    volume: &ObjectPath,
    format: &FormatSpec,
) -> Result<(), HelperError> {
    let arguments = mkfs_arguments(udisks, format)?;
    let label = (!format.label.is_empty()).then_some(format.label.as_str());
    let owned = matches!(
        format.filesystem,
        FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4
    );
    udisks.format(
        volume,
        udisks_kind(format.filesystem)?,
        label,
        &arguments,
        !format.quick_format,
        owned,
    )
}

fn format_media(
    target: &Target<'_>,
    format: &FormatSpec,
    bad_blocks: Option<BadBlockPasses>,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    if let Some(passes) = bad_blocks {
        report.stage(ProgressStage::Authorizing, "Opening the device");
        let device = target.open_raw()?;
        test_bad_blocks(
            passes,
            &device,
            target.identity.size_bytes,
            target.cancel,
            report,
        )?;
    }
    check_cancel(target.cancel)?;
    let volume = if format.scheme == PartitionScheme::SuperFloppy {
        target.disk.clone()
    } else {
        report.stage(ProgressStage::Partitioning, table_kind(format.scheme));
        target.udisks.format(
            target.disk,
            table_kind(format.scheme),
            None,
            &[],
            false,
            false,
        )?;
        target.udisks.create_partition(
            target.disk,
            MIB,
            0,
            partition_type(format.filesystem, format.scheme),
            "",
        )?
    };
    check_cancel(target.cancel)?;
    report.stage(ProgressStage::Formatting, format.filesystem.as_str());
    format_volume(target.udisks, &volume, format)?;
    if let Some(label) = &format.extended_label {
        check_cancel(target.cancel)?;
        add_label_files(target.udisks, &volume, label, report)?;
    }
    Ok(())
}

/// Mount the new volume as the desktop user, add the extended label files,
/// and release it. Only a volume that cannot be released again is an error;
/// one that cannot be mounted, or written, is logged, as upstream does.
fn add_label_files(
    udisks: &Udisks,
    volume: &ObjectPath,
    label: &str,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    let mounted = match Mounted::new(udisks, volume, "") {
        Ok(mounted) => mounted,
        Err(error) => {
            report.log(format!(
                "Could not mount the new volume for the extended label files: {error}"
            ));
            return Ok(());
        }
    };
    engine::add_extended_label(&mounted.path, label, &mut Vec::new(), report);
    mounted.unmount()
}

/// FreeDOS media as upstream makes it: one active FAT16/FAT32 partition on
/// MBR, the FreeDOS boot record and files written through the raw device
/// (asks once, like BIOS boot code), then the Rufus MBR.
fn write_freedos_media(
    target: &Target<'_>,
    format: &FormatSpec,
    bad_blocks: Option<BadBlockPasses>,
    locale: &DosLocale,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    engine::require_dos_sectors(target.identity.logical_sector_size)?;
    let udisks = target.udisks;
    if let Some(passes) = bad_blocks {
        report.stage(ProgressStage::Authorizing, "Opening the device");
        let device = target.open_raw()?;
        test_bad_blocks(
            passes,
            &device,
            target.identity.size_bytes,
            target.cancel,
            report,
        )?;
    }
    check_cancel(target.cancel)?;
    let data = partition_for_freedos(target, format, report)?;

    report.stage(ProgressStage::InstallingBootloader, "Installing FreeDOS");
    // A desktop automounter may have mounted the new volume.
    unmount_all(udisks, target.disk)?;
    let device = target.open_raw()?;
    device.try_lock_exclusive().map_err(|error| {
        HelperError::Operation(format!("target is busy or could not be locked: {error}"))
    })?;
    install_freedos_on(
        &device,
        data.offset,
        data.size,
        locale,
        &format.bios,
        report,
    )
}

/// One active FAT partition from 1 MiB to the end of an MBR disk, formatted;
/// with the old-BIOS fixes, the layout of those (see
/// [`create_old_bios_partitions`]), which upstream applies to FreeDOS too.
fn partition_for_freedos(
    target: &Target<'_>,
    format: &FormatSpec,
    report: &mut Reporter<'_>,
) -> Result<Span, HelperError> {
    let udisks = target.udisks;
    report.stage(ProgressStage::Partitioning, "dos");
    let (data, geometry) = if format.bios.old_bios_fixes {
        let layout = engine::plan_freedos_layout(
            format,
            target.identity.size_bytes,
            Geometry::new(
                target.identity.logical_sector_size,
                DEFAULT_SECTORS_PER_TRACK,
            ),
            &mut |line| report.log(line),
        )?;
        let created = create_old_bios_partitions(target, &layout, format, report)?;
        (created.data, created.data_span)
    } else {
        udisks.format(target.disk, "dos", None, &[], false, false)?;
        let data = udisks.create_partition(
            target.disk,
            MIB,
            0,
            partition_type(format.filesystem, PartitionScheme::Mbr),
            "",
        )?;
        let geometry = udisks.partition_geometry(&data)?;
        udisks.set_partition_flags(&data, winmedia::MBR_ACTIVE)?;
        (
            data,
            Span {
                offset: geometry.offset,
                size: geometry.size,
            },
        )
    };
    check_cancel(target.cancel)?;
    report.stage(ProgressStage::Formatting, format.filesystem.as_str());
    format_volume(udisks, &data, format)?;
    check_cancel(target.cancel)?;
    Ok(geometry)
}

/// The raw part of FreeDOS media on the whole-disk descriptor: the boot
/// record and files in the partition at `base`, the MBR (the Rufus MBR unless
/// it is disabled), read-back.
fn install_freedos_on(
    device: &File,
    base: u64,
    size: u64,
    locale: &DosLocale,
    bios_options: &BiosBootOptions,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    // mkfs wrote through the partition device; read what it wrote.
    drop_cached_pages(device)?;
    let start = boot_record_start(base, 512)?;
    let mut read = |offset: u64, buffer: &mut [u8]| device.read_exact_at(buffer, base + offset);
    let mut write = |offset: u64, bytes: &[u8]| device.write_all_at(bytes, base + offset);
    let mut volume = engine::VolumeAt {
        size,
        read: &mut read,
        write: &mut write,
    };
    let kind = engine::install_freedos(&mut volume, start, locale, &mut |line| report.log(line))?;
    let mut sector = [0u8; 512];
    device.read_exact_at(&mut sector, 0)?;
    let mbr = engine::patch_freedos_mbr(&mut sector, kind, bios_options)?;
    device.write_all_at(&sector, 0)?;
    report.log(format!("Using the {mbr}"));
    device.sync_all()?;

    report.stage(ProgressStage::Verifying, "Reading FreeDOS back");
    drop_cached_pages(device)?;
    let mut read = |offset: u64, buffer: &mut [u8]| device.read_exact_at(buffer, base + offset);
    let mut refuse = |_: u64, _: &[u8]| Err(io::Error::other("verification does not write"));
    engine::verify_freedos(
        &mut engine::VolumeAt {
            size,
            read: &mut read,
            write: &mut refuse,
        },
        locale,
    )
}

struct MediaOptions<'a> {
    source_path: &'a Path,
    format: &'a FormatSpec,
    verification: VerificationLevel,
    bad_blocks: Option<BadBlockPasses>,
    /// Runtime UEFI media validation.
    uefi_validation: bool,
    customization: Option<&'a WindowsCustomization>,
}

fn write_iso_media(
    target: &Target<'_>,
    source: &File,
    options: MediaOptions<'_>,
    report: &mut Reporter<'_>,
) -> Result<(), HelperError> {
    let MediaOptions {
        source_path,
        format,
        verification,
        bad_blocks,
        uefi_validation,
        customization,
    } = options;
    let udisks = target.udisks;
    let cancel = target.cancel;
    // Everything that can be checked is checked before the first write.
    let mut plan = plan_iso_media(
        source,
        source_path,
        format,
        IsoOptions {
            customization,
            validate: uefi_validation,
        },
        target.identity.size_bytes,
        // sysfs does not report a track length; USB drives translate to 63.
        Geometry::new(
            target.identity.logical_sector_size,
            DEFAULT_SECTORS_PER_TRACK,
        ),
        report,
    )?;
    let (needs, layout) = (plan.needs(), plan.layout());

    if let Some(passes) = bad_blocks {
        report.stage(ProgressStage::Authorizing, "Opening the device");
        let device = target.open_raw()?;
        test_bad_blocks(passes, &device, target.identity.size_bytes, cancel, report)?;
    }
    check_cancel(cancel)?;

    report.stage(ProgressStage::Partitioning, table_kind(format.scheme));
    let gpt = format.scheme == PartitionScheme::Gpt;
    let Created {
        data,
        data_span,
        uefi,
    } = if format.bios.old_bios_fixes {
        create_old_bios_partitions(target, &layout, format, report)?
    } else {
        create_standard_partitions(target, &layout, format, needs.bios_boot)?
    };
    check_cancel(cancel)?;

    report.stage(ProgressStage::Formatting, format.filesystem.as_str());
    format_volume(udisks, &data, format)?;
    if let Some((uefi_block, _)) = &uefi {
        udisks.format(
            uefi_block,
            "vfat",
            Some(winmedia::UEFI_NTFS_LABEL),
            &[],
            false,
            false,
        )?;
        let mounted = Mounted::new(udisks, uefi_block, "")?;
        winmedia::write_uefi_ntfs_files(&mounted.path)?;
        mounted.unmount()?;
        if gpt {
            udisks.set_partition_flags(uefi_block, winmedia::GPT_NO_DRIVE_LETTER)?;
        }
        report.log("Installed the UEFI:NTFS boot partition.");
    }
    check_cancel(cancel)?;

    report.stage(ProgressStage::ExtractingFiles, plan.copy_detail());
    let mounted = Mounted::new(udisks, &data, "")?;
    let mut copies = copy_iso_files(&mut plan, &mounted.path, cancel, report)?;
    if let Some(label) = &format.extended_label {
        engine::add_extended_label(&mounted.path, label, &mut copies, report);
    }
    let written_root = mounted.path.clone();
    report.stage(ProgressStage::Syncing, "Flushing the copied files");
    mounted.unmount()?;
    check_cancel(cancel)?;

    if needs.bios_boot {
        report.stage(
            ProgressStage::InstallingBootloader,
            "Writing BIOS boot code",
        );
        match &plan {
            IsoMedia::Windows(_) => {
                let mbr = install_bios_boot_code(
                    target,
                    data_span.offset,
                    format.filesystem,
                    &format.bios,
                )?;
                report.log(format!(
                    "Installed the {mbr} and the partition boot record."
                ));
            }
            // Upstream `WriteMBR`: Syslinux and GRUB media get their own
            // MBR, never the Rufus or Windows 7 one.
            IsoMedia::Linux(linux) => {
                unmount_all(udisks, target.disk)?;
                let device = target.open_raw()?;
                if let Some(ldlinux) = install_linux_bios(&device, linux, data_span.offset, report)?
                {
                    copies.push(CopiedFile::of(written_root.join("ldlinux.sys"), &ldlinux));
                }
            }
        }
    }

    if verification != VerificationLevel::None {
        report.stage(ProgressStage::Verifying, "Reading the copied files back");
        let mounted = Mounted::new(udisks, &data, "ro")?;
        verify_copied_files(&copies, &written_root, &mounted.path, cancel, report)?;
        mounted.unmount()?;
    }

    Ok(())
}

/// The partitions of a finished layout.
struct Created {
    data: ObjectPath,
    data_span: Span,
    uefi: Option<(ObjectPath, Span)>,
}

/// Upstream's default layout through udisks2's `CreatePartition`.
fn create_standard_partitions(
    target: &Target<'_>,
    layout: &Layout,
    format: &FormatSpec,
    bios_boot: bool,
) -> Result<Created, HelperError> {
    let udisks = target.udisks;
    udisks.format(
        target.disk,
        table_kind(format.scheme),
        None,
        &[],
        false,
        false,
    )?;
    let gpt = format.scheme == PartitionScheme::Gpt;
    let data = udisks.create_partition(
        target.disk,
        layout.data.offset,
        layout.data.size,
        partition_type(format.filesystem, format.scheme),
        if gpt {
            winmedia::MAIN_PARTITION_NAME
        } else {
            ""
        },
    )?;
    let data_geometry = udisks.partition_geometry(&data)?;
    let data_span = Span {
        offset: data_geometry.offset,
        size: data_geometry.size,
    };
    let uefi = match layout.uefi_ntfs {
        Some(span) => Some(create_uefi_ntfs(udisks, target.disk, span, gpt)?),
        None => None,
    };
    if let Some((_, uefi_span)) = &uefi {
        if data_span.end() > uefi_span.offset {
            return Err(HelperError::Operation(
                "the partitions were not created where planned".into(),
            ));
        }
    }
    if bios_boot {
        udisks.set_partition_flags(&data, winmedia::MBR_ACTIVE)?;
    }
    Ok(Created {
        data,
        data_span,
        uefi,
    })
}

/// The layout of "Add fixes for old BIOSes": the data partition two tracks in
/// and a one-track type 0xEA partition (or UEFI:NTFS) at the end of the disk.
///
/// udisks2's `CreatePartition` aligns every partition to its optimal grain
/// (1 MiB), which would silently undo the fix, so the table is written to
/// sector 0 through the raw descriptor (the same authorization that the BIOS
/// boot code needs) and the partitions are then found once the kernel has
/// re-read it. udev re-reads a whole disk's table when a writer closes it.
fn create_old_bios_partitions(
    target: &Target<'_>,
    layout: &Layout,
    format: &FormatSpec,
    report: &mut Reporter<'_>,
) -> Result<Created, HelperError> {
    let udisks = target.udisks;
    // A fresh, empty MBR with a new disk signature.
    udisks.format(target.disk, "dos", None, &[], false, false)?;
    unmount_all(udisks, target.disk)?;
    report.stage(ProgressStage::Authorizing, "Opening the device");
    let device = target.open_raw()?;
    write_old_bios_table(
        &device,
        layout,
        format.filesystem,
        target.identity.logical_sector_size.max(512),
    )?;
    drop(device);
    report.stage(ProgressStage::Partitioning, "MBR with old-BIOS fixes");
    let created = adopt_old_bios_partitions(udisks, target.disk, layout, target.cancel)?;
    report.log("Created the old-BIOS partition layout.");
    Ok(created)
}

/// Replace the partition table in sector 0 with the old-BIOS layout.
pub(crate) fn write_old_bios_table(
    device: &File,
    layout: &Layout,
    filesystem: FileSystem,
    sector_size: u32,
) -> Result<(), HelperError> {
    let entries = winmedia::mbr_entries(layout, filesystem, sector_size)?;
    let mut sector = [0u8; 512];
    device.read_exact_at(&mut sector, 0)?;
    bios::write_partition_table(&mut sector, &entries)
        .map_err(|error| HelperError::Operation(error.to_string()))?;
    device.write_all_at(&sector, 0)?;
    device.sync_all()?;
    Ok(())
}

/// Wait for udisks2 to publish the partitions of `layout` and check that
/// each sits exactly where planned.
fn adopt_old_bios_partitions(
    udisks: &Udisks,
    disk: &ObjectPath,
    layout: &Layout,
    cancel: &CancellationToken,
) -> Result<Created, HelperError> {
    let wanted: Vec<Span> = std::iter::once(layout.data)
        .chain(layout.extras().map(|(span, _)| span))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut nudged = false;
    let found = loop {
        check_cancel(cancel)?;
        let mut found = Vec::new();
        for part in udisks.partitions(disk)? {
            if let Ok(geometry) = udisks.partition_geometry(&part) {
                found.push((part, geometry));
            }
        }
        if found.len() == wanted.len() {
            let mut ordered = Vec::new();
            for span in &wanted {
                match found
                    .iter()
                    .find(|(_, geometry)| geometry.offset == span.offset)
                {
                    Some(entry) if entry.1.size == span.size => ordered.push(entry.clone()),
                    Some(entry) => {
                        return Err(HelperError::Operation(format!(
                        "the kernel sees the partition at byte {} as {} bytes, not the planned {}",
                        span.offset, entry.1.size, span.size
                    )))
                    }
                    None => break,
                }
            }
            if ordered.len() == wanted.len() {
                break ordered;
            }
        }
        if Instant::now() >= deadline {
            return Err(HelperError::Operation(
                "the kernel did not report the new partitions; unplug the drive, plug it in again, and try once more"
                    .into(),
            ));
        }
        if !nudged && Instant::now() + Duration::from_secs(27) >= deadline {
            // Ask udev to look at the disk again once, early on.
            nudged = true;
            let _ = udisks.rescan(disk);
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let span_of = |geometry: &crate::udisks::PartitionGeometry| Span {
        offset: geometry.offset,
        size: geometry.size,
    };
    let mut found = found.into_iter();
    let (data, data_geometry) = found
        .next()
        .ok_or_else(|| HelperError::Operation("the data partition is missing".into()))?;
    let uefi = match layout.uefi_ntfs {
        Some(_) => found
            .next()
            .map(|(block, geometry)| (block, span_of(&geometry))),
        None => None,
    };
    Ok(Created {
        data,
        data_span: span_of(&data_geometry),
        uefi,
    })
}

fn create_uefi_ntfs(
    udisks: &Udisks,
    disk: &ObjectPath,
    span: Span,
    gpt: bool,
) -> Result<(ObjectPath, Span), HelperError> {
    let (kind, name) = if gpt {
        (winmedia::GPT_BASIC_DATA, winmedia::UEFI_NTFS_NAME)
    } else {
        ("0xef", "")
    };
    let block = udisks.create_partition(disk, span.offset, span.size, kind, name)?;
    let geometry = udisks.partition_geometry(&block)?;
    if geometry.size < winmedia::UEFI_NTFS_SIZE - 64 * 1024 {
        return Err(HelperError::Operation(
            "the UEFI:NTFS partition came out too small".into(),
        ));
    }
    Ok((
        block,
        Span {
            offset: geometry.offset,
            size: geometry.size,
        },
    ))
}

/// Syslinux or GRUB 2 for a Linux image, through `device`: the raw target
/// (or, in tests, its backing file) with every volume unmounted. Returns the
/// patched `ldlinux.sys` contents when Syslinux was installed.
fn install_linux_bios(
    device: &File,
    plan: &LinuxMediaPlan,
    data_offset: u64,
    report: &mut Reporter<'_>,
) -> Result<Option<Vec<u8>>, HelperError> {
    let mut read = |offset: u64, buf: &mut [u8]| -> Result<(), HelperError> {
        Ok(device.read_exact_at(buf, offset)?)
    };
    let mut write = |offset: u64, buf: &[u8]| -> Result<(), HelperError> {
        Ok(device.write_all_at(buf, offset)?)
    };
    let mut lines = Vec::new();
    let ldlinux = plan.install_bios(
        &mut BootDisk {
            read: &mut read,
            write: &mut write,
        },
        data_offset,
        &mut |line| lines.push(line),
    )?;
    device.sync_all()?;
    drop_cached_pages(device)?;
    for line in lines {
        report.log(line);
    }
    Ok(ldlinux)
}

/// Write the MBR (Windows 7 or Rufus) and the partition boot record, and
/// return which MBR it was.
fn install_bios_boot_code(
    target: &Target<'_>,
    data_offset: u64,
    filesystem: FileSystem,
    bios_options: &BiosBootOptions,
) -> Result<&'static str, HelperError> {
    unmount_all(target.udisks, target.disk)?;
    let device = target.open_raw()?;
    let mut sector = [0u8; 512];
    device.read_exact_at(&mut sector, 0)?;
    let mbr = winmedia::install_mbr(&mut sector, bios_options)?;
    device.write_all_at(&sector, 0)?;
    let sector_size = u64::from(target.identity.logical_sector_size.max(512));
    let start = boot_record_start(data_offset, sector_size)?;
    let mut area = vec![0u8; winmedia::BOOT_AREA_BYTES];
    device.read_exact_at(&mut area, data_offset)?;
    winmedia::patch_boot_record(&mut area, filesystem, start)?;
    device.write_all_at(&area, data_offset)?;
    device.sync_all()?;
    Ok(mbr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_core::plan::BootMode;
    use rufust_image::isofs;

    #[test]
    fn partition_types_follow_upstream() {
        assert_eq!(
            partition_type(FileSystem::Ntfs, PartitionScheme::Gpt),
            winmedia::GPT_BASIC_DATA
        );
        assert_eq!(
            partition_type(FileSystem::Ext4, PartitionScheme::Gpt),
            GPT_LINUX_DATA
        );
        assert_eq!(
            partition_type(FileSystem::Fat32, PartitionScheme::Mbr),
            "0x0c"
        );
        assert_eq!(
            partition_type(FileSystem::Fat, PartitionScheme::Mbr),
            "0x0e"
        );
        assert_eq!(
            partition_type(FileSystem::Ntfs, PartitionScheme::Mbr),
            "0x07"
        );
        assert_eq!(
            partition_type(FileSystem::ExFat, PartitionScheme::Mbr),
            "0x07"
        );
        assert_eq!(
            partition_type(FileSystem::Ext4, PartitionScheme::Mbr),
            "0x83"
        );
    }

    #[test]
    fn verification_reads_the_written_bytes() {
        let mut file = tempfile_with(b"rufus verification payload");
        let digest: [u8; 32] = Sha256::digest(b"rufus verification payload").into();
        let cancel = CancellationToken::new();
        verify_file_hash(&file, 26, &digest, &cancel).expect("matching hash");
        file.write_all_at(b"R", 0).expect("corrupt");
        assert!(verify_file_hash(&file, 26, &digest, &cancel).is_err());
        file.flush().expect("flush");
    }

    fn tempfile_with(bytes: &[u8]) -> File {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE)
            .mode(0o600)
            .open(std::env::temp_dir())
            .expect("anonymous file");
        file.write_all(bytes).expect("write payload");
        file
    }

    /// A label no file system stores whole.
    const EXTENDED_LABEL: &str = "Windows media – étiquette 日本語, over 32 characters";

    /// The engine's real file I/O (positional writes, `fsync`, dropping the
    /// page cache) under a two-pass bad-block test, on a regular file.
    #[test]
    fn a_two_pass_bad_block_test_runs_through_the_file_closures() {
        let size = 5 * MIB as usize;
        let file = tempfile_with(&vec![0x11; size]);
        let mut sink: EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 1,
        };
        test_bad_blocks(
            BadBlockPasses::Two,
            &file,
            size as u64,
            &CancellationToken::new(),
            &mut report,
        )
        .expect("healthy file");
        let mut content = vec![0u8; size];
        file.read_exact_at(&mut content, 0).expect("read back");
        // The last pass is 0xaa; the first and last MiB are zeroed again.
        assert!(content[..MIB as usize].iter().all(|byte| *byte == 0));
        assert!(content[size - MIB as usize..].iter().all(|byte| *byte == 0));
        assert!(content[MIB as usize..size - MIB as usize]
            .iter()
            .all(|byte| *byte == 0xaa));
    }

    struct LoopDisk<'a> {
        udisks: &'a Udisks,
        block: ObjectPath,
    }

    impl Drop for LoopDisk<'_> {
        fn drop(&mut self) {
            let _ = unmount_all(self.udisks, &self.block);
            let _ = self.udisks.loop_delete(&self.block);
        }
    }

    /// Check a runtime validation `md5sum.txt` on a mounted volume: every sum is
    /// of the file now on the volume, and the header totals the listed files.
    /// Returns the listed names with their sums, in order.
    fn assert_md5sum_list(root: &Path) -> Vec<(String, String)> {
        use md5::Md5;
        let list = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let mut lines = list.lines();
        let header = lines.next().expect("header");
        let (mut total, mut listed) = (0u64, Vec::new());
        for line in lines {
            let (sum, name) = line.split_once("  ./").expect("md5sum line");
            let bytes = std::fs::read(root.join(name)).expect("listed file");
            assert_eq!(sum, crate::hex_lower(&Md5::digest(&bytes)), "{name}");
            total += bytes.len() as u64;
            listed.push((name.to_owned(), sum.to_owned()));
        }
        assert_eq!(header, format!("# md5sum_totalbytes = 0x{total:x}"));
        listed
    }

    fn windows_fixture(dir: &Path) -> PathBuf {
        use rufust_image::isofs::fixture::{self, Node};
        let path = dir.join("windows.iso");
        std::fs::write(
            &path,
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
        path
    }

    /// A Windows 11 25H2 layout with a real WIM index, for customization,
    /// and a wimlib-built `boot.wim` carrying the CA 2023 signed files.
    fn windows_11_fixture(dir: &Path) -> PathBuf {
        use rufust_image::isofs::fixture::{self, Node};
        let install = rufust_image::wim::fixture(
            r#"<WIM><IMAGE INDEX="1"><NAME>Windows 11 Pro</NAME><DISPLAYNAME>Windows 11 Pro</DISPLAYNAME>
<WINDOWS><ARCH>9</ARCH><VERSION><MAJOR>10</MAJOR><MINOR>0</MINOR><BUILD>26200</BUILD></VERSION></WINDOWS></IMAGE></WIM>"#,
        );
        let mut setup = vec![0u8; 0x200];
        setup[..2].copy_from_slice(b"MZ");
        setup[0x3c] = 0x80;
        setup[0x80..0x84].copy_from_slice(b"PE\0\0");
        setup[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        let path = dir.join("windows11.iso");
        std::fs::write(
            &path,
            fixture::udf(vec![
                Node::File("bootmgr", 4096),
                Node::File("bootmgr.efi", 4096),
                Node::Bytes("setup.exe", setup),
                Node::Dir(
                    "efi",
                    vec![
                        Node::Dir("boot", vec![Node::File("bootx64.efi", 9000)]),
                        Node::Dir(
                            "microsoft",
                            vec![Node::Dir(
                                "boot",
                                vec![Node::Dir("fonts", vec![Node::File("wgl4_boot.ttf", 500)])],
                            )],
                        ),
                    ],
                ),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("appraiserres.dll", 3000),
                        Node::Bytes(
                            "boot.wim",
                            rufust_image::wim_read::fixture::BOOT_LZX.to_vec(),
                        ),
                        Node::Bytes("install.wim", install),
                    ],
                ),
            ]),
        )
        .expect("write ISO fixture");
        path
    }

    /// The Windows User Experience options through the real daemon: the
    /// answer file, bypass files, and CA 2023 signed boot files land on the
    /// media and pass verification.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_device_windows_media_carries_the_answer_file() {
        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-udisks-wue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let iso_path = windows_11_fixture(&dir);
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join("disk.img"))
            .expect("backing file");
        disk_file.set_len(320 * MIB).expect("size backing file");
        let block = udisks.loop_setup(&disk_file).expect("loop setup");
        let disk = LoopDisk {
            udisks: &udisks,
            block,
        };
        let number = udisks.device_number(&disk.block).expect("device number");
        let identity = DeviceIdentity {
            node: PathBuf::from("/dev/loop"),
            sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
            kernel_name: "loop".into(),
            major: libc::major(number),
            minor: libc::minor(number),
            size_bytes: udisks.size(&disk.block).expect("size"),
            logical_sector_size: 512,
            model: String::new(),
            vendor: String::new(),
            serial: String::new(),
            transport: String::new(),
            removable: true,
            read_only: false,
        };
        let cancel = CancellationToken::new();
        let target = Target {
            udisks: &udisks,
            disk: &disk.block,
            identity: &identity,
            cancel: &cancel,
        };
        let format = FormatSpec {
            scheme: PartitionScheme::Gpt,
            boot_mode: BootMode::Uefi,
            filesystem: FileSystem::Ntfs,
            label: "CCCOMA_X64FRE_EN-US_DV9".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: rufust_core::plan::BiosBootOptions::default(),
            extended_label: None,
        };
        let customization = WindowsCustomization {
            bypass_requirements: true,
            no_online_account: true,
            local_account: Some("rufust".into()),
            no_data_collection: true,
            use_ca2023_bootloaders: true,
            ..WindowsCustomization::default()
        };
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = std::sync::Arc::clone(&events);
        let mut sink: EventSink = Box::new(move |event| {
            collected.lock().expect("events").push(event);
        });
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 10,
        };
        let source = File::open(&iso_path).expect("open ISO fixture");
        write_iso_media(
            &target,
            &source,
            MediaOptions {
                source_path: Path::new("windows.iso"),
                format: &format,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                uefi_validation: true,
                customization: Some(&customization),
            },
            &mut report,
        )
        .expect("customized Windows media");
        let logged: Vec<String> = events
            .lock()
            .expect("events")
            .iter()
            .filter_map(|event| match event {
                HelperEvent::Log { line, .. } => Some(line.clone()),
                _ => None,
            })
            .collect();
        assert!(
            logged.iter().any(|line| line == "• Bypass SB/TPM/RAM"),
            "{logged:?}"
        );

        let data = udisks
            .partitions(&disk.block)
            .expect("partitions")
            .into_iter()
            .find(|part| {
                udisks
                    .partition_geometry(part)
                    .is_ok_and(|geometry| geometry.number == 1)
            })
            .expect("data partition");
        let mounted = Mounted::new(&udisks, &data, "ro").expect("mount data");
        let answer =
            std::fs::read_to_string(mounted.path.join("autounattend.xml")).expect("answer file");
        assert!(answer.contains("BypassTPMCheck"));
        assert!(answer.contains("<Name>rufust</Name>"));
        assert_eq!(
            std::fs::metadata(mounted.path.join("sources/appraiserres.dll"))
                .expect("placeholder")
                .len(),
            0
        );
        assert!(mounted.path.join("sources/appraiserres.bak").is_file());
        assert!(mounted.path.join("setup.dll").is_file());
        assert_eq!(
            std::fs::read(mounted.path.join("setup.exe"))
                .expect("wrapper")
                .len(),
            include_bytes!("../assets/setup/setup_x64.exe").len()
        );
        assert!(
            logged
                .iter()
                .any(|line| line.starts_with("Replaced 4 EFI bootloader files")),
            "{logged:?}"
        );
        let signed = rufust_image::wim_read::fixture::setup_files(true);
        let signed = |path: &str| {
            signed
                .iter()
                .find(|(name, _)| *name == path)
                .expect("fixture file")
                .1
                .clone()
        };
        for (media, wim) in [
            // With validation on, the 2023-signed loader is the one that moved
            // to _original.efi; the validator is where it was.
            (
                "efi/boot/bootx64_original.efi",
                "Windows/Boot/EFI_EX/bootmgfw_EX.efi",
            ),
            ("bootmgr.efi", "Windows/Boot/EFI_EX/bootmgr_EX.efi"),
            (
                "efi/microsoft/boot/fonts/wgl4_boot.ttf",
                "Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf",
            ),
            (
                "efi/microsoft/boot/fonts/segmono_boot.ttf",
                "Windows/Boot/Fonts_EX/segmono_boot_EX.ttf",
            ),
        ] {
            assert_eq!(
                std::fs::read(mounted.path.join(media)).expect(media),
                signed(wim),
                "{media}"
            );
        }
        // Runtime UEFI media validation through the real daemon: every sum in
        // md5sum.txt is of the file now on the volume, the answer file and
        // the backups are not listed, and setup.dll closes the list. The CA
        // 2023 files are listed with their final bytes and names (Rufus
        // 4.16): the 2023 loader as bootx64_original.efi, bootmgr.efi as
        // replaced.
        let listed = assert_md5sum_list(&mounted.path);
        assert_eq!(
            listed.last().map(|(name, _)| name.as_str()),
            Some("setup.dll")
        );
        for name in [
            "bootmgr",
            "bootmgr.efi",
            "efi/boot/bootx64_original.efi",
            "sources/appraiserres.dll",
            "setup.exe",
        ] {
            assert!(listed.iter().any(|(listed, _)| listed == name), "{name}");
        }
        let sum_of = |name: &str| {
            listed
                .iter()
                .find(|(listed, _)| listed == name)
                .map(|(_, sum)| sum.clone())
                .expect(name)
        };
        assert_eq!(
            sum_of("efi/boot/bootx64_original.efi"),
            crate::hex_lower(&md5::Md5::digest(signed(
                "Windows/Boot/EFI_EX/bootmgfw_EX.efi"
            )))
        );
        assert_eq!(
            sum_of("bootmgr.efi"),
            crate::hex_lower(&md5::Md5::digest(signed(
                "Windows/Boot/EFI_EX/bootmgr_EX.efi"
            )))
        );
        assert!(!listed.iter().any(|(name, _)| name.ends_with(".bak")));
        assert!(!listed.iter().any(|(name, _)| name == "autounattend.xml"));
        assert_eq!(
            std::fs::read(mounted.path.join("efi/boot/bootx64.efi")).expect("validator"),
            crate::uefi_validation::LOADERS[1].1
        );
        mounted.unmount().expect("unmount data");
        drop(disk);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plain format through the real daemon, with and without the extended
    /// label files: the volume is mounted as the user, `autorun.inf` carries
    /// the label as typed (the file system keeps its shortened one), and the
    /// icon is the Rufus icon set.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_device_format_adds_the_extended_label_files_on_request() {
        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-udisks-label-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        for (scheme, filesystem) in [
            (PartitionScheme::Gpt, FileSystem::Fat32),
            (PartitionScheme::Mbr, FileSystem::ExFat),
            (PartitionScheme::Gpt, FileSystem::Ntfs),
            (PartitionScheme::SuperFloppy, FileSystem::Fat32),
        ] {
            let disk_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join("disk.img"))
                .expect("backing file");
            disk_file.set_len(128 * MIB).expect("size backing file");
            let block = udisks.loop_setup(&disk_file).expect("loop setup");
            let disk = LoopDisk {
                udisks: &udisks,
                block,
            };
            let number = udisks.device_number(&disk.block).expect("device number");
            let identity = DeviceIdentity {
                node: PathBuf::from("/dev/loop"),
                sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
                kernel_name: "loop".into(),
                major: libc::major(number),
                minor: libc::minor(number),
                size_bytes: udisks.size(&disk.block).expect("size"),
                logical_sector_size: 512,
                model: String::new(),
                vendor: String::new(),
                serial: String::new(),
                transport: String::new(),
                removable: true,
                read_only: false,
            };
            let cancel = CancellationToken::new();
            let target = Target {
                udisks: &udisks,
                disk: &disk.block,
                identity: &identity,
                cancel: &cancel,
            };
            for wanted in [true, false] {
                let format = FormatSpec {
                    scheme,
                    boot_mode: BootMode::NonBootable,
                    filesystem,
                    label: filesystem.volume_label(EXTENDED_LABEL),
                    cluster_size: None,
                    persistence_bytes: 0,
                    quick_format: true,
                    bios: rufust_core::plan::BiosBootOptions::default(),
                    extended_label: wanted.then(|| EXTENDED_LABEL.to_owned()),
                };
                let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let collected = std::sync::Arc::clone(&events);
                let mut sink: EventSink = Box::new(move |event| {
                    collected.lock().expect("events").push(event);
                });
                let mut report = Reporter {
                    job_id: JobId::new(1),
                    sink: &mut sink,
                    step: 0,
                    total: 5,
                };
                format_media(&target, &format, None, &mut report)
                    .unwrap_or_else(|error| panic!("{scheme:?} {filesystem:?}: {error}"));

                let volume = if scheme == PartitionScheme::SuperFloppy {
                    disk.block.clone()
                } else {
                    udisks
                        .partitions(&disk.block)
                        .expect("partitions")
                        .into_iter()
                        .next()
                        .expect("data partition")
                };
                let mounted = Mounted::new(&udisks, &volume, "ro")
                    .unwrap_or_else(|error| panic!("{scheme:?} {filesystem:?} mount: {error}"));
                let inf = std::fs::read(mounted.path.join("autorun.inf"));
                let ico = std::fs::read(mounted.path.join("autorun.ico"));
                mounted.unmount().expect("unmount");
                if wanted {
                    assert_eq!(
                        inf.expect("autorun.inf"),
                        crate::autorun::inf(EXTENDED_LABEL),
                        "{scheme:?} {filesystem:?}"
                    );
                    assert_eq!(ico.expect("autorun.ico"), crate::autorun::icon());
                    let logged = events.lock().expect("events").iter().any(|event| {
                        matches!(event, HelperEvent::Log { line, .. }
                            if line == "Created autorun.inf and autorun.ico")
                    });
                    assert!(logged);
                } else {
                    assert!(inf.is_err() && ico.is_err(), "{scheme:?} {filesystem:?}");
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FAT32 media from an image whose `install.wim` is over the (lowered)
    /// FAT32 limit: the WIM is split into `.swm` parts through the real
    /// daemon, the parts pass read-back, and they rebuild the original.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_devices_split_install_wim_for_fat32() {
        use rufust_image::isofs::fixture::{self, Node};
        use winmedia::tests::{assert_parts_rebuild, split_fixture_wim, SMALL_SPLIT};

        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-udisks-swm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let wim = split_fixture_wim();
        let iso_path = dir.join("windows-split.iso");
        std::fs::write(
            &iso_path,
            fixture::udf(vec![
                Node::File("bootmgr", 4096),
                Node::Bytes("md5sum.txt", winmedia::tests::wim_list(&wim.bytes)),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 9000)])],
                ),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("boot.wim", 7000),
                        Node::Bytes("install.wim", wim.bytes.clone()),
                    ],
                ),
            ]),
        )
        .expect("write ISO fixture");
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join("disk.img"))
            .expect("backing file");
        disk_file.set_len(320 * MIB).expect("size backing file");
        let block = udisks.loop_setup(&disk_file).expect("loop setup");
        let disk = LoopDisk {
            udisks: &udisks,
            block,
        };
        let number = udisks.device_number(&disk.block).expect("device number");
        let identity = DeviceIdentity {
            node: PathBuf::from("/dev/loop"),
            sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
            kernel_name: "loop".into(),
            major: libc::major(number),
            minor: libc::minor(number),
            size_bytes: udisks.size(&disk.block).expect("size"),
            logical_sector_size: 512,
            model: String::new(),
            vendor: String::new(),
            serial: String::new(),
            transport: String::new(),
            removable: true,
            read_only: false,
        };
        let cancel = CancellationToken::new();
        let target = Target {
            udisks: &udisks,
            disk: &disk.block,
            identity: &identity,
            cancel: &cancel,
        };
        let format = FormatSpec {
            scheme: PartitionScheme::Gpt,
            boot_mode: BootMode::Uefi,
            filesystem: FileSystem::Fat32,
            label: "CCCOMA_X64F".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: rufust_core::plan::BiosBootOptions::default(),
            extended_label: None,
        };
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = std::sync::Arc::clone(&events);
        let mut sink: EventSink = Box::new(move |event| {
            collected.lock().expect("events").push(event);
        });
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 9,
        };
        let source = File::open(&iso_path).expect("open ISO fixture");
        winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(Some(SMALL_SPLIT)));
        let result = write_iso_media(
            &target,
            &source,
            MediaOptions {
                source_path: &iso_path,
                format: &format,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                uefi_validation: true,
                customization: None,
            },
            &mut report,
        );
        winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(None));
        result.expect("FAT32 Windows media with a split install.wim");
        let events = events.lock().expect("events");
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Log { line, .. } if line.contains("will be split into sources/install.swm")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Progress {
                stage: ProgressStage::Verifying,
                ..
            }
        )));
        drop(events);

        let data = udisks
            .partitions(&disk.block)
            .expect("partitions")
            .into_iter()
            .find(|part| {
                udisks
                    .partition_geometry(part)
                    .is_ok_and(|geometry| geometry.number == 1)
            })
            .expect("data partition");
        let mounted = Mounted::new(&udisks, &data, "ro").expect("mount data");
        let sources = mounted.path.join("sources");
        assert!(!sources.join("install.wim").exists());
        let mut parts = Vec::new();
        for number in 1.. {
            let name = rufust_image::wim_split::part_name("install", number);
            match std::fs::read(sources.join(&name)) {
                Ok(bytes) => parts.push(bytes),
                Err(_) => break,
            }
        }
        assert!(parts.len() >= 4, "{} parts", parts.len());
        winmedia::tests::assert_split_list(&mounted.path, &parts);
        assert_parts_rebuild(&parts, &wim);
        mounted.unmount().expect("unmount data");
        drop(disk);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real Windows ISO, customized, on a loop device whose backing file
    /// is kept for a firmware boot test:
    /// `RUFUST_WINDOWS_ISO=… RUFUST_TEST_DISK=/path/disk.img [RUFUST_TEST_SILENT=1]
    /// [RUFUST_TEST_CA2023=1]`; the last needs 25H2 or later media.
    #[test]
    #[ignore = "needs udisks2, a Windows ISO, and about 9 GiB of disk space"]
    fn real_windows_iso_becomes_customized_media() {
        let iso_path = std::env::var_os("RUFUST_WINDOWS_ISO").expect("RUFUST_WINDOWS_ISO");
        let disk_path = std::env::var_os("RUFUST_TEST_DISK").expect("RUFUST_TEST_DISK");
        let silent = std::env::var_os("RUFUST_TEST_SILENT").is_some();
        let udisks = Udisks::connect().expect("udisks2");
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&disk_path)
            .expect("backing file");
        disk_file
            .set_len(9 * 1024 * MIB)
            .expect("size backing file");
        let block = udisks.loop_setup(&disk_file).expect("loop setup");
        let disk = LoopDisk {
            udisks: &udisks,
            block,
        };
        let number = udisks.device_number(&disk.block).expect("device number");
        let identity = DeviceIdentity {
            node: PathBuf::from("/dev/loop"),
            sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
            kernel_name: "loop".into(),
            major: libc::major(number),
            minor: libc::minor(number),
            size_bytes: udisks.size(&disk.block).expect("size"),
            logical_sector_size: 512,
            model: String::new(),
            vendor: String::new(),
            serial: String::new(),
            transport: String::new(),
            removable: true,
            read_only: false,
        };
        let cancel = CancellationToken::new();
        let target = Target {
            udisks: &udisks,
            disk: &disk.block,
            identity: &identity,
            cancel: &cancel,
        };
        let format = FormatSpec {
            scheme: PartitionScheme::Gpt,
            boot_mode: BootMode::Uefi,
            filesystem: FileSystem::Ntfs,
            label: "WIN11 (SILENT)".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: rufust_core::plan::BiosBootOptions::default(),
            extended_label: None,
        };
        let mut iso = File::open(&iso_path).expect("open ISO");
        let listing = isofs::list(&mut iso).expect("list").expect("listing");
        let windows = rufust_image::windows::inspect(&mut iso, &listing).expect("Windows ISO");
        let customization = WindowsCustomization {
            bypass_requirements: true,
            no_online_account: true,
            local_account: Some("rufust".into()),
            no_data_collection: true,
            regional: silent.then(|| rufust_helper_protocol::RegionalSettings {
                input_locale: "0409:00000409".into(),
                system_locale: "en-US".into(),
                user_locale: "en-US".into(),
                ui_language: "en-US".into(),
                time_zone: Some("UTC".into()),
            }),
            silent_install_index: silent.then(|| windows.editions[0].index),
            use_ca2023_bootloaders: std::env::var_os("RUFUST_TEST_CA2023").is_some(),
            ..WindowsCustomization::default()
        };
        let mut sink: EventSink = Box::new(|event| {
            if let HelperEvent::Log { line, .. } = event {
                eprintln!("{line}");
            }
        });
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 10,
        };
        write_iso_media(
            &target,
            &iso,
            MediaOptions {
                source_path: Path::new("windows.iso"),
                format: &format,
                verification: VerificationLevel::None,
                bad_blocks: None,
                uefi_validation: false,
                customization: Some(&customization),
            },
            &mut report,
        )
        .expect("customized Windows media");
    }

    /// A non-hybrid Linux ISO in ISO (file copy) mode through the real
    /// daemon: MBR + FAT32 for UEFI, then Syslinux applied to the backing
    /// file (raw access needs no authorization there), mapped through the
    /// FAT that mkfs.fat wrote, and read back through the kernel's vfat.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_devices_become_linux_media() {
        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-udisks-linux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let iso_path = dir.join("live.iso");
        std::fs::write(
            &iso_path,
            crate::linux_media::fixture::live_image("4.07", "2.12"),
        )
        .expect("write ISO fixture");
        let disk_path = dir.join("disk.img");
        let disk_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&disk_path)
            .expect("backing file");
        disk_file.set_len(320 * MIB).expect("size backing file");
        let block = udisks.loop_setup(&disk_file).expect("loop setup");
        let disk = LoopDisk {
            udisks: &udisks,
            block,
        };
        let number = udisks.device_number(&disk.block).expect("device number");
        let identity = DeviceIdentity {
            node: PathBuf::from("/dev/loop"),
            sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
            kernel_name: "loop".into(),
            major: libc::major(number),
            minor: libc::minor(number),
            size_bytes: udisks.size(&disk.block).expect("size"),
            logical_sector_size: 512,
            model: String::new(),
            vendor: String::new(),
            serial: String::new(),
            transport: String::new(),
            removable: true,
            read_only: false,
        };
        let cancel = CancellationToken::new();
        let target = Target {
            udisks: &udisks,
            disk: &disk.block,
            identity: &identity,
            cancel: &cancel,
        };
        let mut format = FormatSpec {
            scheme: PartitionScheme::Mbr,
            boot_mode: BootMode::Uefi,
            filesystem: FileSystem::Fat32,
            label: "LIVE MEDIA".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: rufust_core::plan::BiosBootOptions::default(),
            extended_label: Some("Live media".into()),
        };
        let mut sink: EventSink = Box::new(|_| {});
        let mut report = Reporter {
            job_id: JobId::new(1),
            sink: &mut sink,
            step: 0,
            total: 9,
        };
        let source = File::open(&iso_path).expect("open ISO fixture");
        write_iso_media(
            &target,
            &source,
            MediaOptions {
                source_path: &iso_path,
                format: &format,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                uefi_validation: true,
                customization: None,
            },
            &mut report,
        )
        .expect("UEFI Linux media");

        // What the BIOS step adds for "BIOS or UEFI", on the backing file.
        format.boot_mode = BootMode::Dual;
        let plan = plan_iso_media(
            &source,
            &iso_path,
            &format,
            IsoOptions {
                customization: None,
                validate: false,
            },
            identity.size_bytes,
            Geometry::new(512, DEFAULT_SECTORS_PER_TRACK),
            &mut report,
        )
        .expect("plan");
        let IsoMedia::Linux(plan) = plan else {
            panic!("a Linux image");
        };
        let data = udisks
            .partitions(&disk.block)
            .expect("partitions")
            .remove(0);
        let offset = udisks.partition_geometry(&data).expect("geometry").offset;
        let mounted = Mounted::new(&udisks, &data, "").expect("mount data");
        std::fs::write(
            mounted.path.join("ldlinux.sys"),
            crate::syslinux::Ldlinux::embedded(false).file_bytes(),
        )
        .expect("ldlinux.sys");
        let isolinux = std::fs::read_to_string(mounted.path.join("isolinux/isolinux.cfg"))
            .expect("isolinux.cfg");
        assert!(isolinux.contains("LIVE\\x20MEDIA"), "{isolinux}");
        // The extended label goes on Linux media too, as upstream `SetAutorun`.
        assert!(mounted.path.join("autorun.inf").is_file());
        assert!(mounted.path.join("autorun.ico").is_file());
        // Runtime UEFI media validation on Linux media: the list holds the
        // image's files with the patched configuration's final sum and the
        // loader under its new name; nothing Rufust made is listed.
        let listed = assert_md5sum_list(&mounted.path);
        let sum_of = |name: &str| {
            listed
                .iter()
                .find(|(listed, _)| listed == name)
                .map(|(_, sum)| sum.clone())
                .unwrap_or_else(|| panic!("{name} is not listed: {listed:?}"))
        };
        assert_eq!(
            sum_of("isolinux/isolinux.cfg"),
            crate::hex_lower(&md5::Md5::digest(isolinux.as_bytes()))
        );
        assert!(listed
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("efi/boot/bootx64_original.efi")));
        assert!(!listed
            .iter()
            .any(|(name, _)| name.starts_with("autorun") || name.contains("ldlinux")));
        mounted.unmount().expect("unmount data");
        unmount_all(&udisks, &disk.block).expect("unmount");
        let ldlinux = install_linux_bios(&disk_file, &plan, offset, &mut report)
            .expect("Syslinux")
            .expect("ldlinux.sys contents");
        let mut sector = [0u8; 512];
        disk_file.read_exact_at(&mut sector, 0).expect("read MBR");
        assert_eq!(&sector[..440], crate::syslinux::MBR_SYSLINUX);
        udisks.rescan(&disk.block).expect("rescan");
        let data = (0..100)
            .find_map(|_| {
                std::thread::sleep(Duration::from_millis(100));
                udisks.partitions(&disk.block).ok()?.into_iter().next()
            })
            .expect("data partition after rescan");
        let mounted = Mounted::new(&udisks, &data, "ro").expect("mount data read-only");
        assert_eq!(
            std::fs::read(mounted.path.join("ldlinux.sys")).expect("read ldlinux.sys"),
            ldlinux
        );
        mounted.unmount().expect("unmount data");
        drop(disk);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end through the real daemon on a loop device the test owns:
    /// partitioning, mkfs, UEFI:NTFS, file copy, and read-back verification.
    /// BIOS boot code is then applied to the backing file, which needs no
    /// authorization, and the volume must still mount and verify.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_devices_become_windows_media() {
        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-udisks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let iso_path = windows_fixture(&dir);
        for (scheme, filesystem, _target_system) in [
            (PartitionScheme::Gpt, FileSystem::Ntfs, BootMode::Uefi),
            (PartitionScheme::Mbr, FileSystem::Ntfs, BootMode::Dual),
            (PartitionScheme::Gpt, FileSystem::ExFat, BootMode::Uefi),
            (PartitionScheme::Mbr, FileSystem::Fat32, BootMode::Dual),
        ] {
            let disk_path = dir.join("disk.img");
            let disk_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&disk_path)
                .expect("backing file");
            disk_file.set_len(320 * MIB).expect("size backing file");
            let block = udisks.loop_setup(&disk_file).expect("loop setup");
            let disk = LoopDisk {
                udisks: &udisks,
                block,
            };
            let number = udisks.device_number(&disk.block).expect("device number");
            let identity = DeviceIdentity {
                node: PathBuf::from("/dev/loop"),
                sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
                kernel_name: "loop".into(),
                major: libc::major(number),
                minor: libc::minor(number),
                size_bytes: udisks.size(&disk.block).expect("size"),
                logical_sector_size: 512,
                model: String::new(),
                vendor: String::new(),
                serial: String::new(),
                transport: String::new(),
                removable: true,
                read_only: false,
            };
            // The lookups execute_with_udisks performs before writing.
            assert_eq!(
                udisks
                    .block_for_device(identity.major, identity.minor)
                    .expect("resolve by device number"),
                disk.block
            );
            let mut expected = TargetIdentity {
                node: identity.node.clone(),
                fingerprint: rufust_core::device::DeviceFingerprint {
                    number: rufust_core::device::DeviceNumber::new(identity.major, identity.minor),
                    canonical_sysfs_path: identity.sysfs_path.clone(),
                    size_bytes: identity.size_bytes,
                    logical_block_size: 512,
                    serial: None,
                    wwn: None,
                },
                display_name: "loop".into(),
                model: String::new(),
                serial: String::new(),
            };
            check_udisks_identity(&udisks, &disk.block, &expected).expect("identity");
            expected.fingerprint.size_bytes += 512;
            assert!(check_udisks_identity(&udisks, &disk.block, &expected).is_err());
            let cancel = CancellationToken::new();
            let target = Target {
                udisks: &udisks,
                disk: &disk.block,
                identity: &identity,
                cancel: &cancel,
            };
            let format = FormatSpec {
                scheme,
                // Raw boot code is applied below without authorization.
                boot_mode: BootMode::Uefi,
                filesystem,
                label: filesystem.volume_label("CCCOMA_X64FRE_EN-US_DV9"),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: Some(EXTENDED_LABEL.into()),
            };
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let collected = std::sync::Arc::clone(&events);
            let mut sink: EventSink = Box::new(move |event| {
                collected.lock().expect("events").push(event);
            });
            let mut report = Reporter {
                job_id: JobId::new(1),
                sink: &mut sink,
                step: 0,
                total: 9,
            };
            let source = File::open(&iso_path).expect("open ISO fixture");
            write_iso_media(
                &target,
                &source,
                MediaOptions {
                    source_path: Path::new("windows.iso"),
                    format: &format,
                    verification: VerificationLevel::FullReadback,
                    bad_blocks: None,
                    uefi_validation: false,
                    customization: None,
                },
                &mut report,
            )
            .unwrap_or_else(|error| panic!("{scheme:?} {filesystem:?}: {error}"));
            assert!(events.lock().expect("events").iter().any(|event| matches!(
                event,
                HelperEvent::Progress {
                    stage: ProgressStage::ExtractingFiles,
                    unit: ProgressUnit::Bytes,
                    ..
                }
            )));

            let partitions = udisks.partitions(&disk.block).expect("partitions");
            let mut geometry = partitions
                .iter()
                .map(|part| (udisks.partition_geometry(part).expect("geometry"), part))
                .collect::<Vec<_>>();
            geometry.sort_by_key(|(geometry, _)| geometry.number);
            let needs =
                winmedia::requirements(filesystem, scheme, BootMode::Uefi).expect("requirements");
            assert_eq!(geometry.len(), if needs.uefi_ntfs { 2 } else { 1 });
            assert_eq!(geometry[0].0.offset, MIB);
            if needs.uefi_ntfs {
                let (uefi, part) = &geometry[1];
                assert_eq!(uefi.size, MIB);
                assert_eq!(uefi.offset, geometry[0].0.offset + geometry[0].0.size);
                if scheme == PartitionScheme::Gpt {
                    let name: String = udisks.partition_property(part, "Name").expect("name");
                    let flags: u64 = udisks.partition_property(part, "Flags").expect("flags");
                    let kind: String = udisks.partition_property(part, "Type").expect("type");
                    assert_eq!(name, "UEFI:NTFS");
                    assert_eq!(
                        flags & winmedia::GPT_NO_DRIVE_LETTER,
                        winmedia::GPT_NO_DRIVE_LETTER
                    );
                    assert_eq!(kind, winmedia::GPT_BASIC_DATA);
                } else {
                    let kind: String = udisks.partition_property(part, "Type").expect("type");
                    assert_eq!(kind, "0xef");
                }
                let mounted = Mounted::new(&udisks, part, "ro").expect("mount UEFI:NTFS");
                assert_eq!(
                    std::fs::read(mounted.path.join("EFI/Boot/bootx64.efi")).expect("bootx64"),
                    winmedia::UEFI_NTFS_FILES
                        .iter()
                        .find(|(path, _)| *path == "EFI/Boot/bootx64.efi")
                        .expect("payload")
                        .1
                );
                mounted.unmount().expect("unmount UEFI:NTFS");
            }

            if scheme == PartitionScheme::Mbr {
                // What install_bios_boot_code writes, applied to the backing file.
                udisks
                    .set_partition_flags(geometry[0].1, winmedia::MBR_ACTIVE)
                    .expect("mark active");
                unmount_all(&udisks, &disk.block).expect("unmount");
                let data_offset = geometry[0].0.offset;
                let mut sector = [0u8; 512];
                disk_file.read_exact_at(&mut sector, 0).expect("read MBR");
                let table = sector[0x1be..0x1fe].to_vec();
                // Upstream's default: the Rufus MBR, which keeps the table.
                winmedia::install_mbr(&mut sector, &BiosBootOptions::default()).expect("MBR");
                assert_eq!(&sector[..bios::BOOT_CODE_LEN], bios::MBR_RUFUS);
                assert_eq!(&sector[0x1be..0x1fe], &table[..]);
                disk_file.write_all_at(&sector, 0).expect("write MBR");
                let mut area = vec![0u8; winmedia::BOOT_AREA_BYTES];
                disk_file
                    .read_exact_at(&mut area, data_offset)
                    .expect("read PBR");
                winmedia::patch_boot_record(&mut area, filesystem, (data_offset / 512) as u32)
                    .unwrap_or_else(|error| panic!("{filesystem:?} boot record: {error}"));
                disk_file
                    .write_all_at(&area, data_offset)
                    .expect("write PBR");
                disk_file.sync_all().expect("sync backing file");
                drop_cached_pages(&disk_file).expect("drop cache");
                udisks.rescan(&disk.block).expect("rescan");
            }

            // The boot-code writes make udev re-probe and re-create objects.
            let data = (0..100)
                .find_map(|_| {
                    std::thread::sleep(Duration::from_millis(100));
                    udisks
                        .partitions(&disk.block)
                        .ok()?
                        .into_iter()
                        .find(|part| {
                            udisks
                                .partition_geometry(part)
                                .is_ok_and(|geometry| geometry.number == 1)
                                && udisks.mount_points(part).is_ok()
                        })
                })
                .expect("data partition after rescan");
            let mounted = Mounted::new(&udisks, &data, "ro")
                .unwrap_or_else(|error| panic!("{scheme:?} {filesystem:?} mount: {error}"));
            let mut iso = File::open(&iso_path).expect("reopen ISO");
            let listing = isofs::list(&mut iso).expect("list").expect("listing");
            for entry in listing.entries.iter().filter(|entry| !entry.is_dir) {
                let mut expected = Vec::new();
                isofs::copy_file(&mut iso, entry, &mut [0u8; 65536], |chunk| {
                    expected.extend_from_slice(chunk);
                    Ok(())
                })
                .expect("read ISO entry");
                let actual = std::fs::read(mounted.path.join(&entry.path))
                    .unwrap_or_else(|error| panic!("{}: {error}", entry.path));
                assert!(actual == expected, "{} differs", entry.path);
            }
            // The extended label files were written with the rest and read back.
            assert_eq!(
                std::fs::read(mounted.path.join("autorun.inf")).expect("autorun.inf"),
                crate::autorun::inf(EXTENDED_LABEL)
            );
            assert_eq!(
                std::fs::read(mounted.path.join("autorun.ico")).expect("autorun.ico"),
                crate::autorun::icon()
            );
            mounted.unmount().expect("unmount data");
            // Optionally keep the media for a firmware boot test, with a
            // real EFI application standing in for Windows Setup.
            if let Some(keep) = std::env::var_os("RUFUST_TEST_KEEP_DIR") {
                if let Some(app) = std::env::var_os("RUFUST_TEST_EFI_APP") {
                    let mounted = Mounted::new(&udisks, &data, "").expect("mount data");
                    std::fs::copy(app, mounted.path.join("efi/boot/bootx64.efi"))
                        .expect("install EFI application");
                    mounted.unmount().expect("unmount data");
                }
                drop(disk);
                std::fs::copy(
                    &disk_path,
                    Path::new(&keep).join(format!("{scheme:?}-{filesystem:?}.img")),
                )
                .expect("keep disk image");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// "Add fixes for old BIOSes" through the real daemon on loop devices:
    /// the table written by `write_old_bios_table` is accepted by the kernel
    /// with every partition exactly where upstream's arithmetic puts it, and
    /// udisks2 can format, mount, and use a partition that starts two tracks
    /// in. The raw write goes to the backing file, which needs no
    /// authorization; the loop device is attached afterwards, which makes the
    /// kernel read the table. On a real disk the engine writes through
    /// `Block.OpenDevice` and udev re-reads the table when that descriptor
    /// closes, which only a physical test can show.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_devices_get_the_old_bios_layout() {
        use rufust_boot::bios::EXTRA_PARTITION_TYPE;

        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-oldbios-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        for (filesystem, cluster_size, uefi_ntfs) in [
            (FileSystem::Fat32, None, false),
            (FileSystem::Fat32, Some(4096), false),
            (FileSystem::Ntfs, None, true),
        ] {
            let what = format!("{filesystem:?} cluster {cluster_size:?}");
            let disk_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join("disk.img"))
                .expect("backing file");
            let size = 320 * MIB / (63 * 512) * (63 * 512);
            disk_file.set_len(size).expect("size backing file");
            let effective = bios::effective_cluster_size(filesystem, cluster_size, size, 512);
            let layout = winmedia::plan_old_bios_layout(
                size,
                Geometry::new(512, DEFAULT_SECTORS_PER_TRACK),
                Some(effective),
                uefi_ntfs,
            )
            .unwrap_or_else(|error| panic!("{what}: {error}"));
            assert_eq!(
                layout.data.offset % u64::from(effective),
                0,
                "{what}: cluster-aligned"
            );
            assert_eq!(layout.data.size % u64::from(effective), 0, "{what}");
            assert_ne!(
                layout.data.offset % MIB,
                0,
                "{what}: not a MiB-aligned start"
            );
            write_old_bios_table(&disk_file, &layout, filesystem, 512)
                .unwrap_or_else(|error| panic!("{what}: {error}"));

            // Attaching the loop device is what makes the kernel read the table.
            let block = udisks.loop_setup(&disk_file).expect("loop setup");
            let disk = LoopDisk {
                udisks: &udisks,
                block,
            };
            let cancel = CancellationToken::new();
            let created = adopt_old_bios_partitions(&udisks, &disk.block, &layout, &cancel)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            assert_eq!(created.data_span, layout.data, "{what}");
            assert_eq!(
                created.uefi.as_ref().map(|(_, span)| *span),
                layout.uefi_ntfs,
                "{what}"
            );
            let partitions = udisks.partitions(&disk.block).expect("partitions");
            assert_eq!(partitions.len(), 2, "{what}: data plus one extra partition");
            let kind: String = udisks
                .partition_property(&created.data, "Type")
                .expect("type");
            assert_eq!(
                kind,
                partition_type(filesystem, PartitionScheme::Mbr),
                "{what}"
            );
            let extra = partitions
                .iter()
                .find(|part| **part != created.data)
                .expect("extra partition");
            let extra_type: String = udisks.partition_property(extra, "Type").expect("type");
            assert_eq!(
                extra_type,
                if uefi_ntfs {
                    "0xef".to_owned()
                } else {
                    format!("{EXTRA_PARTITION_TYPE:#04x}")
                },
                "{what}"
            );

            // The partition two tracks in takes a file system and a file.
            let format = FormatSpec {
                scheme: PartitionScheme::Mbr,
                boot_mode: BootMode::Dual,
                filesystem,
                label: "OLDBIOS".into(),
                cluster_size,
                persistence_bytes: 0,
                quick_format: true,
                bios: BiosBootOptions {
                    old_bios_fixes: true,
                    disable_rufus_mbr: false,
                },
                extended_label: None,
            };
            format_volume(&udisks, &created.data, &format)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            let mounted = Mounted::new(&udisks, &created.data, "")
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            std::fs::write(mounted.path.join("probe.txt"), b"rufust").expect("write");
            mounted.unmount().expect("unmount");

            // The boot code the engine writes, applied to the backing file:
            // the Rufus MBR by default (boot flag 0x80), the Windows 7 MBR
            // once the Rufus MBR is disabled. The table must survive both.
            unmount_all(&udisks, &disk.block).expect("unmount");
            let mut sector = [0u8; 512];
            disk_file.read_exact_at(&mut sector, 0).expect("read MBR");
            let table = sector[0x1b8..0x1fe].to_vec();
            let mut windows7 = sector;
            winmedia::install_mbr(
                &mut windows7,
                &BiosBootOptions {
                    old_bios_fixes: true,
                    disable_rufus_mbr: true,
                },
            )
            .expect("Windows 7 MBR");
            assert_eq!(bios::rufus_mbr_id(&windows7), None, "{what}");
            assert_eq!(&windows7[0x1b8..0x1fe], &table[..], "{what}");
            let mut rufus = sector;
            winmedia::install_mbr(&mut rufus, &format.bios).expect("Rufus MBR");
            assert_eq!(&rufus[..bios::BOOT_CODE_LEN], bios::MBR_RUFUS, "{what}");
            assert_eq!(rufus[0x1be], 0x80, "{what}: BIOS drive 0x80");
            assert_eq!(&rufus[0x1bf..0x1fe], &table[7..], "{what}");
            disk_file.write_all_at(&rufus, 0).expect("write MBR");
            disk_file.sync_all().expect("sync backing file");
            drop_cached_pages(&disk_file).expect("drop cache");
            udisks.rescan(&disk.block).expect("rescan");
            let mut read_back = [0u8; 512];
            disk_file
                .read_exact_at(&mut read_back, 0)
                .expect("read back");
            assert_eq!(bios::rufus_mbr_id(&read_back), Some(0x80), "{what}");
            let entry = &read_back[0x1be..0x1ce];
            assert_eq!(
                u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]),
                (layout.data.offset / 512) as u32,
                "{what}"
            );
            // The kernel still sees the same partitions: the table is valid.
            let again = adopt_old_bios_partitions(&udisks, &disk.block, &layout, &cancel)
                .unwrap_or_else(|error| panic!("{what}: {error}"));
            assert_eq!(again.data_span, layout.data, "{what}");
            drop(disk);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FreeDOS media through the real daemon: udisks2 partitions and formats
    /// FAT16 and FAT32, the raw step runs on the backing file (the daemon
    /// would ask for authorization), and the kernel's vfat driver then reads
    /// every file back.
    #[test]
    #[ignore = "needs udisks2 and an active desktop session; attaches loop devices"]
    fn loop_devices_become_freedos_media() {
        use rufust_boot::freedos::{LOCALE_FILES, MBR_RUFUS, SYSTEM_FILES};

        let udisks = Udisks::connect().expect("udisks2");
        let dir = std::env::temp_dir().join(format!("rufust-freedos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("fixture directory");
        let locale = DosLocale::new("gr", 858).expect("locale");
        for (filesystem, mbr_type) in [(FileSystem::Fat, 0x0e), (FileSystem::Fat32, 0x0c)] {
            let disk_file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(dir.join("disk.img"))
                .expect("backing file");
            disk_file.set_len(320 * MIB).expect("size backing file");
            let block = udisks.loop_setup(&disk_file).expect("loop setup");
            let disk = LoopDisk {
                udisks: &udisks,
                block,
            };
            let number = udisks.device_number(&disk.block).expect("device number");
            let identity = DeviceIdentity {
                node: PathBuf::from("/dev/loop"),
                sysfs_path: PathBuf::from("/sys/devices/virtual/block/loop"),
                kernel_name: "loop".into(),
                major: libc::major(number),
                minor: libc::minor(number),
                size_bytes: udisks.size(&disk.block).expect("size"),
                logical_sector_size: 512,
                model: String::new(),
                vendor: String::new(),
                serial: String::new(),
                transport: String::new(),
                removable: true,
                read_only: false,
            };
            let cancel = CancellationToken::new();
            let target = Target {
                udisks: &udisks,
                disk: &disk.block,
                identity: &identity,
                cancel: &cancel,
            };
            let format = FormatSpec {
                scheme: PartitionScheme::Mbr,
                boot_mode: BootMode::Bios,
                filesystem,
                label: "FREEDOS".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: None,
            };
            let mut sink: EventSink = Box::new(|_| {});
            let mut report = Reporter {
                job_id: JobId::new(1),
                sink: &mut sink,
                step: 0,
                total: 9,
            };
            let span = partition_for_freedos(&target, &format, &mut report)
                .unwrap_or_else(|error| panic!("{filesystem:?}: {error}"));
            assert_eq!(span.offset, MIB);
            unmount_all(&udisks, &disk.block).expect("unmount");
            install_freedos_on(
                &disk_file,
                span.offset,
                span.size,
                &locale,
                &BiosBootOptions::default(),
                &mut report,
            )
            .unwrap_or_else(|error| panic!("{filesystem:?} FreeDOS: {error}"));
            drop_cached_pages(&disk_file).expect("drop cache");
            udisks.rescan(&disk.block).expect("rescan");

            let mut mbr = [0u8; 512];
            disk_file.read_exact_at(&mut mbr, 0).expect("read MBR");
            assert_eq!(&mbr[..MBR_RUFUS.len()], MBR_RUFUS);
            assert_eq!(mbr[0x1be], 0x80);
            assert_eq!(mbr[0x1c2], mbr_type);
            let mut boot = [0u8; 512];
            disk_file.read_exact_at(&mut boot, MIB).expect("read PBR");
            assert!(boot.windows(11).any(|name| name == b"KERNEL  SYS"));
            assert_eq!(&boot[0x1c..0x20], &2048u32.to_le_bytes());

            let data = (0..100)
                .find_map(|_| {
                    std::thread::sleep(Duration::from_millis(100));
                    udisks
                        .partitions(&disk.block)
                        .ok()?
                        .into_iter()
                        .find(|part| {
                            udisks
                                .partition_geometry(part)
                                .is_ok_and(|geometry| geometry.number == 1)
                                && udisks.mount_points(part).is_ok()
                        })
                })
                .expect("data partition after rescan");
            let mounted = Mounted::new(&udisks, &data, "ro")
                .unwrap_or_else(|error| panic!("{filesystem:?} mount: {error}"));
            for (file, bytes) in SYSTEM_FILES {
                assert_eq!(std::fs::read(mounted.path.join(file)).expect(file), bytes);
            }
            for (file, bytes) in LOCALE_FILES {
                let actual = std::fs::read(mounted.path.join("LOCALE").join(file))
                    .or_else(|_| {
                        std::fs::read(mounted.path.join("locale").join(file.to_lowercase()))
                    })
                    .expect(file);
                assert_eq!(actual, bytes, "{file}");
            }
            let read = |name: &str| {
                std::fs::read(mounted.path.join(name))
                    .or_else(|_| std::fs::read(mounted.path.join(name.to_lowercase())))
                    .expect(name)
            };
            assert_eq!(read("AUTOEXEC.BAT"), locale.autoexec_bat());
            assert_eq!(Some(read("CONFIG.SYS")), locale.config_sys());
            mounted.unmount().expect("unmount");
            drop(disk);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
