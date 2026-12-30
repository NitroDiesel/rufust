//! Disk operation engines.
//!
//! On Linux, the root helper binary is a thin CLI around [`execute`], and
//! [`execute_with_udisks`] runs the same operations as the desktop user
//! through the system udisks2 daemon. On Windows, [`execute`] runs in an
//! elevated worker that the desktop starts through UAC and drives over a
//! private named pipe ([`serve_pipe`]).

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rufust_core::plan::{FileSystem, PartitionScheme};
use rufust_core::progress::{
    Cancellability, CancellationToken, JobId, ProgressStage, ProgressUnit,
};
use rufust_helper_protocol::{
    encode_line, FormatSpec, HelperEvent, HelperOperation, HelperRequest, ProtocolError,
    TargetIdentity,
};
use rufust_platform::PlatformError;
use thiserror::Error;

#[cfg(target_os = "linux")]
use std::ffi::{CStr, CString};
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::{Read, Seek, SeekFrom};
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::{Child, Command, ExitStatus, Stdio};
#[cfg(target_os = "linux")]
use std::ptr;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use fs2::FileExt;
#[cfg(target_os = "linux")]
use rufust_core::plan::{VerificationLevel, WriteMode};
#[cfg(target_os = "linux")]
use rufust_helper_protocol::HelperResult;
#[cfg(target_os = "linux")]
use rufust_platform::{discover_devices, mount_belongs_to_identity, mount_records, DeviceIdentity};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};

pub const HELPER_VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(target_os = "linux")]
const DECODER_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

mod autorun;
mod engine;
#[cfg(any(windows, test))]
mod fat32;
mod linux_media;
pub use linux_media::bios_boot_unavailable;
#[cfg(target_os = "linux")]
mod source_snapshot;
mod syslinux;
#[cfg(target_os = "linux")]
mod udisks;
#[cfg(target_os = "linux")]
mod udisks_engine;
mod uefi_validation;
mod unattend;
#[cfg(target_os = "linux")]
mod virtual_disk;
#[cfg(windows)]
mod windows;
mod windows_media;
mod zip_image;

#[cfg(target_os = "linux")]
pub use udisks_engine::{execute_with_udisks, udisks_readiness, validate_udisks_request};
#[cfg(windows)]
pub use windows::{
    execute, inspect_virtual_disk_for_user, is_elevated, revalidate_target, serve_pipe,
    validate_request,
};

#[derive(Debug, Error)]
pub enum HelperError {
    #[error(transparent)]
    Protocol(#[from] ProtocolError),
    #[error(transparent)]
    Platform(#[from] PlatformError),
    #[error("target revalidation failed: {0}")]
    Revalidation(String),
    #[error("operation failed: {0}")]
    Operation(String),
    #[error("cancelled")]
    Cancelled,
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("tool missing: {0}")]
    MissingTool(String),
}

impl From<rufust_boot::BootError> for HelperError {
    fn from(error: rufust_boot::BootError) -> Self {
        match error {
            rufust_boot::BootError::Io(error) => Self::Io(error),
            other => Self::Operation(other.to_string()),
        }
    }
}

/// Inspect virtual capacity in an unprivileged desktop process.
///
/// This preview is advisory: a read-only descriptor does not prevent another
/// process from changing its inode. Execution must protect and inspect the
/// source again before preparing the target. The descriptor's offset may move.
#[cfg(target_os = "linux")]
pub fn inspect_virtual_disk_for_user(
    source: &File,
    kind: rufust_core::plan::ImageSourceKind,
    cancel: &CancellationToken,
) -> Result<u64, HelperError> {
    check_cancel(cancel)?;
    if !source.metadata()?.is_file() {
        return Err(HelperError::Operation(
            "virtual disk inspection requires a regular file".into(),
        ));
    }
    // SAFETY: F_GETFL reads the flags of the live borrowed descriptor.
    let flags = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_PATH != 0 {
        return Err(HelperError::Operation(
            "virtual disk inspection requires a readable, read-only descriptor".into(),
        ));
    }
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        return Err(HelperError::Operation(
            "desktop image inspection must run as a non-root user".into(),
        ));
    }
    let user = InvokingUser::from_uid(uid)?;
    virtual_disk::inspect(source, kind, &user, cancel, u64::MAX)
}

/// Fixed absolute paths for formatters. Never taken from the environment.
#[cfg(target_os = "linux")]
pub mod tools {
    pub const PARTED: &[&str] = &["/usr/sbin/parted", "/usr/bin/parted", "/sbin/parted"];
    pub const MKFS_FAT: &[&str] = &["/usr/sbin/mkfs.fat", "/usr/bin/mkfs.fat", "/sbin/mkfs.fat"];
    pub const MKFS_EXFAT: &[&str] = &[
        "/usr/sbin/mkfs.exfat",
        "/usr/bin/mkfs.exfat",
        "/sbin/mkfs.exfat",
    ];
    pub const MKFS_NTFS: &[&str] = &[
        "/usr/sbin/mkfs.ntfs",
        "/usr/bin/mkfs.ntfs",
        "/sbin/mkfs.ntfs",
    ];
    pub const MKE2FS: &[&str] = &["/usr/sbin/mke2fs", "/usr/bin/mke2fs", "/sbin/mke2fs"];
    pub const MKUDFFS: &[&str] = &["/usr/sbin/mkudffs", "/usr/bin/mkudffs", "/sbin/mkudffs"];
    pub const BLOCKDEV: &[&str] = &["/usr/sbin/blockdev", "/usr/bin/blockdev", "/sbin/blockdev"];
    pub const UDEVADM: &[&str] = &["/usr/bin/udevadm", "/usr/sbin/udevadm", "/sbin/udevadm"];
    pub const MOUNT: &[&str] = &["/usr/bin/mount", "/usr/sbin/mount", "/bin/mount"];
    pub const UMOUNT: &[&str] = &["/usr/bin/umount", "/usr/sbin/umount", "/bin/umount"];
    pub const BADBLOCKS: &[&str] = &[
        "/usr/sbin/badblocks",
        "/usr/bin/badblocks",
        "/sbin/badblocks",
    ];
    pub const GZIP: &[&str] = &["/usr/bin/gzip", "/bin/gzip"];
    pub const BZIP2: &[&str] = &["/usr/bin/bzip2", "/bin/bzip2"];
    pub const XZ: &[&str] = &["/usr/bin/xz", "/bin/xz"];
    pub const ZSTD: &[&str] = &["/usr/bin/zstd", "/bin/zstd"];
    pub const BSDTAR: &[&str] = &["/usr/bin/bsdtar", "/bin/bsdtar"];
}

#[cfg(target_os = "linux")]
fn find_tool(candidates: &'static [&'static str]) -> Result<&'static str, HelperError> {
    candidates
        .iter()
        .copied()
        .find(|path| Path::new(path).is_file())
        .ok_or_else(|| HelperError::MissingTool(candidates.join(" or ")))
}

#[cfg(target_os = "linux")]
#[derive(Clone, Debug)]
struct InvokingUser {
    uid: libc::uid_t,
    gid: libc::gid_t,
    username: CString,
}

#[cfg(target_os = "linux")]
impl InvokingUser {
    fn for_execution() -> Result<Self, HelperError> {
        let effective_uid = unsafe { libc::geteuid() };
        let uid = if effective_uid == 0 {
            let value = std::env::var("PKEXEC_UID").map_err(|_| {
                HelperError::Operation(
                    "root execution requires a valid PKEXEC_UID from pkexec".into(),
                )
            })?;
            parse_pkexec_uid(&value)?
        } else {
            effective_uid
        };
        Self::from_uid(uid)
    }

    fn from_uid(uid: libc::uid_t) -> Result<Self, HelperError> {
        let mut buffer_size = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
        if buffer_size < 1024 {
            buffer_size = 16 * 1024;
        }
        let mut buffer_size = usize::try_from(buffer_size)
            .unwrap_or(16 * 1024)
            .min(1024 * 1024);

        loop {
            let mut record = std::mem::MaybeUninit::<libc::passwd>::uninit();
            let mut result = ptr::null_mut();
            let mut buffer = vec![0u8; buffer_size];
            let status = unsafe {
                libc::getpwuid_r(
                    uid,
                    record.as_mut_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                    &mut result,
                )
            };
            if status == libc::ERANGE && buffer_size < 1024 * 1024 {
                buffer_size = (buffer_size * 2).min(1024 * 1024);
                continue;
            }
            if status != 0 {
                return Err(HelperError::Operation(format!(
                    "could not resolve invoking uid {uid}: {}",
                    io::Error::from_raw_os_error(status)
                )));
            }
            if result.is_null() {
                return Err(HelperError::Operation(format!(
                    "PKEXEC_UID {uid} does not identify a local user"
                )));
            }
            let record = unsafe { record.assume_init() };
            if record.pw_uid != uid || record.pw_name.is_null() {
                return Err(HelperError::Operation(
                    "invoking user account data was inconsistent".into(),
                ));
            }
            let username = unsafe { CStr::from_ptr(record.pw_name) }.to_owned();
            if username.as_bytes().is_empty() {
                return Err(HelperError::Operation(
                    "invoking user account has an empty name".into(),
                ));
            }
            return Ok(Self {
                uid,
                gid: record.pw_gid,
                username,
            });
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_pkexec_uid(value: &str) -> Result<libc::uid_t, HelperError> {
    value.parse::<libc::uid_t>().map_err(|_| {
        HelperError::Operation("PKEXEC_UID must be an unsigned numeric user id".into())
    })
}

#[cfg(target_os = "linux")]
fn supplementary_groups() -> Result<Vec<libc::gid_t>, HelperError> {
    let count = unsafe { libc::getgroups(0, ptr::null_mut()) };
    if count < 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut groups = vec![0; count as usize];
    if count > 0 {
        let read = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if read != count {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(groups)
}

#[cfg(target_os = "linux")]
fn set_supplementary_groups(groups: &[libc::gid_t]) -> io::Result<()> {
    let pointer = if groups.is_empty() {
        ptr::null()
    } else {
        groups.as_ptr()
    };
    if unsafe { libc::setgroups(groups.len(), pointer) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_effective_uid(uid: libc::uid_t) -> io::Result<()> {
    if unsafe { libc::seteuid(uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn set_effective_gid(gid: libc::gid_t) -> io::Result<()> {
    if unsafe { libc::setegid(gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn restore_root_credentials(
    original_gid: libc::gid_t,
    original_groups: &[libc::gid_t],
) -> Result<(), HelperError> {
    set_effective_uid(0)?;
    set_effective_gid(original_gid)?;
    set_supplementary_groups(original_groups)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_source_as_user(path: &Path, user: &InvokingUser) -> Result<File, HelperError> {
    let open = || {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(path)
    };

    let effective_uid = unsafe { libc::geteuid() };
    if effective_uid != 0 || user.uid == 0 {
        return Ok(open()?);
    }

    // The helper binary is single-threaded. Temporarily adopting the caller's
    // effective credentials makes every pathname component and the final open
    // obey exactly the caller's DAC permissions, including supplementary groups.
    let original_gid = unsafe { libc::getegid() };
    let original_groups = supplementary_groups()?;
    if unsafe { libc::initgroups(user.username.as_ptr(), user.gid) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if let Err(error) = set_effective_gid(user.gid) {
        set_supplementary_groups(&original_groups)?;
        return Err(error.into());
    }
    if let Err(error) = set_effective_uid(user.uid) {
        set_effective_gid(original_gid)?;
        set_supplementary_groups(&original_groups)?;
        return Err(error.into());
    }

    let opened = open();
    restore_root_credentials(original_gid, &original_groups)?;
    Ok(opened?)
}

#[cfg(target_os = "linux")]
fn bind_source(
    source: &rufust_helper_protocol::SourceSpec,
    user: &InvokingUser,
) -> Result<File, HelperError> {
    let file = open_source_as_user(&source.path, user)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(HelperError::Operation(
            "source is not a regular file".into(),
        ));
    }
    if metadata.len() != source.size_bytes {
        return Err(HelperError::Operation(
            "source image size changed since selection".into(),
        ));
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn source_is_on_target(source: &File, target: &DeviceIdentity) -> Result<bool, HelperError> {
    let source_device = source.metadata()?.dev();
    let source_sysfs = PathBuf::from(format!(
        "/sys/dev/block/{}:{}",
        libc::major(source_device),
        libc::minor(source_device)
    ));
    match std::fs::canonicalize(source_sysfs) {
        Ok(path) => Ok(path.starts_with(&target.sysfs_path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "linux")]
pub fn tool_for_filesystem(fs: FileSystem) -> Result<&'static str, HelperError> {
    let candidates = match fs {
        FileSystem::Fat | FileSystem::Fat32 => tools::MKFS_FAT,
        FileSystem::ExFat => tools::MKFS_EXFAT,
        FileSystem::Ntfs => tools::MKFS_NTFS,
        FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 => tools::MKE2FS,
        FileSystem::Udf => tools::MKUDFFS,
        FileSystem::Refs => {
            return Err(HelperError::Operation(
                "ReFS creation is not available on Linux".into(),
            ));
        }
    };
    find_tool(candidates)
}

/// Re-resolve the target and compare fingerprints strictly.
#[cfg(target_os = "linux")]
pub fn revalidate_target(expected: &TargetIdentity) -> Result<DeviceIdentity, HelperError> {
    let devices = discover_devices(true)?;
    let observed = devices
        .into_iter()
        .find(|device| device.node == expected.node)
        .ok_or_else(|| {
            HelperError::Revalidation(format!(
                "device {} no longer present",
                expected.node.display()
            ))
        })?;

    validate_observed_identity(expected, &observed)?;
    if observed.read_only {
        return Err(HelperError::Revalidation("device is read-only".into()));
    }
    let metadata = std::fs::metadata(&observed.node)?;
    if !metadata.file_type().is_block_device() {
        return Err(HelperError::Revalidation(
            "target is not a block device".into(),
        ));
    }

    let mounts = mount_records()?;
    let block = observed.to_block_device(&mounts);
    engine::refuse_blocking_risks(&block)?;
    if sysfs_has_holders(&observed)? {
        return Err(HelperError::Revalidation(
            "target or a partition has active device-mapper/RAID holders".into(),
        ));
    }
    Ok(observed)
}

#[cfg(target_os = "linux")]
fn validate_observed_identity(
    expected: &TargetIdentity,
    observed: &DeviceIdentity,
) -> Result<(), HelperError> {
    if observed.major != expected.fingerprint.number.major
        || observed.minor != expected.fingerprint.number.minor
    {
        return Err(HelperError::Revalidation(
            "device major:minor mismatch".into(),
        ));
    }
    if observed.sysfs_path != expected.fingerprint.canonical_sysfs_path {
        return Err(HelperError::Revalidation(
            "canonical sysfs path mismatch".into(),
        ));
    }
    if observed.size_bytes != expected.fingerprint.size_bytes {
        return Err(HelperError::Revalidation("device size changed".into()));
    }
    if observed.logical_sector_size != expected.fingerprint.logical_block_size {
        return Err(HelperError::Revalidation(
            "logical sector size changed".into(),
        ));
    }

    let fingerprint_serial = expected.fingerprint.serial.as_deref().unwrap_or_default();
    if expected.serial != fingerprint_serial {
        return Err(HelperError::Revalidation(
            "request contains inconsistent serial identity".into(),
        ));
    }
    if observed.serial != fingerprint_serial {
        return Err(HelperError::Revalidation("device serial mismatch".into()));
    }
    if observed.model != expected.model {
        return Err(HelperError::Revalidation("device model mismatch".into()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn sysfs_has_holders(device: &DeviceIdentity) -> Result<bool, HelperError> {
    let class_path = Path::new("/sys/class/block").join(&device.kernel_name);
    let mut nodes = vec![class_path.clone()];
    for entry in std::fs::read_dir(&class_path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&device.kernel_name) {
            nodes.push(entry.path());
        }
    }
    for node in nodes {
        let holders = node.join("holders");
        let mut entries = std::fs::read_dir(holders)?;
        if entries.next().transpose()?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Validate a request without performing destructive I/O.
#[cfg(target_os = "linux")]
pub fn validate_request(request: &HelperRequest) -> Result<(), HelperError> {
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
            if *write_mode != WriteMode::DdImage || windows_customization.is_some() {
                return Err(HelperError::Operation(
                    "only raw/ISOHybrid disk-image writing is enabled in this release".into(),
                ));
            }
            if virtual_disk::is_virtual(source.kind) {
                virtual_disk::require_tools()?;
            } else if !matches!(
                source.kind,
                rufust_core::plan::ImageSourceKind::Raw
                    | rufust_core::plan::ImageSourceKind::IsoHybrid
                    | rufust_core::plan::ImageSourceKind::CompressedRaw
            ) {
                return Err(HelperError::Operation(
                    "source kind cannot be safely raw-written".into(),
                ));
            }
            if install_bootloader.is_some() || format.persistence_bytes != 0 {
                return Err(HelperError::Operation(
                    "bootloader and persistence operations are not enabled".into(),
                ));
            }
            if !source.path.is_absolute() {
                return Err(HelperError::Protocol(ProtocolError::InvalidRequest(
                    "source must be absolute".into(),
                )));
            }
            if source.kind == rufust_core::plan::ImageSourceKind::CompressedRaw {
                decompressor_for(&source.path)?;
            }
            if virtual_disk::is_virtual(source.kind) {
                virtual_disk::require_tools()?;
            }
        }
        HelperOperation::FormatMedia { format, .. } => {
            tool_for_filesystem(format.filesystem)?;
            if format.extended_label.is_some() {
                find_tool(tools::MOUNT)?;
                find_tool(tools::UMOUNT)?;
            }
        }
        HelperOperation::CaptureImage { kind, .. } => {
            if *kind == rufust_core::plan::ImageSourceKind::Ffu {
                return Err(HelperError::Operation(
                    "FFU capture is not available on Linux".into(),
                ));
            }
            return Err(HelperError::Operation(
                "image capture is disabled until output file descriptors can be passed safely"
                    .into(),
            ));
        }
    }
    Ok(())
}

pub struct ExecutionOptions {
    /// When true, only validate and emit progress stages — no raw writes.
    pub dry_run: bool,
    pub cancel: CancellationToken,
}

impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            cancel: CancellationToken::new(),
        }
    }
}

pub type EventSink = Box<dyn FnMut(HelperEvent) + Send>;

fn emit(sink: &mut EventSink, event: HelperEvent) {
    sink(event);
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), HelperError> {
    if cancel.is_requested() {
        Err(HelperError::Cancelled)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
struct ManagedChild {
    child: Child,
    process_group: libc::pid_t,
    reaped: bool,
}

#[cfg(target_os = "linux")]
impl ManagedChild {
    fn spawn(command: &mut Command, context: &str) -> Result<Self, HelperError> {
        // SAFETY: only async-signal-safe syscalls run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() == 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "helper exited before child setup completed",
                    ));
                }
                Ok(())
            });
        }
        let child = command
            .spawn()
            .map_err(|error| HelperError::Operation(format!("{context}: {error}")))?;
        let process_group = libc::pid_t::try_from(child.id())
            .map_err(|_| HelperError::Operation(format!("{context}: invalid child pid")))?;
        Ok(Self {
            child,
            process_group,
            reaped: false,
        })
    }

    fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>, HelperError> {
        if !self.reaped {
            if !self.exit_observed()? {
                return Ok(None);
            }
            // The unreaped leader reserves the PGID until the last signal.
            self.signal_group(libc::SIGKILL)?;
        }
        let status = self
            .child
            .try_wait()
            .map_err(|error| self.wait_error(error))?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    fn exit_observed(&mut self) -> Result<bool, HelperError> {
        // SAFETY: waitid initializes this zeroed record without reaping our child.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id(),
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(self.wait_error(error));
        }
        Ok(unsafe { info.si_pid() } != 0)
    }

    fn wait_error(&mut self, error: io::Error) -> HelperError {
        if error.raw_os_error() == Some(libc::ECHILD) {
            self.reaped = true;
        }
        error.into()
    }

    fn signal_group(&self, signal: libc::c_int) -> io::Result<()> {
        if unsafe { libc::kill(-self.process_group, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error)
        }
    }

    #[cfg(test)]
    fn group_exists(&self) -> io::Result<bool> {
        if unsafe { libc::kill(-self.process_group, 0) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ESRCH) => Ok(false),
            Some(libc::EPERM) => Ok(true),
            _ => Err(error),
        }
    }

    fn terminate_and_reap(&mut self) -> Result<(), HelperError> {
        if self.reaped {
            return Ok(());
        }
        self.signal_group(libc::SIGTERM)?;
        let deadline = Instant::now() + Duration::from_millis(750);
        while Instant::now() < deadline {
            if self.exit_observed()? {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.signal_group(libc::SIGKILL)?;
        let _ = self.child.wait().map_err(|error| self.wait_error(error))?;
        self.reaped = true;
        Ok(())
    }

    fn wait_with_cancellation(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<ExitStatus, HelperError> {
        self.wait_with_deadline(cancel, None)
    }

    fn wait_with_deadline(
        &mut self,
        cancel: &CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<ExitStatus, HelperError> {
        loop {
            if cancel.is_requested() {
                self.terminate_and_reap()?;
                return Err(HelperError::Cancelled);
            }
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(HelperError::Operation(
                    "decoder did not exit before its deadline".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ManagedChild {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.signal_group(libc::SIGKILL);
            let _ = self.child.wait();
            self.reaped = true;
        }
    }
}

#[cfg(target_os = "linux")]
fn run_command(
    command: &mut Command,
    cancel: &CancellationToken,
    context: &str,
) -> Result<ExitStatus, HelperError> {
    let mut child = ManagedChild::spawn(command, context)?;
    child.wait_with_cancellation(cancel)
}

fn progress(
    job_id: JobId,
    stage: ProgressStage,
    completed: u64,
    total: Option<u64>,
    detail: impl Into<Option<String>>,
) -> HelperEvent {
    HelperEvent::Progress {
        job_id,
        stage,
        unit: if total.is_some() {
            ProgressUnit::Steps
        } else {
            ProgressUnit::Indeterminate
        },
        completed,
        total,
        bytes_per_second: None,
        detail: detail.into(),
        cancellability: Cancellability::AtStageBoundary,
    }
}

/// Execute (or dry-run) a validated helper request.
#[cfg(target_os = "linux")]
pub fn execute(
    mut request: HelperRequest,
    options: ExecutionOptions,
    mut sink: EventSink,
) -> Result<HelperResult, HelperError> {
    validate_request(&request)?;
    let invoking_user = if options.dry_run {
        let effective_uid = unsafe { libc::geteuid() };
        if effective_uid == 0 {
            None
        } else {
            Some(InvokingUser::from_uid(effective_uid)?)
        }
    } else {
        Some(InvokingUser::for_execution()?)
    };
    let source_file = match (&request.operation, invoking_user.as_ref()) {
        (HelperOperation::WriteMedia { source, .. }, Some(user)) => {
            let file = bind_source(source, user)?;
            zip_image::check_source(&file, source, request.target.fingerprint.size_bytes)?;
            Some(file)
        }
        _ => None,
    };
    let mut virtual_snapshot = None;
    if !options.dry_run {
        if let HelperOperation::WriteMedia { source, .. } = &mut request.operation {
            if virtual_disk::is_virtual(source.kind) {
                let original = source_file.as_ref().ok_or_else(|| {
                    HelperError::Operation("bound source descriptor missing".into())
                })?;
                let snapshot = source_snapshot::create(original, &options.cancel)?;
                let user = invoking_user
                    .as_ref()
                    .ok_or_else(|| HelperError::Operation("invoking user missing".into()))?;
                let size = virtual_disk::inspect(
                    &snapshot,
                    source.kind,
                    user,
                    &options.cancel,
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
                virtual_snapshot = Some(snapshot);
            }
        }
    }
    emit(
        &mut sink,
        HelperEvent::Accepted {
            job_id: request.job_id,
        },
    );

    let stages_total = 7u64;
    let mut step = 0u64;

    emit(
        &mut sink,
        progress(
            request.job_id,
            ProgressStage::Authorizing,
            step,
            Some(stages_total),
            Some("request accepted".into()),
        ),
    );
    step += 1;
    check_cancel(&options.cancel)?;

    emit(
        &mut sink,
        progress(
            request.job_id,
            ProgressStage::Preparing,
            step,
            Some(stages_total),
            Some("revalidating target".into()),
        ),
    );
    step += 1;

    let observed = if options.dry_run {
        emit(
            &mut sink,
            HelperEvent::Log {
                job_id: request.job_id,
                line: format!(
                    "dry-run: skip revalidation of {}",
                    request.target.node.display()
                ),
            },
        );
        None
    } else {
        let identity = revalidate_target(&request.target)?;
        if let HelperOperation::WriteMedia { source, .. } = &request.operation {
            let source_file = source_file.as_ref().ok_or_else(|| {
                HelperError::Revalidation("bound source descriptor was unavailable".into())
            })?;
            if source_is_on_target(source_file, &identity)? {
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
        Some(identity)
    };
    check_cancel(&options.cancel)?;

    emit(
        &mut sink,
        progress(
            request.job_id,
            ProgressStage::Unmounting,
            step,
            Some(stages_total),
            Some("unmount target".into()),
        ),
    );
    step += 1;
    if let Some(identity) = observed.as_ref() {
        unmount_target(identity, &options.cancel)?;
    }
    check_cancel(&options.cancel)?;

    // Unmounting changes kernel state and creates a race
    // window. Resolve the complete identity again immediately before opening
    // the destructive target.
    let observed = if options.dry_run {
        None
    } else {
        Some(revalidate_target(&request.target)?)
    };
    let target_node = observed
        .as_ref()
        .map(|identity| identity.node.as_path())
        .unwrap_or(request.target.node.as_path());

    let exclusive = if options.dry_run {
        None
    } else {
        // DD can keep a kernel-exclusive claim through read-back. Formatters
        // must open child partitions themselves, so coordinate those via flock.
        let claim = if matches!(request.operation, HelperOperation::WriteMedia { .. }) {
            libc::O_EXCL
        } else {
            0
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | claim)
            .open(target_node)?;
        let opened = file.metadata()?;
        let observed = observed.as_ref().ok_or_else(|| {
            HelperError::Revalidation("post-unmount target identity was unavailable".into())
        })?;
        let opened_major = libc::major(opened.rdev());
        let opened_minor = libc::minor(opened.rdev());
        if !opened.file_type().is_block_device()
            || opened_major != observed.major
            || opened_minor != observed.minor
            || opened_major != request.target.fingerprint.number.major
            || opened_minor != request.target.fingerprint.number.minor
        {
            return Err(HelperError::Revalidation(
                "opened target does not match the authorized block device".into(),
            ));
        }
        file.try_lock_exclusive().map_err(|error| {
            HelperError::Operation(format!("target is busy or could not be locked: {error}"))
        })?;
        Some(file)
    };

    match &request.operation {
        HelperOperation::WriteMedia {
            write_mode,
            source,
            format: _,
            verification,
            bad_blocks,
            ..
        } => {
            if let (Some(passes), Some(file)) = (bad_blocks, exclusive.as_ref()) {
                // badblocks(8) would need a second exclusive open. Use the
                // same descriptor-based tester as the udisks2 engine instead.
                udisks_engine::test_bad_blocks(
                    *passes,
                    file,
                    request.target.fingerprint.size_bytes,
                    &options.cancel,
                    &mut engine::Reporter {
                        job_id: request.job_id,
                        sink: &mut sink,
                        step,
                        total: stages_total,
                    },
                )?;
            }
            step += 1;
            check_cancel(&options.cancel)?;

            emit(
                &mut sink,
                progress(
                    request.job_id,
                    match write_mode {
                        WriteMode::IsoFileCopy => ProgressStage::ExtractingFiles,
                        _ => ProgressStage::WritingImage,
                    },
                    step,
                    Some(stages_total),
                    Some(format!("write mode {write_mode:?}")),
                ),
            );
            step += 1;
            let receipt = if !options.dry_run {
                let target = exclusive.as_ref().ok_or_else(|| {
                    HelperError::Operation("exclusive target handle was not available".into())
                })?;
                let source_file = virtual_snapshot
                    .as_ref()
                    .or(source_file.as_ref())
                    .ok_or_else(|| {
                        HelperError::Operation("bound source descriptor was not available".into())
                    })?;
                Some(write_image(
                    target,
                    WriteSource {
                        file: source_file,
                        spec: source,
                        invoking_user: invoking_user.as_ref(),
                    },
                    *write_mode,
                    &options.cancel,
                    request.target.fingerprint.size_bytes,
                    request.job_id,
                    &mut sink,
                )?)
            } else {
                emit(
                    &mut sink,
                    HelperEvent::Log {
                        job_id: request.job_id,
                        line: format!(
                            "dry-run: would write {} -> {}",
                            source.path.display(),
                            target_node.display()
                        ),
                    },
                );
                None
            };
            check_cancel(&options.cancel)?;

            emit(
                &mut sink,
                progress(
                    request.job_id,
                    ProgressStage::Syncing,
                    step,
                    Some(stages_total),
                    Some("flush".into()),
                ),
            );
            step += 1;
            if let Some(file) = exclusive.as_ref() {
                flush_and_reread(file, &options.cancel)?;
            }

            if *verification != VerificationLevel::None {
                emit(
                    &mut sink,
                    progress(
                        request.job_id,
                        ProgressStage::Verifying,
                        step,
                        Some(stages_total),
                        Some(format!("{verification:?}")),
                    ),
                );
                if !options.dry_run && *verification == VerificationLevel::FullReadback {
                    let receipt = receipt.as_ref().ok_or_else(|| {
                        HelperError::Operation("write receipt was not available".into())
                    })?;
                    udisks_engine::verify_file_hash(
                        exclusive.as_ref().ok_or_else(|| {
                            HelperError::Operation("exclusive target handle missing".into())
                        })?,
                        receipt.bytes_written,
                        &receipt.sha256,
                        &options.cancel,
                    )?;
                }
            }
        }
        HelperOperation::FormatMedia {
            format,
            bad_blocks,
            freedos,
        } => {
            let locale = freedos
                .as_ref()
                .map(|options| options.locale())
                .transpose()?;
            if locale.is_some() {
                if let Some(identity) = observed.as_ref() {
                    engine::require_dos_sectors(identity.logical_sector_size)?;
                }
            }
            if let Some(passes) = bad_blocks.filter(|_| !options.dry_run) {
                run_badblocks(target_node, passes, &options.cancel, &mut |pass| {
                    emit_badblocks_pass(&mut sink, request.job_id, step, stages_total, pass)
                })?;
            }
            let mut format_context = PartitionFormatContext {
                job_id: request.job_id,
                dry_run: options.dry_run,
                sink: &mut sink,
                step: &mut step,
                stages_total,
                cancel: &options.cancel,
                disk_size: observed.as_ref().map_or(0, |identity| identity.size_bytes),
                sector_size: observed
                    .as_ref()
                    .map_or(512, |identity| identity.logical_sector_size),
            };
            run_partition_format(target_node, format, &mut format_context)?;
            if let Some(locale) = &locale {
                emit(
                    &mut sink,
                    progress(
                        request.job_id,
                        ProgressStage::InstallingBootloader,
                        step,
                        Some(stages_total),
                        Some("Installing FreeDOS".into()),
                    ),
                );
                if !options.dry_run {
                    let target = exclusive.as_ref().ok_or_else(|| {
                        HelperError::Operation("exclusive target handle was not available".into())
                    })?;
                    let job_id = request.job_id;
                    install_freedos_raw(target, locale, &format.bios, &mut |line| {
                        emit(&mut sink, HelperEvent::Log { job_id, line });
                    })?;
                    reread_partition_table(target_node, &options.cancel)?;
                }
            }
            emit(
                &mut sink,
                progress(
                    request.job_id,
                    ProgressStage::Syncing,
                    step,
                    Some(stages_total),
                    Some("flush".into()),
                ),
            );
            if !options.dry_run {
                flush_device(target_node, &options.cancel)?;
            }
        }
        HelperOperation::CaptureImage { .. } => unreachable!("capture is rejected by validation"),
    }

    emit(
        &mut sink,
        progress(
            request.job_id,
            ProgressStage::Finalizing,
            stages_total,
            Some(stages_total),
            Some("complete".into()),
        ),
    );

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

#[cfg(target_os = "linux")]
struct PartitionFormatContext<'a> {
    job_id: JobId,
    dry_run: bool,
    sink: &'a mut EventSink,
    step: &'a mut u64,
    stages_total: u64,
    cancel: &'a CancellationToken,
    /// The target's size and logical sector size, for the old-BIOS layout.
    disk_size: u64,
    sector_size: u32,
}

#[cfg(target_os = "linux")]
fn run_partition_format(
    target_node: &Path,
    format: &FormatSpec,
    context: &mut PartitionFormatContext<'_>,
) -> Result<(), HelperError> {
    emit(
        context.sink,
        progress(
            context.job_id,
            ProgressStage::Wiping,
            *context.step,
            Some(context.stages_total),
            Some("wipe leading sectors".into()),
        ),
    );
    *context.step += 1;
    if !context.dry_run {
        wipe_leading(target_node, context.cancel)?;
    }

    emit(
        context.sink,
        progress(
            context.job_id,
            ProgressStage::Partitioning,
            *context.step,
            Some(context.stages_total),
            Some(format!("{:?}", format.scheme)),
        ),
    );
    *context.step += 1;
    if !context.dry_run {
        if format.bios.old_bios_fixes {
            create_old_bios_partitions(target_node, format, context)?;
        } else {
            create_partition_table(target_node, format.scheme, context.cancel)?;
        }
    }

    emit(
        context.sink,
        progress(
            context.job_id,
            ProgressStage::Formatting,
            *context.step,
            Some(context.stages_total),
            Some(format.filesystem.as_str().into()),
        ),
    );
    *context.step += 1;
    if !context.dry_run {
        let part = if format.scheme == PartitionScheme::SuperFloppy {
            target_node.to_owned()
        } else {
            wait_for_first_partition(target_node, context.cancel)?
        };
        format_partition(&part, format, context.cancel)?;
        if let Some(label) = &format.extended_label {
            let (job_id, sink) = (context.job_id, &mut *context.sink);
            add_label_files(
                &part,
                format.filesystem,
                label,
                context.cancel,
                &mut |line| emit(sink, HelperEvent::Log { job_id, line }),
            )?;
        }
    }
    Ok(())
}

/// Kernel and FUSE file system types to try, in order, to mount a volume we
/// formatted. Only the ones that carry an `autorun.inf` for Windows.
#[cfg(target_os = "linux")]
fn mount_types(filesystem: FileSystem) -> &'static [&'static str] {
    match filesystem {
        FileSystem::Fat | FileSystem::Fat32 => &["vfat"],
        FileSystem::ExFat => &["exfat"],
        FileSystem::Ntfs => &["ntfs-3g", "ntfs3"],
        FileSystem::Udf => &["udf"],
        FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 | FileSystem::Refs => &[],
    }
}

/// The fallback path's counterpart of the udisks2 engine's mount: root
/// mounts the volume it just formatted at a private directory, adds the
/// extended label files, and unmounts it. Nothing is mounted for longer than
/// that, with `nosuid,nodev,noexec`, and a volume that will not mount or take
/// the files is only logged, as upstream does. A volume that will not
/// unmount is an error.
#[cfg(target_os = "linux")]
fn add_label_files(
    part: &Path,
    filesystem: FileSystem,
    label: &str,
    cancel: &CancellationToken,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    let mount = find_tool(tools::MOUNT)?;
    let umount = find_tool(tools::UMOUNT)?;
    // /run is root's: a fresh directory there cannot be a planted link.
    let directory = PathBuf::from(format!("/run/rufust-helper-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let mounted = mount_types(filesystem).iter().find_map(|kind| {
        let mut command = Command::new(mount);
        command
            .args(["-t", kind, "-o", "nosuid,nodev,noexec"])
            .arg(part)
            .arg(&directory)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
        match run_command(&mut command, cancel, "mount") {
            Ok(status) if status.success() => Some(Ok(())),
            Err(HelperError::Cancelled) => Some(Err(HelperError::Cancelled)),
            _ => None,
        }
    });
    let result = match mounted {
        Some(Ok(())) => {
            let written =
                windows_media::add_autorun_files(&directory, label, &mut Vec::new(), log).map(drop);
            let synced = File::open(&directory).and_then(|root| {
                // SAFETY: syncfs only reads the live descriptor of `root`.
                match unsafe { libc::syncfs(root.as_raw_fd()) } {
                    0 => Ok(()),
                    _ => Err(io::Error::last_os_error()),
                }
            });
            let mut command = Command::new(umount);
            command.arg(&directory).env_clear();
            let unmounted = run_command(&mut command, cancel, "unmount").and_then(|status| {
                status.success().then_some(()).ok_or_else(|| {
                    HelperError::Operation(format!("could not unmount {}", directory.display()))
                })
            });
            if let Err(error) = written {
                log(format!(
                    "Could not create the extended label files: {error}. Security software can \
                     block autorun.inf."
                ));
            }
            synced.map_err(HelperError::from).and(unmounted)
        }
        Some(Err(error)) => Err(error),
        None => {
            log(format!(
                "Could not mount the new {} volume for the extended label files.",
                filesystem.as_str()
            ));
            Ok(())
        }
    };
    let _ = std::fs::remove_dir(&directory);
    result
}

#[cfg(target_os = "linux")]
fn unmount_target(
    identity: &DeviceIdentity,
    cancel: &CancellationToken,
) -> Result<(), HelperError> {
    let mut mounted = mount_records()?
        .into_iter()
        .filter(|mount| mount_belongs_to_identity(mount, identity))
        .collect::<Vec<_>>();
    if mounted.iter().any(|m| m.filesystem == "swap") {
        return Err(HelperError::Revalidation(
            "target contains active swap".into(),
        ));
    }
    mounted.sort_by_key(|mount| std::cmp::Reverse(mount.mount_point.as_os_str().len()));
    if !mounted.is_empty() {
        let umount = find_tool(tools::UMOUNT)?;
        for mount in mounted {
            let mut command = Command::new(umount);
            command.arg(&mount.mount_point).env_clear();
            let status = run_command(&mut command, cancel, "unmount")?;
            if !status.success() {
                return Err(HelperError::Operation(format!(
                    "could not unmount {}",
                    mount.mount_point.display()
                )));
            }
        }
    }

    if mount_records()?
        .iter()
        .any(|mount| mount_belongs_to_identity(mount, identity))
    {
        return Err(HelperError::Operation(
            "target still has mounted filesystems".into(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn wipe_leading(node: &Path, cancel: &CancellationToken) -> Result<(), HelperError> {
    let mut file = std::fs::OpenOptions::new().write(true).open(node)?;
    let zeros = vec![0u8; 1024 * 1024];
    for _ in 0..8 {
        if cancel.is_requested() {
            file.sync_all()?;
            return Err(HelperError::Cancelled);
        }
        file.write_all(&zeros)?;
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn create_partition_table(
    node: &Path,
    scheme: PartitionScheme,
    cancel: &CancellationToken,
) -> Result<(), HelperError> {
    let label = match scheme {
        PartitionScheme::Mbr => "dos",
        PartitionScheme::Gpt => "gpt",
        PartitionScheme::SuperFloppy => {
            // No partition table — whole device is the filesystem.
            return Ok(());
        }
    };
    let parted = find_tool(tools::PARTED)?;
    let mut command = Command::new(parted);
    command
        .args(["-s"])
        .arg(node)
        .args(["mklabel", label])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin");
    let status = run_command(&mut command, cancel, "parted")?;
    if !status.success() {
        return Err(HelperError::Operation("parted mklabel failed".into()));
    }
    if scheme != PartitionScheme::SuperFloppy {
        let mut command = Command::new(parted);
        command
            .args(["-s"])
            .arg(node)
            .args(["mkpart", "primary", "0%", "100%"])
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin");
        let status = run_command(&mut command, cancel, "parted mkpart")?;
        if !status.success() {
            return Err(HelperError::Operation("parted mkpart failed".into()));
        }
    }
    reread_partition_table(node, cancel)?;
    Ok(())
}

/// The partitions of "Add fixes for old BIOSes" on FreeDOS media (the only
/// media this path makes that upstream enables them for): parted aligns what
/// it creates to its optimal grain, which would undo them, so after an empty
/// label the MBR table is written to sector 0 directly and the kernel is
/// asked to reread it.
#[cfg(target_os = "linux")]
fn create_old_bios_partitions(
    node: &Path,
    format: &FormatSpec,
    context: &mut PartitionFormatContext<'_>,
) -> Result<(), HelperError> {
    use rufust_boot::bios::{Geometry, DEFAULT_SECTORS_PER_TRACK};
    let parted = find_tool(tools::PARTED)?;
    let mut command = Command::new(parted);
    command
        .args(["-s"])
        .arg(node)
        .args(["mklabel", "msdos"])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin");
    if !run_command(&mut command, context.cancel, "parted")?.success() {
        return Err(HelperError::Operation("parted mklabel failed".into()));
    }
    let (job_id, sink) = (context.job_id, &mut *context.sink);
    let layout = engine::plan_freedos_layout(
        format,
        context.disk_size,
        Geometry::new(context.sector_size, DEFAULT_SECTORS_PER_TRACK),
        &mut |line| emit(sink, HelperEvent::Log { job_id, line }),
    )?;
    let device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)?;
    udisks_engine::write_old_bios_table(&device, &layout, format.filesystem, context.sector_size)?;
    drop(device);
    reread_partition_table(node, context.cancel)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn first_partition_node(disk: &Path) -> PathBuf {
    let name = disk.to_string_lossy();
    if name.chars().last().is_some_and(|c| c.is_ascii_digit()) {
        PathBuf::from(format!("{name}p1"))
    } else {
        PathBuf::from(format!("{name}1"))
    }
}

#[cfg(target_os = "linux")]
fn wait_for_first_partition(
    disk: &Path,
    cancel: &CancellationToken,
) -> Result<PathBuf, HelperError> {
    reread_partition_table(disk, cancel)?;
    if let Ok(udevadm) = find_tool(tools::UDEVADM) {
        let mut command = Command::new(udevadm);
        command.args(["settle", "--timeout=10"]).env_clear();
        let _ = run_command(&mut command, cancel, "udevadm settle")?;
    }
    let partition = first_partition_node(disk);
    for _ in 0..100 {
        check_cancel(cancel)?;
        if partition.exists() {
            return Ok(partition);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(HelperError::Operation(format!(
        "partition {} did not appear",
        partition.display()
    )))
}

/// FreeDOS on the partition parted and mkfs.fat just made, through the
/// locked whole-disk descriptor: boot record, files, the MBR (Rufus unless it
/// is disabled), read-back.
#[cfg(target_os = "linux")]
fn install_freedos_raw(
    target: &File,
    locale: &rufust_boot::dos_locale::DosLocale,
    bios_options: &rufust_core::plan::BiosBootOptions,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    use std::os::unix::fs::FileExt as _;
    // mkfs wrote through the partition node; drop this node's stale pages.
    target.sync_all()?;
    drop_page_cache(target)?;
    let mut sector = [0u8; 512];
    target.read_exact_at(&mut sector, 0)?;
    let (start, length) = rufust_boot::freedos::first_partition(&sector)
        .ok_or_else(|| HelperError::Operation("the new partition table has no partition".into()))?;
    let base = u64::from(start) * 512;
    let size = u64::from(length) * 512;
    let mut read = |offset: u64, buffer: &mut [u8]| target.read_exact_at(buffer, base + offset);
    let mut write = |offset: u64, bytes: &[u8]| target.write_all_at(bytes, base + offset);
    let mut volume = engine::VolumeAt {
        size,
        read: &mut read,
        write: &mut write,
    };
    let kind = engine::install_freedos(&mut volume, start, locale, log)?;
    let mbr = engine::patch_freedos_mbr(&mut sector, kind, bios_options)?;
    target.write_all_at(&sector, 0)?;
    log(format!("Using the {mbr}"));
    target.sync_all()?;
    drop_page_cache(target)?;
    let mut read = |offset: u64, buffer: &mut [u8]| target.read_exact_at(buffer, base + offset);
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

/// Drop clean cached pages so the next reads come from the device.
#[cfg(target_os = "linux")]
fn drop_page_cache(file: &File) -> Result<(), HelperError> {
    let status = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status).into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn reread_partition_table(node: &Path, cancel: &CancellationToken) -> Result<(), HelperError> {
    let blockdev = find_tool(tools::BLOCKDEV)?;
    let mut command = Command::new(blockdev);
    command.arg("--rereadpt").arg(node).env_clear();
    let status = run_command(&mut command, cancel, "partition reread")?;
    if !status.success() {
        return Err(HelperError::Operation(
            "kernel rejected the new partition table".into(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn format_partition(
    part: &Path,
    format: &FormatSpec,
    cancel: &CancellationToken,
) -> Result<(), HelperError> {
    let tool = tool_for_filesystem(format.filesystem)?;
    let mut cmd = Command::new(tool);
    cmd.env_clear().env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    match format.filesystem {
        FileSystem::Fat => {
            cmd.args(["-F", "16", "-n", &format.label]);
            if let Some(cluster) = format.cluster_size {
                cmd.args(["-s", &(cluster / 512).max(1).to_string()]);
            }
        }
        FileSystem::Fat32 => {
            cmd.args(["-F", "32", "-n", &format.label]);
            if let Some(cluster) = format.cluster_size {
                cmd.args(["-s", &(cluster / 512).max(1).to_string()]);
            }
        }
        FileSystem::ExFat => {
            cmd.args(["-n", &format.label]);
            if let Some(cluster) = format.cluster_size {
                cmd.args(["-c", &cluster.to_string()]);
            }
        }
        FileSystem::Ntfs => {
            if format.quick_format {
                cmd.arg("-f");
            }
            cmd.args(["-L", &format.label]);
            if let Some(cluster) = format.cluster_size {
                cmd.args(["-c", &cluster.to_string()]);
            }
        }
        FileSystem::Ext2 => {
            cmd.args(["-t", "ext2", "-L", &format.label, "-F"]);
            add_ext_block_size(&mut cmd, format.cluster_size)?;
        }
        FileSystem::Ext3 => {
            cmd.args(["-t", "ext3", "-L", &format.label, "-F"]);
            add_ext_block_size(&mut cmd, format.cluster_size)?;
        }
        FileSystem::Ext4 => {
            cmd.args(["-t", "ext4", "-L", &format.label, "-F"]);
            add_ext_block_size(&mut cmd, format.cluster_size)?;
        }
        FileSystem::Udf => {
            cmd.args(["-l", &format.label]);
        }
        FileSystem::Refs => {
            return Err(HelperError::Operation("ReFS unavailable".into()));
        }
    }
    cmd.arg(part);
    let status = run_command(&mut cmd, cancel, tool)?;
    if !status.success() {
        return Err(HelperError::Operation(format!("{tool} failed")));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn add_ext_block_size(cmd: &mut Command, size: Option<u32>) -> Result<(), HelperError> {
    if let Some(size) = size {
        if !matches!(size, 1024 | 2048 | 4096) {
            return Err(HelperError::Operation(
                "ext filesystems support 1 KiB, 2 KiB, or 4 KiB block sizes".into(),
            ));
        }
        cmd.args(["-b", &size.to_string()]);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct WriteReceipt {
    bytes_written: u64,
    sha256: [u8; 32],
}

#[cfg(target_os = "linux")]
struct WriteSource<'a> {
    file: &'a File,
    spec: &'a rufust_helper_protocol::SourceSpec,
    invoking_user: Option<&'a InvokingUser>,
}

#[cfg(target_os = "linux")]
fn flush_and_reread(file: &File, cancel: &CancellationToken) -> Result<(), HelperError> {
    file.sync_all()?;
    // Use the handle owning the exclusive claim for both ioctls.
    const BLKFLSBUF: libc::c_ulong = 0x1261;
    const BLKRRPART: libc::c_ulong = 0x125f;
    for command in [BLKFLSBUF, BLKRRPART] {
        check_cancel(cancel)?;
        // SAFETY: both commands take no pointer and the descriptor is live.
        if unsafe { libc::ioctl(file.as_raw_fd(), command, 0) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_image(
    target: &File,
    source: WriteSource<'_>,
    mode: WriteMode,
    cancel: &CancellationToken,
    max_bytes: u64,
    job_id: JobId,
    sink: &mut EventSink,
) -> Result<WriteReceipt, HelperError> {
    if mode != WriteMode::DdImage {
        return Err(HelperError::Operation(
            "only disk-image writes are enabled".into(),
        ));
    }

    let zip = zip_image::check_source(source.file, source.spec, max_bytes)?;
    let mut source_reader = source.file.try_clone()?;
    source_reader.seek(SeekFrom::Start(0))?;
    let mut decoder_child = None;
    let mut reader: Box<dyn Read> =
        if source.spec.kind == rufust_core::plan::ImageSourceKind::CompressedRaw {
            let (tool, arguments) = decompressor_for(&source.spec.path)?;
            let mut command = Command::new(tool);
            command
                .args(arguments)
                .env_clear()
                .stdin(Stdio::from(source_reader))
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit());
            if let Some(user) = source.invoking_user {
                drop_decoder_privileges(&mut command, user);
            }
            let mut child = ManagedChild::spawn(&mut command, "decompressor")?;
            let stdout = child
                .child_mut()
                .stdout
                .take()
                .ok_or_else(|| HelperError::Operation("decompressor stdout missing".into()))?;
            set_nonblocking(stdout.as_raw_fd())?;
            decoder_child = Some(child);
            match zip {
                Some(entry) => Box::new(entry.checked(stdout)),
                None => Box::new(stdout),
            }
        } else if virtual_disk::is_virtual(source.spec.kind) {
            if source.spec.decompressed_size_bytes.is_none() {
                return Err(HelperError::Operation(
                    "virtual disk size must be inspected before writing".into(),
                ));
            }
            let user = source.invoking_user.ok_or_else(|| {
                HelperError::Operation("virtual disk decoder requires an invoking user".into())
            })?;
            let mut child = virtual_disk::decoder(source.file, source.spec.kind, user)?;
            let stdout = child.child_mut().stdout.take().ok_or_else(|| {
                HelperError::Operation("virtual disk decoder stdout missing".into())
            })?;
            set_nonblocking(stdout.as_raw_fd())?;
            decoder_child = Some(child);
            Box::new(stdout)
        } else {
            Box::new(source_reader)
        };

    let mut destination = target.try_clone()?;
    destination.seek(SeekFrom::Start(0))?;
    let result = (|| {
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut written = 0u64;
        let write_limit = source
            .spec
            .decompressed_size_bytes
            .unwrap_or(max_bytes)
            .min(max_bytes);
        let started = Instant::now();
        let mut last_progress = Instant::now();
        let decoder_exit_deadline = loop {
            // Downstream writes are outside the budget; EOF keeps the remaining time.
            let deadline = Instant::now() + DECODER_IDLE_TIMEOUT;
            let count = read_image_chunk(&mut reader, &mut buffer, cancel, deadline)?;
            if count == 0 {
                break deadline;
            }
            written = written
                .checked_add(count as u64)
                .ok_or_else(|| HelperError::Operation("image size overflow".into()))?;
            if written > write_limit {
                return Err(HelperError::Operation(
                    "decoded image exceeds its declared size or target capacity".into(),
                ));
            }
            destination.write_all(&buffer[..count])?;
            hasher.update(&buffer[..count]);
            if last_progress.elapsed() >= std::time::Duration::from_millis(200) {
                let elapsed = started.elapsed().as_secs_f64().max(0.001);
                emit(
                    sink,
                    HelperEvent::Progress {
                        job_id,
                        stage: ProgressStage::WritingImage,
                        unit: ProgressUnit::Bytes,
                        completed: written,
                        total: source.spec.decompressed_size_bytes.or_else(|| {
                            (source.spec.kind != rufust_core::plan::ImageSourceKind::CompressedRaw)
                                .then_some(source.spec.size_bytes)
                        }),
                        bytes_per_second: Some((written as f64 / elapsed) as u64),
                        detail: Some(format!("Writing {}", source.spec.path.display())),
                        cancellability: Cancellability::Immediate,
                    },
                );
                last_progress = Instant::now();
            }
        };
        if cancel.is_requested() {
            return Err(HelperError::Cancelled);
        }

        if written == 0 {
            return Err(HelperError::Operation("source image was empty".into()));
        }
        if source.spec.kind != rufust_core::plan::ImageSourceKind::CompressedRaw
            && !virtual_disk::is_virtual(source.spec.kind)
            && written != source.spec.size_bytes
        {
            return Err(HelperError::Operation(
                "source image changed while it was being read".into(),
            ));
        }
        if let Some(expected) = source.spec.decompressed_size_bytes {
            if written != expected {
                return Err(HelperError::Operation(format!(
                    "decompressed size mismatch: expected {expected}, wrote {written}"
                )));
            }
        }
        if let Some(child) = decoder_child.as_mut() {
            let status = child.wait_with_deadline(cancel, Some(decoder_exit_deadline))?;
            if !status.success() {
                return Err(HelperError::Operation(
                    "decompressor reported invalid or truncated input".into(),
                ));
            }
        }
        let digest: [u8; 32] = hasher.finalize().into();
        if let Some(expected) = &source.spec.expected_sha256 {
            if hex_lower(&digest) != expected.to_ascii_lowercase() {
                return Err(HelperError::Operation(
                    "source SHA-256 did not match the expected value".into(),
                ));
            }
        }
        Ok(WriteReceipt {
            bytes_written: written,
            sha256: digest,
        })
    })();
    let cleanup = finish_image_write(&destination, &mut decoder_child);
    match (result, cleanup) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(error),
        (Err(error), Err(cleanup_error)) => Err(HelperError::Operation(format!(
            "{error}; image-write cleanup failed: {cleanup_error}"
        ))),
    }
}

#[cfg(target_os = "linux")]
fn read_image_chunk(
    reader: &mut impl Read,
    buffer: &mut [u8],
    cancel: &CancellationToken,
    deadline: Instant,
) -> Result<usize, HelperError> {
    loop {
        check_cancel(cancel)?;
        match reader.read(buffer) {
            Ok(count) => return Ok(count),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error.into()),
        }
        if Instant::now() >= deadline {
            return Err(HelperError::Operation(
                "image decoder timed out waiting for output".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
fn set_nonblocking(fd: libc::c_int) -> Result<(), HelperError> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn finish_image_write(
    destination: &File,
    decoder: &mut Option<ManagedChild>,
) -> Result<(), HelperError> {
    let decoder_result = decoder
        .as_mut()
        .map_or(Ok(()), ManagedChild::terminate_and_reap);
    let sync_result = destination.sync_all();
    match (decoder_result, sync_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error.into()),
        (Err(error), Err(sync_error)) => Err(HelperError::Operation(format!(
            "{error}; destination synchronization failed: {sync_error}"
        ))),
    }
}

#[cfg(target_os = "linux")]
fn drop_decoder_privileges(command: &mut Command, user: &InvokingUser) {
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let uid = user.uid;
    let gid = user.gid;
    // SAFETY: only async-signal-safe credential syscalls run between fork and
    // exec. The decoder needs no filesystem access because its archive is stdin.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setgroups(0, ptr::null()) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setgid(gid) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "linux")]
fn decompressor_for(path: &Path) -> Result<(&'static str, Vec<&'static str>), HelperError> {
    use rufust_image::Compression;
    match Compression::for_path(path) {
        Some(Compression::Gzip | Compression::UnixCompress) => {
            Ok((find_tool(tools::GZIP)?, vec!["-dc"]))
        }
        Some(Compression::Bzip2) => Ok((find_tool(tools::BZIP2)?, vec!["-dc"])),
        Some(Compression::Xz | Compression::Lzma) => Ok((
            find_tool(tools::XZ)?,
            vec!["-dc", "--memlimit-decompress=256MiB"],
        )),
        Some(Compression::Zstd) => Ok((find_tool(tools::ZSTD)?, vec!["-dc"])),
        Some(Compression::Zip) => Ok((find_tool(tools::BSDTAR)?, vec!["-xOf", "-"])),
        None => Err(HelperError::Operation(
            "compressed image extension is not supported".into(),
        )),
    }
}

#[cfg(target_os = "linux")]
fn flush_device(node: &Path, cancel: &CancellationToken) -> Result<(), HelperError> {
    let blockdev = find_tool(tools::BLOCKDEV)?;
    let mut command = Command::new(blockdev);
    command.args(["--flushbufs"]).arg(node).env_clear();
    let status = run_command(&mut command, cancel, "device flush")?;
    if !status.success() {
        return Err(HelperError::Operation(
            "device cache flush was rejected".into(),
        ));
    }
    Ok(())
}

/// One pass of the bad-block test, as `run_badblocks` reports it starting.
#[cfg(target_os = "linux")]
struct BadBlocksPass {
    number: usize,
    of: usize,
    pattern: u32,
}

#[cfg(target_os = "linux")]
fn emit_badblocks_pass(
    sink: &mut EventSink,
    job_id: JobId,
    step: u64,
    stages_total: u64,
    pass: BadBlocksPass,
) {
    emit(
        sink,
        progress(
            job_id,
            ProgressStage::TestingMedia,
            step,
            Some(stages_total),
            Some(format!(
                "bad-blocks check: pass {} of {}, pattern 0x{:02X}",
                pass.number, pass.of, pass.pattern
            )),
        ),
    );
}

/// The arguments of one pass: `badblocks -w` writes the pattern over the
/// whole device and reads it back. The pattern is spelled the way upstream
/// and `badblocks` fill their buffers: a number whose big-endian bytes repeat.
#[cfg(target_os = "linux")]
fn badblocks_arguments(node: &Path, pattern: u32) -> Vec<std::ffi::OsString> {
    vec![
        "-w".into(),
        "-s".into(),
        "-t".into(),
        format!("0x{pattern:x}").into(),
        node.into(),
    ]
}

/// Upstream's bad-block test through e2fsprogs `badblocks`, run once for
/// each pattern of the chosen passes so that progress is reported, and
/// cancellation honored, at every pass as well as inside one. `badblocks`
/// has no block-number stamps, so unlike the udisks2 and Windows engines this
/// fallback does not catch a drive that wraps around.
#[cfg(target_os = "linux")]
fn run_badblocks(
    node: &Path,
    passes: rufust_core::plan::BadBlockPasses,
    cancel: &CancellationToken,
    on_pass: &mut dyn FnMut(BadBlocksPass),
) -> Result<(), HelperError> {
    let badblocks = find_tool(tools::BADBLOCKS)?;
    let patterns = passes.patterns();
    for (index, &pattern) in patterns.iter().enumerate() {
        check_cancel(cancel)?;
        on_pass(BadBlocksPass {
            number: index + 1,
            of: patterns.len(),
            pattern,
        });
        let mut command = Command::new(badblocks);
        command.args(badblocks_arguments(node, pattern)).env_clear();
        let status = run_command(&mut command, cancel, "badblocks")?;
        if !status.success() {
            return Err(HelperError::Operation(
                "bad-block test found errors or was interrupted".into(),
            ));
        }
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

/// Build a sample dry-run request for CLI smoke tests.
pub fn sample_dry_request(target_node: PathBuf) -> HelperRequest {
    use rufust_core::device::{DeviceFingerprint, DeviceNumber};
    use rufust_core::plan::BootMode;
    use rufust_helper_protocol::PROTOCOL_VERSION;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);

    HelperRequest {
        protocol_version: PROTOCOL_VERSION,
        job_id: JobId::new(nanos),
        target: TargetIdentity {
            node: target_node.clone(),
            fingerprint: DeviceFingerprint {
                number: DeviceNumber::new(0, 0),
                canonical_sysfs_path: PathBuf::from(if cfg!(windows) {
                    r"\\?\dry-run"
                } else {
                    "/sys/devices/virtual/dry-run"
                }),
                size_bytes: 8 * 1024 * 1024 * 1024,
                logical_block_size: 512,
                serial: Some("DRYRUN".into()),
                wwn: None,
            },
            display_name: "Dry-run target".into(),
            model: "dry".into(),
            serial: "DRYRUN".into(),
        },
        operation: HelperOperation::FormatMedia {
            format: FormatSpec {
                scheme: PartitionScheme::Gpt,
                boot_mode: BootMode::NonBootable,
                filesystem: FileSystem::Fat32,
                label: "RUFUST".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: None,
            },
            bad_blocks: None,
            freedos: None,
        },
        action_name: "Format device".into(),
    }
}

/// Encode events as NDJSON for the CLI.
pub fn write_event_line(out: &mut impl Write, event: &HelperEvent) -> Result<(), HelperError> {
    let bytes = encode_line(event)?;
    out.write_all(&bytes)?;
    out.flush()?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rufust_core::device::{DeviceFingerprint, DeviceNumber};
    use rufust_core::plan::{BootMode, ImageSourceKind, PartitionScheme};
    use rufust_core::progress::JobId;
    use rufust_helper_protocol::{
        FormatSpec, HelperOperation, HelperRequest, SourceSpec, PROTOCOL_VERSION,
    };
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    #[test]
    fn desktop_virtual_inspection_rejects_unsuitable_descriptors() {
        let cancel = CancellationToken::new();
        let directory = File::open(std::env::temp_dir()).expect("directory fixture");
        let error = inspect_virtual_disk_for_user(&directory, ImageSourceKind::Vhdx, &cancel)
            .expect_err("reject directory")
            .to_string();
        assert!(error.contains("requires a regular file"), "{error}");

        let writable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE)
            .mode(0o600)
            .open(std::env::temp_dir())
            .expect("anonymous writable fixture");
        let path_only = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
            .expect("path-only fixture");
        for source in [&writable, &path_only] {
            let error = inspect_virtual_disk_for_user(source, ImageSourceKind::Vhdx, &cancel)
                .expect_err("reject unusable descriptor")
                .to_string();
            assert!(error.contains("readable, read-only descriptor"), "{error}");
        }
    }

    #[test]
    fn desktop_virtual_inspection_checks_identity_kind_and_cancellation() {
        let source = File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
            .expect("read-only regular fixture");
        let cancel = CancellationToken::new();
        let error = inspect_virtual_disk_for_user(&source, ImageSourceKind::Raw, &cancel)
            .expect_err("root and non-virtual kinds must not launch providers")
            .to_string();
        let expected = if unsafe { libc::geteuid() } == 0 {
            "must run as a non-root user"
        } else {
            "not a virtual disk"
        };
        assert!(error.contains(expected), "{error}");
        cancel.request();
        assert!(matches!(
            inspect_virtual_disk_for_user(&source, ImageSourceKind::Vhdx, &cancel),
            Err(HelperError::Cancelled)
        ));
    }

    fn format_request() -> HelperRequest {
        HelperRequest {
            protocol_version: PROTOCOL_VERSION,
            job_id: JobId::new(7),
            target: TargetIdentity {
                node: PathBuf::from("/dev/sdb"),
                fingerprint: DeviceFingerprint {
                    number: DeviceNumber::new(8, 16),
                    canonical_sysfs_path: PathBuf::from("/sys/devices/example"),
                    size_bytes: 16_000_000_000,
                    logical_block_size: 512,
                    serial: Some("TEST".into()),
                    wwn: None,
                },
                display_name: "Test".into(),
                model: "Test".into(),
                serial: "TEST".into(),
            },
            operation: HelperOperation::FormatMedia {
                format: FormatSpec {
                    scheme: PartitionScheme::Gpt,
                    boot_mode: BootMode::NonBootable,
                    filesystem: FileSystem::Fat32,
                    label: "TEST".into(),
                    cluster_size: None,
                    persistence_bytes: 0,
                    quick_format: true,
                    bios: rufust_core::plan::BiosBootOptions::default(),
                    extended_label: None,
                },
                bad_blocks: None,
                freedos: None,
            },
            action_name: "Format device".into(),
        }
    }

    fn observed_identity() -> DeviceIdentity {
        DeviceIdentity {
            node: PathBuf::from("/dev/sdb"),
            sysfs_path: PathBuf::from("/sys/devices/example"),
            kernel_name: "sdb".into(),
            major: 8,
            minor: 16,
            size_bytes: 16_000_000_000,
            logical_sector_size: 512,
            model: "Test".into(),
            vendor: "Example".into(),
            serial: "TEST".into(),
            transport: "usb".into(),
            removable: true,
            read_only: false,
        }
    }

    #[test]
    fn observed_identity_comparison_is_strict() {
        let request = format_request();
        let mut observed = observed_identity();
        assert!(validate_observed_identity(&request.target, &observed).is_ok());

        observed.sysfs_path = PathBuf::from("/sys/devices/replacement");
        assert!(validate_observed_identity(&request.target, &observed).is_err());
        observed = observed_identity();
        observed.serial.clear();
        assert!(validate_observed_identity(&request.target, &observed).is_err());
        observed = observed_identity();
        observed.model = "Replacement".into();
        assert!(validate_observed_identity(&request.target, &observed).is_err());
    }

    #[test]
    fn request_serial_fields_must_agree() {
        let mut request = format_request();
        request.target.serial = "REPLACEMENT".into();
        let error = validate_observed_identity(&request.target, &observed_identity())
            .expect_err("inconsistent request identity must be rejected");
        assert!(error.to_string().contains("inconsistent serial"));
    }

    #[test]
    fn pkexec_uid_must_be_numeric() {
        assert_eq!(parse_pkexec_uid("1000").expect("numeric uid"), 1000);
        assert!(parse_pkexec_uid("").is_err());
        assert!(parse_pkexec_uid("-1").is_err());
        assert!(parse_pkexec_uid("user").is_err());
    }

    #[test]
    fn managed_child_is_terminated_and_reaped_on_cancellation() {
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let mut child = ManagedChild::spawn(&mut command, "sleep fixture")
            .expect("spawn managed child fixture");
        let pid = child.process_group;
        child
            .terminate_and_reap()
            .expect("terminate managed child fixture");
        assert!(child.reaped);
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn managed_child_cleans_descendants_before_reaping_the_leader() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "trap '' TERM; sleep 30 & exit 7"])
            .stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut command, "descendant fixture")
            .expect("spawn descendant fixture");
        let mut stdout = child.child_mut().stdout.take().expect("fixture stdout");
        set_nonblocking(stdout.as_raw_fd()).expect("nonblocking fixture stdout");
        let deadline = Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().expect("observe fixture leader") {
                break status;
            }
            assert!(Instant::now() < deadline, "leader did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(7));
        child
            .terminate_and_reap()
            .expect("cleanup after completion");
        child.terminate_and_reap().expect("repeat cleanup");
        loop {
            match stdout.read(&mut [0u8; 1]) {
                Ok(0) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "descendant retained stdout");
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => panic!("unexpected descendant output: {result:?}"),
            }
        }
    }

    #[test]
    fn managed_child_disarms_if_another_waiter_reaped_it() {
        let mut child = ManagedChild::spawn(&mut Command::new("/bin/true"), "exit fixture")
            .expect("spawn exit fixture");
        child.child_mut().wait().expect("external waiter");
        assert!(child.exit_observed().is_err());
        assert!(child.reaped);
        child.terminate_and_reap().expect("disarmed cleanup");
    }

    #[test]
    fn stalled_decoder_output_times_out_and_is_cleaned_up() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf x; exec sleep 30"])
            .stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut command, "stalled decoder fixture")
            .expect("spawn stalled decoder");
        let mut stdout = child.child_mut().stdout.take().expect("decoder stdout");
        set_nonblocking(stdout.as_raw_fd()).expect("nonblocking decoder stdout");
        let cancel = CancellationToken::new();
        let mut buffer = [0u8; 1];
        assert_eq!(
            read_image_chunk(
                &mut stdout,
                &mut buffer,
                &cancel,
                Instant::now() + Duration::from_secs(3)
            )
            .expect("initial output"),
            1
        );
        assert_eq!(buffer, [b'x']);
        let started = Instant::now();
        let error = read_image_chunk(
            &mut stdout,
            &mut buffer,
            &cancel,
            Instant::now() + Duration::from_millis(40),
        )
        .expect_err("stalled stdout deadline");
        assert!(error.to_string().contains("timed out waiting for output"));
        assert!(started.elapsed() < Duration::from_secs(3));
        let mut decoder = Some(child);
        finish_image_write(&anonymous_fixture(b"x"), &mut decoder).expect("timeout cleanup");
        assert!(decoder.as_ref().expect("managed decoder").reaped);
        assert_eq!(stdout.read(&mut buffer).expect("closed decoder stdout"), 0);
    }

    #[test]
    fn decoder_exit_after_eof_has_a_deadline() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "sleep 0.2; exec 1>&-; exec sleep 30"])
            .stdout(Stdio::piped());
        let mut child = ManagedChild::spawn(&mut command, "closed-output decoder fixture")
            .expect("spawn closed-output decoder");
        let mut stdout = child.child_mut().stdout.take().expect("decoder stdout");
        set_nonblocking(stdout.as_raw_fd()).expect("nonblocking decoder stdout");
        let cancel = CancellationToken::new();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(400);
        assert_eq!(
            read_image_chunk(&mut stdout, &mut [0u8; 1], &cancel, deadline).expect("decoder EOF"),
            0
        );
        let error = child
            .wait_with_deadline(&cancel, Some(deadline))
            .expect_err("stalled exit deadline");
        assert!(error.to_string().contains("did not exit"));
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "EOF must not restart the budget"
        );
        let mut decoder = Some(child);
        let target = File::options()
            .write(true)
            .open("/dev/null")
            .expect("discard device");
        assert!(
            finish_image_write(&target, &mut decoder).is_err(),
            "fsync must be attempted"
        );
        assert!(decoder.as_ref().expect("managed decoder").reaped);
    }

    #[test]
    fn decoder_read_budget_resets_and_cancellation_remains_immediate() {
        struct IntermittentReader(bool);
        impl Read for IntermittentReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0 = !self.0;
                if self.0 {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                buffer[0] = b'x';
                Ok(1)
            }
        }
        let mut reader = IntermittentReader(false);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_millis(60);
        for _ in 0..2 {
            assert_eq!(
                read_image_chunk(
                    &mut reader,
                    &mut [0u8; 1],
                    &cancel,
                    Instant::now() + timeout
                )
                .expect("available output after a short wait"),
                1
            );
            std::thread::sleep(timeout * 2);
        }
        cancel.request();
        assert!(matches!(
            read_image_chunk(
                &mut reader,
                &mut [0u8; 1],
                &cancel,
                Instant::now() + timeout
            ),
            Err(HelperError::Cancelled)
        ));
        assert!(!reader.0, "cancelled read must not consume input");
    }

    #[test]
    fn run_command_honors_cancellation_while_child_is_running() {
        let cancel = CancellationToken::new();
        let requester = cancel.clone();
        let cancellation_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            requester.request();
        });
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        let started = Instant::now();
        assert!(matches!(
            run_command(&mut command, &cancel, "sleep fixture"),
            Err(HelperError::Cancelled)
        ));
        cancellation_thread
            .join()
            .expect("join cancellation thread");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn dry_run_format_emits_success() {
        let events: Arc<Mutex<Vec<HelperEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_c = events.clone();
        let result = execute(
            format_request(),
            ExecutionOptions {
                dry_run: true,
                cancel: CancellationToken::new(),
            },
            Box::new(move |ev| {
                events_c.lock().expect("lock").push(ev);
            }),
        )
        .expect("dry-run");
        assert_eq!(result, HelperResult::Success);
        let log = events.lock().expect("lock");
        assert!(log
            .iter()
            .any(|e| matches!(e, HelperEvent::Accepted { .. })));
        assert!(log.iter().any(|e| matches!(
            e,
            HelperEvent::Finished {
                result: HelperResult::Success,
                ..
            }
        )));
    }

    #[test]
    fn rejects_refs() {
        let mut req = format_request();
        if let HelperOperation::FormatMedia { format, .. } = &mut req.operation {
            format.filesystem = FileSystem::Refs;
        }
        let err = validate_request(&req).expect_err("refs");
        assert!(err.to_string().contains("ReFS"));
    }

    #[test]
    fn rejects_ffu_capture() {
        let mut req = format_request();
        req.operation = HelperOperation::CaptureImage {
            output: PathBuf::from("/tmp/out.ffu"),
            kind: ImageSourceKind::Ffu,
        };
        let err = validate_request(&req).expect_err("ffu");
        assert!(err.to_string().contains("FFU"));
    }

    #[test]
    fn version_is_nonempty() {
        assert_eq!(HELPER_VERSION, env!("CARGO_PKG_VERSION"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn badblocks_runs_once_per_pattern_with_that_pattern() {
        use rufust_core::plan::BadBlockPasses;
        let node = Path::new("/dev/sdz");
        let run = |passes: BadBlockPasses| -> Vec<Vec<String>> {
            passes
                .patterns()
                .iter()
                .map(|pattern| {
                    badblocks_arguments(node, *pattern)
                        .into_iter()
                        .map(|argument| argument.to_string_lossy().into_owned())
                        .collect()
                })
                .collect()
        };
        assert_eq!(
            run(BadBlockPasses::One),
            [["-w", "-s", "-t", "0x55", "/dev/sdz"]]
        );
        assert_eq!(
            run(BadBlockPasses::Two),
            [
                ["-w", "-s", "-t", "0x55", "/dev/sdz"],
                ["-w", "-s", "-t", "0xaa", "/dev/sdz"]
            ]
        );
        // Zero is spelled as a number too, which badblocks accepts.
        assert_eq!(run(BadBlockPasses::FourTlc)[0][3], "0x0");
        assert_eq!(run(BadBlockPasses::FourTlc)[2][3], "0x1c71c7");
        assert_eq!(run(BadBlockPasses::FourTlc)[3][3], "0xe38e38");
        // badblocks keeps at most four patterns, so a pass per run is as many
        // as it would allow in one.
        assert!(BadBlockPasses::ALL
            .iter()
            .all(|passes| passes.passes() <= 4));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_windows_readable_file_systems_can_get_label_files() {
        assert_eq!(mount_types(FileSystem::Fat32), ["vfat"]);
        assert_eq!(mount_types(FileSystem::ExFat), ["exfat"]);
        assert_eq!(mount_types(FileSystem::Ntfs), ["ntfs-3g", "ntfs3"]);
        assert_eq!(mount_types(FileSystem::Udf), ["udf"]);
        assert!(mount_types(FileSystem::Ext4).is_empty());
    }

    /// The fallback path's mount, write, and unmount on a real file system:
    /// a loop device formatted by the helper's own formatter. Run as root
    /// (`sudo`, as CI does) with `losetup` and `mkfs.fat` installed.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires root, losetup, and mkfs.fat"]
    fn helper_path_adds_the_extended_label_files_on_a_loop_device() {
        assert_eq!(unsafe { libc::geteuid() }, 0, "mounting needs root");
        let losetup = ["/usr/sbin/losetup", "/usr/bin/losetup", "/sbin/losetup"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .expect("losetup");
        let directory = std::env::temp_dir().join(format!("rufust-labels-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("scratch directory");
        let backing = directory.join("volume.img");
        File::create_new(&backing)
            .expect("create backing file")
            .set_len(64 * 1024 * 1024)
            .expect("size backing file");
        let attached = Command::new(losetup)
            .args(["--find", "--show", "--"])
            .arg(&backing)
            .output()
            .expect("attach loop");
        assert!(attached.status.success(), "losetup attach");
        let node = String::from_utf8(attached.stdout)
            .expect("loop name")
            .trim()
            .to_owned();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let typed = "Étiquette 日本語, longer than 11";
            let spec = FormatSpec {
                scheme: PartitionScheme::SuperFloppy,
                boot_mode: BootMode::NonBootable,
                filesystem: FileSystem::Fat32,
                label: "ETIQUETTE".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: Some(typed.into()),
            };
            let cancel = CancellationToken::new();
            format_partition(Path::new(&node), &spec, &cancel).expect("format");
            let mut log = Vec::new();
            add_label_files(
                Path::new(&node),
                FileSystem::Fat32,
                typed,
                &cancel,
                &mut |line| log.push(line),
            )
            .expect("label files");
            assert!(
                log.iter()
                    .any(|line| line.starts_with("Created autorun.inf")),
                "{log:?}"
            );

            // Nothing stays mounted or behind in /run, and the files are on
            // the volume itself.
            assert!(!Path::new(&format!("/run/rufust-helper-{}", std::process::id())).exists());
            let mountpoint = directory.join("check");
            std::fs::create_dir_all(&mountpoint).expect("mount point");
            let mounted = Command::new("/usr/bin/mount")
                .args(["-t", "vfat", "-o", "ro"])
                .arg(&node)
                .arg(&mountpoint)
                .status()
                .expect("mount");
            assert!(mounted.success(), "mount for the check");
            let inf = std::fs::read(mountpoint.join("autorun.inf"));
            let ico = std::fs::read(mountpoint.join("autorun.ico"));
            let _ = Command::new("/usr/bin/umount").arg(&mountpoint).status();
            assert_eq!(inf.expect("autorun.inf"), autorun::inf(typed));
            assert_eq!(ico.expect("autorun.ico"), autorun::icon());
        }));
        let detached = Command::new(losetup).args(["--detach", &node]).status();
        let _ = std::fs::remove_dir_all(&directory);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        assert!(detached.expect("detach loop").success(), "losetup detach");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_before_a_bad_block_pass_runs_nothing() {
        let cancel = CancellationToken::new();
        cancel.request();
        let mut started = 0;
        let result = run_badblocks(
            Path::new("/dev/null"),
            rufust_core::plan::BadBlockPasses::FourSlc,
            &cancel,
            &mut |_| started += 1,
        );
        // Without badblocks installed the tool lookup fails first; either way
        // no pass starts once cancellation was requested.
        assert!(matches!(
            result,
            Err(HelperError::Cancelled | HelperError::MissingTool(_))
        ));
        assert_eq!(started, 0);
    }

    #[test]
    fn rejects_file_copy_mode_before_destructive_io() {
        let source_path =
            std::env::temp_dir().join(format!("rufust-helper-source-{}", std::process::id()));
        std::fs::write(&source_path, b"image").expect("write source fixture");
        let mut request = format_request();
        request.operation = HelperOperation::WriteMedia {
            write_mode: WriteMode::IsoFileCopy,
            source: SourceSpec {
                path: source_path.clone(),
                kind: ImageSourceKind::Iso,
                size_bytes: 5,
                decompressed_size_bytes: None,
                expected_sha256: None,
            },
            format: FormatSpec {
                scheme: PartitionScheme::Gpt,
                boot_mode: BootMode::Uefi,
                filesystem: FileSystem::Fat32,
                label: "TEST".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: None,
            },
            verification: VerificationLevel::FullReadback,
            bad_blocks: None,
            install_bootloader: None,
            windows_customization: None,
            uefi_media_validation: false,
        };
        let error = validate_request(&request).expect_err("file-copy mode must be rejected");
        let _ = std::fs::remove_file(source_path);
        assert!(error.to_string().contains("only raw/ISOHybrid"));
    }

    #[test]
    fn request_validation_does_not_open_the_source_as_root() {
        let mut request = format_request();
        request.operation = HelperOperation::WriteMedia {
            write_mode: WriteMode::DdImage,
            source: SourceSpec {
                path: PathBuf::from("/source/is/opened/later/by-the-invoking-user.img"),
                kind: ImageSourceKind::Raw,
                size_bytes: 4096,
                decompressed_size_bytes: None,
                expected_sha256: None,
            },
            format: FormatSpec {
                scheme: PartitionScheme::Gpt,
                boot_mode: BootMode::Uefi,
                filesystem: FileSystem::Fat32,
                label: "TEST".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: rufust_core::plan::BiosBootOptions::default(),
                extended_label: None,
            },
            verification: VerificationLevel::FullReadback,
            bad_blocks: None,
            install_bootloader: None,
            windows_customization: None,
            uefi_media_validation: false,
        };
        validate_request(&request).expect("validation must not open the source path");
        let providers = virtual_disk::require_tools();
        for kind in [ImageSourceKind::Vhd, ImageSourceKind::Vhdx] {
            if let HelperOperation::WriteMedia { source, .. } = &mut request.operation {
                source.kind = kind;
            }
            match &providers {
                Ok(()) => validate_request(&request)
                    .expect("virtual disks convert when qemu-nbd, nbdinfo, and nbdcopy exist"),
                Err(_) => assert!(
                    validate_request(&request)
                        .expect_err("missing conversion providers")
                        .to_string()
                        .contains("tool missing"),
                    "missing providers must fail closed"
                ),
            }
        }
        if let HelperOperation::WriteMedia { source, .. } = &mut request.operation {
            source.kind = ImageSourceKind::Wim;
        }
        assert!(validate_request(&request)
            .expect_err("WIM is not a conversion source")
            .to_string()
            .contains("cannot be safely raw-written"));
    }

    #[test]
    fn raw_writer_is_bounded_and_hashes_written_bytes() {
        let base = std::env::temp_dir();
        let unique = format!(
            "rufust-helper-write-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let source_path = base.join(format!("{unique}.img"));
        let target_path = base.join(format!("{unique}.target"));
        let payload = vec![0x5a; 1024 * 1024 + 17];
        std::fs::write(&source_path, &payload).expect("write image fixture");
        let target = File::create(&target_path).expect("create target fixture");
        target
            .set_len((payload.len() * 2) as u64)
            .expect("size target fixture");
        let source = SourceSpec {
            path: source_path.clone(),
            kind: ImageSourceKind::Raw,
            size_bytes: payload.len() as u64,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let source_file = File::open(&source_path).expect("open source fixture");
        let mut events: EventSink = Box::new(|_| {});
        let receipt = write_image(
            &target,
            WriteSource {
                file: &source_file,
                spec: &source,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            payload.len() as u64 * 2,
            JobId::new(1),
            &mut events,
        )
        .expect("write raw fixture");
        assert_eq!(receipt.bytes_written, payload.len() as u64);
        let written = std::fs::read(&target_path).expect("read target fixture");
        assert_eq!(&written[..payload.len()], payload.as_slice());
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(target_path);
    }

    #[test]
    fn raw_writer_returns_cancelled_after_flushing_the_destination() {
        let base = std::env::temp_dir();
        let unique = format!(
            "rufust-helper-cancelled-write-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let source_path = base.join(format!("{unique}.img"));
        let target_path = base.join(format!("{unique}.target"));
        let payload = vec![0x5a; 1024];
        std::fs::write(&source_path, &payload).expect("write image fixture");
        let source_file = File::open(&source_path).expect("open source fixture");
        let target = File::create(&target_path).expect("create target fixture");
        target
            .set_len((payload.len() * 2) as u64)
            .expect("size target fixture");
        let source = SourceSpec {
            path: source_path.clone(),
            kind: ImageSourceKind::Raw,
            size_bytes: payload.len() as u64,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let cancel = CancellationToken::new();
        cancel.request();
        let mut events: EventSink = Box::new(|_| {});

        assert!(matches!(
            write_image(
                &target,
                WriteSource {
                    file: &source_file,
                    spec: &source,
                    invoking_user: None,
                },
                WriteMode::DdImage,
                &cancel,
                payload.len() as u64 * 2,
                JobId::new(4),
                &mut events,
            ),
            Err(HelperError::Cancelled)
        ));

        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(target_path);
    }

    /// The native helper's FreeDOS step on a disk image: dosfstools makes
    /// the FAT16 or FAT32 volume behind an MBR, the helper adds FreeDOS, and
    /// `fsck.fat` checks the result independently.
    #[test]
    #[ignore = "needs dosfstools (mkfs.fat, fsck.fat)"]
    fn helper_installs_freedos_on_a_formatted_partition() {
        use std::os::unix::fs::FileExt as _;

        let mkfs = find_tool(tools::MKFS_FAT).expect("mkfs.fat");
        let fsck = ["/usr/sbin/fsck.fat", "/usr/bin/fsck.fat", "/sbin/fsck.fat"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("fsck.fat");
        let dir =
            std::env::temp_dir().join(format!("rufust-helper-freedos-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch directory");
        let locale = rufust_boot::dos_locale::DosLocale::new("fr", 858).expect("locale");
        for (bits, kind) in [("16", 0x0e), ("32", 0x0c)] {
            let image = dir.join(format!("fat{bits}.img"));
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&image)
                .expect("image");
            let sectors: u32 = 128 * 2048; // 128 MiB
            file.set_len(u64::from(sectors) * 512).expect("size");
            // What parted's mkpart leaves: one Linux partition from 1 MiB.
            let mut mbr = [0u8; 512];
            mbr[0x1c2] = 0x83;
            mbr[0x1c6..0x1ca].copy_from_slice(&2048u32.to_le_bytes());
            mbr[0x1ca..0x1ce].copy_from_slice(&(sectors - 2048).to_le_bytes());
            mbr[0x1fe] = 0x55;
            mbr[0x1ff] = 0xaa;
            file.write_all_at(&mbr, 0).expect("MBR");
            let status = Command::new(mkfs)
                .args(["-F", bits, "-n", "FREEDOS", "--offset", "2048"])
                .arg(&image)
                .arg(((sectors - 2048) / 2).to_string())
                .status()
                .expect("run mkfs.fat");
            assert!(status.success());

            let mut lines = Vec::new();
            install_freedos_raw(
                &file,
                &locale,
                &rufust_core::plan::BiosBootOptions::default(),
                &mut |line| lines.push(line),
            )
            .unwrap_or_else(|error| panic!("FAT{bits}: {error}"));
            assert!(lines
                .iter()
                .any(|line| line.contains(&format!("FAT{bits}"))));

            let mut sector = [0u8; 512];
            file.read_exact_at(&mut sector, 0).expect("read MBR");
            assert_eq!(&sector[..440], rufust_boot::freedos::MBR_RUFUS);
            assert_eq!((sector[0x1be], sector[0x1c2]), (0x80, kind));

            // fsck.fat has no offset option: check a copy of the partition.
            let partition = dir.join(format!("fat{bits}.part"));
            let mut data = vec![0u8; ((sectors - 2048) as usize) * 512];
            file.read_exact_at(&mut data, 2048 * 512)
                .expect("read partition");
            std::fs::write(&partition, &data).expect("write partition copy");
            let output = Command::new(fsck)
                .args(["-n", "-v"])
                .arg(&partition)
                .output()
                .expect("run fsck.fat");
            assert!(
                output.status.success(),
                "fsck.fat FAT{bits}:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn anonymous_fixture(payload: &[u8]) -> File {
        let mut file = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_TMPFILE)
            .mode(0o600)
            .open(std::env::temp_dir())
            .expect("create anonymous fixture");
        file.write_all(payload).expect("write anonymous fixture");
        file
    }

    #[test]
    fn writer_flushes_after_each_stream_error_and_preserves_both_errors() {
        // These devices discard bytes or reject writes; neither touches a disk.
        // Their fsync failure proves that shared cleanup was actually called.
        let source_file = anonymous_fixture(b"abc");
        let base = SourceSpec {
            path: PathBuf::from("fixture.img"),
            kind: ImageSourceKind::Raw,
            size_bytes: 3,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        for (case, reason) in [
            ("limit", "exceeds"),
            ("changed", "source image changed"),
            ("decoded-size", "decompressed size mismatch"),
            ("checksum", "SHA-256"),
            ("cancel", "cancelled"),
            ("read", "io:"),
            ("write", "io:"),
            ("empty", "empty"),
        ] {
            let mut spec = base.clone();
            let cancel = CancellationToken::new();
            let mut max_bytes = 10;
            let mut input = source_file.try_clone().expect("clone source fixture");
            match case {
                "limit" => max_bytes = 2,
                "changed" => spec.size_bytes = 4,
                "decoded-size" => spec.decompressed_size_bytes = Some(4),
                "checksum" => spec.expected_sha256 = Some("00".repeat(32)),
                "cancel" => cancel.request(),
                "read" => input = File::open(std::env::temp_dir()).expect("directory fixture"),
                "empty" => input = anonymous_fixture(b""),
                _ => {}
            }
            let target = File::options()
                .write(true)
                .open(if case == "write" {
                    "/dev/full"
                } else {
                    "/dev/null"
                })
                .expect("open discard/error device");
            let mut sink: EventSink = Box::new(|_| {});
            let error = write_image(
                &target,
                WriteSource {
                    file: &input,
                    spec: &spec,
                    invoking_user: None,
                },
                WriteMode::DdImage,
                &cancel,
                max_bytes,
                JobId::new(8),
                &mut sink,
            )
            .expect_err("operation and fsync must fail")
            .to_string();
            assert!(error.contains(reason), "{case}: {error}");
            assert!(
                error.contains("image-write cleanup failed"),
                "{case}: {error}"
            );
        }
    }

    #[test]
    fn writer_declared_size_prevents_overwrite_after_partial_output() {
        let chunk = 1024 * 1024;
        let source_file = anonymous_fixture(&vec![0x5a; chunk + 512]);
        let mut target = anonymous_fixture(&vec![0xa5; chunk * 2]);
        let spec = SourceSpec {
            path: PathBuf::from("fixture.img"),
            kind: ImageSourceKind::Raw,
            size_bytes: (chunk + 512) as u64,
            decompressed_size_bytes: Some(chunk as u64),
            expected_sha256: None,
        };
        let mut sink: EventSink = Box::new(|_| {});
        let result = write_image(
            &target,
            WriteSource {
                file: &source_file,
                spec: &spec,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            (chunk * 2) as u64,
            JobId::new(9),
            &mut sink,
        );
        assert!(result
            .expect_err("declared size limit")
            .to_string()
            .contains("exceeds"));
        target.rewind().expect("rewind target fixture");
        let mut bytes = Vec::new();
        target.read_to_end(&mut bytes).expect("read target fixture");
        assert!(bytes[..chunk].iter().all(|&byte| byte == 0x5a));
        assert!(bytes[chunk..].iter().all(|&byte| byte == 0xa5));
    }

    #[test]
    fn lzma_provider_writes_the_decoded_bytes() {
        if find_tool(tools::XZ).is_err() {
            return;
        }
        let encoded = [
            0x5D, 0, 0, 0x80, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0x34, 0x19,
            0x49, 0xEE, 0x8D, 0xE9, 0x17, 0x89, 0x3A, 0x33, 0x60, 0x05, 0xF7, 0xCF, 0x64, 0xFF,
            0xFB, 0x78, 0x20, 0,
        ];
        let spec = SourceSpec {
            path: "image.LZMA".into(),
            kind: ImageSourceKind::CompressedRaw,
            size_bytes: encoded.len() as u64,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let mut target = anonymous_fixture(&[0; 11]);
        let mut sink: EventSink = Box::new(|_| {});
        write_image(
            &target,
            WriteSource {
                file: &anonymous_fixture(&encoded),
                spec: &spec,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            11,
            JobId::new(12),
            &mut sink,
        )
        .expect("decode with xz");
        target.rewind().expect("rewind");
        let mut bytes = Vec::new();
        target.read_to_end(&mut bytes).expect("read back");
        assert_eq!(bytes, b"hello world");
    }

    #[test]
    fn zip_member_is_checked_before_and_after_the_linux_provider() {
        let body = b"image bytes";
        let spec = |size| SourceSpec {
            path: "image.zip".into(),
            kind: ImageSourceKind::CompressedRaw,
            size_bytes: size,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let archive = zip_image::stored_zip("x", body, true);
        let file = anonymous_fixture(&archive);
        assert!(zip_image::check_source(&file, &spec(archive.len() as u64), 1024).is_err());
        let archive = zip_image::stored_zip("x", body, false);
        let file = anonymous_fixture(&archive);
        let spec = spec(archive.len() as u64);
        assert!(zip_image::check_source(&file, &spec, 1).is_err());
        if find_tool(tools::BSDTAR).is_err() {
            return;
        }
        let target = anonymous_fixture(&[0; 11]);
        let mut sink: EventSink = Box::new(|_| {});
        let receipt = write_image(
            &target,
            WriteSource {
                file: &file,
                spec: &spec,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            1024,
            JobId::new(11),
            &mut sink,
        )
        .expect("single file");
        assert_eq!(receipt.sha256[..], Sha256::digest(body)[..]);
    }

    #[test]
    fn writer_flushes_after_decoder_reports_corrupt_input() {
        let Ok(gzip) = find_tool(tools::GZIP) else {
            return;
        };
        let mut input = anonymous_fixture(b"abc");
        input.rewind().expect("rewind encoder input");
        let encoded = Command::new(gzip)
            .arg("-c")
            .stdin(Stdio::from(input))
            .output()
            .expect("encode gzip fixture");
        assert!(encoded.status.success());
        let mut corrupt = encoded.stdout;
        let crc_offset = corrupt.len() - 8;
        corrupt[crc_offset] ^= 1;
        let source_file = anonymous_fixture(&corrupt);
        let spec = SourceSpec {
            path: PathBuf::from("corrupt.gz"),
            kind: ImageSourceKind::CompressedRaw,
            size_bytes: corrupt.len() as u64,
            decompressed_size_bytes: Some(3),
            expected_sha256: None,
        };
        let target = File::options()
            .write(true)
            .open("/dev/null")
            .expect("open discard device");
        let mut sink: EventSink = Box::new(|_| {});
        let error = write_image(
            &target,
            WriteSource {
                file: &source_file,
                spec: &spec,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            10,
            JobId::new(10),
            &mut sink,
        )
        .expect_err("corrupt gzip and failed sync")
        .to_string();
        assert!(error.contains("decompressor reported invalid"), "{error}");
        assert!(error.contains("image-write cleanup failed"), "{error}");
    }

    #[test]
    fn bound_source_descriptor_survives_path_replacement() {
        let base = std::env::temp_dir();
        let unique = format!(
            "rufust-helper-bound-source-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let source_path = base.join(format!("{unique}.img"));
        let moved_path = base.join(format!("{unique}.opened"));
        let target_path = base.join(format!("{unique}.target"));
        let original = b"original image bytes";
        let replacement = b"replacement contents";
        assert_eq!(original.len(), replacement.len());
        std::fs::write(&source_path, original).expect("write original source");

        let source = SourceSpec {
            path: source_path.clone(),
            kind: ImageSourceKind::Raw,
            size_bytes: original.len() as u64,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let current_user =
            InvokingUser::from_uid(unsafe { libc::geteuid() }).expect("resolve current test user");
        let source_file = bind_source(&source, &current_user).expect("bind source descriptor");
        std::fs::rename(&source_path, &moved_path).expect("move opened source");
        std::fs::write(&source_path, replacement).expect("replace source path");

        let target = File::create(&target_path).expect("create target fixture");
        target
            .set_len((original.len() * 2) as u64)
            .expect("size target fixture");
        let mut events: EventSink = Box::new(|_| {});
        write_image(
            &target,
            WriteSource {
                file: &source_file,
                spec: &source,
                invoking_user: None,
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            (original.len() * 2) as u64,
            JobId::new(2),
            &mut events,
        )
        .expect("write bound source");

        let written = std::fs::read(&target_path).expect("read target fixture");
        assert_eq!(&written[..original.len()], original);
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(moved_path);
        let _ = std::fs::remove_file(target_path);
    }

    #[test]
    fn compressed_writer_reads_the_bound_descriptor_from_stdin() {
        let Ok(gzip) = find_tool(tools::GZIP) else {
            return;
        };
        let base = std::env::temp_dir();
        let unique = format!(
            "rufust-helper-bound-compressed-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let source_path = base.join(format!("{unique}.gz"));
        let moved_path = base.join(format!("{unique}.opened"));
        let target_path = base.join(format!("{unique}.target"));
        let payload = vec![0x3c; 128 * 1024 + 31];

        let mut encoder = Command::new(gzip)
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start gzip fixture encoder");
        encoder
            .stdin
            .take()
            .expect("gzip stdin")
            .write_all(&payload)
            .expect("write gzip input");
        let compressed = encoder
            .wait_with_output()
            .expect("finish gzip fixture encoder");
        assert!(compressed.status.success());
        std::fs::write(&source_path, &compressed.stdout).expect("write compressed source");

        let source = SourceSpec {
            path: source_path.clone(),
            kind: ImageSourceKind::CompressedRaw,
            size_bytes: compressed.stdout.len() as u64,
            decompressed_size_bytes: Some(payload.len() as u64),
            expected_sha256: None,
        };
        let current_user =
            InvokingUser::from_uid(unsafe { libc::geteuid() }).expect("resolve current test user");
        let source_file = bind_source(&source, &current_user).expect("bind compressed source");
        std::fs::rename(&source_path, &moved_path).expect("move opened source");
        std::fs::write(&source_path, vec![0u8; compressed.stdout.len()])
            .expect("replace compressed source path");

        let target = File::create(&target_path).expect("create target fixture");
        target
            .set_len((payload.len() * 2) as u64)
            .expect("size target fixture");
        let mut events: EventSink = Box::new(|_| {});
        write_image(
            &target,
            WriteSource {
                file: &source_file,
                spec: &source,
                invoking_user: Some(&current_user),
            },
            WriteMode::DdImage,
            &CancellationToken::new(),
            (payload.len() * 2) as u64,
            JobId::new(3),
            &mut events,
        )
        .expect("write bound compressed source");

        let written = std::fs::read(&target_path).expect("read target fixture");
        assert_eq!(&written[..payload.len()], payload.as_slice());
        let _ = std::fs::remove_file(source_path);
        let _ = std::fs::remove_file(moved_path);
        let _ = std::fs::remove_file(target_path);
    }

    #[test]
    fn bound_source_rejects_symlinks_and_size_changes() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir();
        let unique = format!(
            "rufust-helper-bound-validation-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        );
        let source_path = base.join(format!("{unique}.img"));
        let link_path = base.join(format!("{unique}.link"));
        std::fs::write(&source_path, b"source").expect("write source fixture");
        symlink(&source_path, &link_path).expect("create source symlink");
        let current_user =
            InvokingUser::from_uid(unsafe { libc::geteuid() }).expect("resolve current test user");

        let mut source = SourceSpec {
            path: link_path.clone(),
            kind: ImageSourceKind::Raw,
            size_bytes: 6,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        assert!(bind_source(&source, &current_user).is_err());
        source.path = source_path.clone();
        source.size_bytes = 7;
        assert!(bind_source(&source, &current_user).is_err());

        let _ = std::fs::remove_file(link_path);
        let _ = std::fs::remove_file(source_path);
    }
}
