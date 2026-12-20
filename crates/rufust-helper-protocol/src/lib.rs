//! Narrow, versioned protocol between the unprivileged desktop and root helper.
//!
//! The helper must never accept shell fragments, relative paths, or environment-
//! controlled tool names. Messages are bounded newline-delimited JSON on a pipe.

use std::path::PathBuf;

use rufust_boot::dos_locale::DosLocale;
use rufust_core::device::{DeviceFingerprint, DeviceNumber};
pub use rufust_core::plan::BiosBootOptions;
use rufust_core::plan::{
    BadBlockPasses, BootMode, FileSystem, ImageSourceKind, PartitionScheme, VerificationLevel,
    WriteMode,
};
use rufust_core::progress::{Cancellability, JobId, ProgressStage, ProgressUnit};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Bump on any incompatible wire change. Version 2 replaced the bad-block
/// flag with the passes to run and added the extended label.
pub const PROTOCOL_VERSION: u32 = 2;

/// Hard ceiling for one request or event. Protocol messages are normally only
/// a few kilobytes; the bound prevents an untrusted peer from growing memory
/// without limit before JSON validation.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// Default abstract/socket path under the root-owned runtime directory.
pub const DEFAULT_SOCKET_NAME: &str = "rufust-helper.sock";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TargetIdentity {
    pub node: PathBuf,
    pub fingerprint: DeviceFingerprint,
    pub display_name: String,
    pub model: String,
    pub serial: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceSpec {
    pub path: PathBuf,
    pub kind: ImageSourceKind,
    pub size_bytes: u64,
    pub decompressed_size_bytes: Option<u64>,
    pub expected_sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FormatSpec {
    pub scheme: PartitionScheme,
    pub boot_mode: BootMode,
    pub filesystem: FileSystem,
    pub label: String,
    pub cluster_size: Option<u32>,
    pub persistence_bytes: u64,
    pub quick_format: bool,
    /// "Add fixes for old BIOSes" and upstream's "disable Rufus MBR" setting.
    /// Older desktops omit it, which means no fixes and the Rufus MBR.
    #[serde(default)]
    pub bios: BiosBootOptions,
    /// The label as typed, before it was shortened for the file system. When
    /// set, the engine adds an `autorun.inf` and an `autorun.ico` that give the
    /// volume this label and the Rufus icon, unless the volume already has an
    /// `autorun.inf`: upstream's "Create extended label and icon files".
    #[serde(default)]
    pub extended_label: Option<String>,
}

/// Longest extended label: upstream's 128-character buffer, less its NUL.
pub const MAX_EXTENDED_LABEL_CHARS: usize = 127;

impl FormatSpec {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if let Some(label) = &self.extended_label {
            // The label becomes a line of an INF file, so a line break would
            // let it add keys of its own.
            if label.chars().count() > MAX_EXTENDED_LABEL_CHARS
                || label.chars().any(char::is_control)
            {
                return Err(ProtocolError::InvalidRequest(
                    "invalid extended label".into(),
                ));
            }
            // Windows reads autorun.inf; upstream turns the option off for
            // the file systems it cannot use on, as these.
            if matches!(
                self.filesystem,
                FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 | FileSystem::Refs
            ) {
                return Err(ProtocolError::InvalidRequest(
                    "extended label files need a FAT, exFAT, NTFS, or UDF volume".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Longest local account name accepted, as upstream's `MAX_USERNAME_LENGTH`.
pub const MAX_USERNAME_CHARS: usize = 128;
/// Longest regional value; real ones are a few dozen characters.
pub const MAX_REGIONAL_CHARS: usize = 96;

/// The Windows User Experience dialog's choices. The helper turns them into
/// an answer file, so only typed values cross the boundary, never XML.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WindowsCustomization {
    /// Remove the 4 GB+ RAM, Secure Boot, and TPM 2.0 requirements.
    pub bypass_requirements: bool,
    /// Remove the requirement for an online Microsoft account.
    pub no_online_account: bool,
    /// Create a local account with this name and an empty password.
    pub local_account: Option<String>,
    /// Copy this computer's keyboard, locale, and time zone.
    pub regional: Option<RegionalSettings>,
    /// Answer "no" to the data collection questions.
    pub no_data_collection: bool,
    /// Disable BitLocker automatic device encryption.
    pub disable_bitlocker: bool,
    /// Don't force Copilot, OneDrive, Outlook, Fast Startup, and so on.
    pub quality_of_life: bool,
    /// Replace the media's UEFI boot files with the 'Windows UEFI CA 2023'
    /// signed ones that `sources/boot.wim` carries.
    #[serde(default)]
    pub use_ca2023_bootloaders: bool,
    /// Copy SkuSiPolicy.p7b to the ESP on first logon (KB5042562).
    pub apply_skusipolicy: bool,
    /// Erase the first disk and install this image index without asking.
    pub silent_install_index: Option<u32>,
    /// Restrict Windows to S Mode.
    pub force_s_mode: bool,
}

/// Answer-file regional values, already in Windows' notation.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RegionalSettings {
    /// `InputLocale`, such as `0409:00000409` or `en-US`.
    pub input_locale: String,
    pub system_locale: String,
    pub user_locale: String,
    pub ui_language: String,
    /// A Windows time zone name such as `W. Europe Standard Time`.
    pub time_zone: Option<String>,
}

impl WindowsCustomization {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self) -> Result<(), ProtocolError> {
        if let Some(name) = &self.local_account {
            if name.trim().is_empty()
                || name.chars().count() > MAX_USERNAME_CHARS
                || name.chars().any(char::is_control)
            {
                return Err(ProtocolError::InvalidRequest(
                    "invalid local account name".into(),
                ));
            }
        }
        if let Some(regional) = &self.regional {
            let locale = |value: &str| {
                !value.is_empty()
                    && value.len() <= MAX_REGIONAL_CHARS
                    && value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ':' | ';' | '_'))
            };
            let zone = |value: &str| {
                !value.is_empty()
                    && value.len() <= MAX_REGIONAL_CHARS
                    && value.chars().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '+' | '-' | '(' | ')')
                    })
            };
            if ![
                &regional.input_locale,
                &regional.system_locale,
                &regional.user_locale,
                &regional.ui_language,
            ]
            .iter()
            .all(|value| locale(value))
                || regional
                    .time_zone
                    .as_deref()
                    .is_some_and(|value| !zone(value))
            {
                return Err(ProtocolError::InvalidRequest(
                    "invalid regional settings".into(),
                ));
            }
        }
        if self.silent_install_index == Some(0) {
            return Err(ProtocolError::InvalidRequest(
                "Windows image indexes start at 1".into(),
            ));
        }
        Ok(())
    }
}

/// The DOS keyboard layout and code page for FreeDOS media, chosen by the
/// desktop from the system locale (upstream `SetDOSLocale`). The helper
/// renders `AUTOEXEC.BAT` and `CONFIG.SYS` from these typed values.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FreeDosOptions {
    /// A FreeDOS keyboard layout code such as `gr`.
    pub keyboard: String,
    /// A code page FreeDOS has a font for, such as 858.
    pub codepage: u16,
}

impl FreeDosOptions {
    pub fn from_locale(locale: &DosLocale) -> Self {
        Self {
            keyboard: locale.keyboard().to_owned(),
            codepage: locale.codepage(),
        }
    }

    /// The validated locale; only layouts and code pages the bundled
    /// FreeDOS files can load are accepted.
    pub fn locale(&self) -> Result<DosLocale, ProtocolError> {
        DosLocale::new(&self.keyboard, self.codepage)
            .map_err(|error| ProtocolError::InvalidRequest(error.to_string()))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum HelperOperation {
    /// Write an image (DD or ISO file-copy) after partitioning/formatting.
    WriteMedia {
        write_mode: WriteMode,
        source: SourceSpec,
        format: FormatSpec,
        verification: VerificationLevel,
        /// Test the whole device first, with these passes and patterns.
        bad_blocks: Option<BadBlockPasses>,
        install_bootloader: Option<String>,
        /// Windows User Experience choices for Windows installer media.
        #[serde(default)]
        windows_customization: Option<Box<WindowsCustomization>>,
        /// Runtime UEFI media validation (upstream's `uefi-md5sum`): write an
        /// `md5sum.txt` of every copied file and put the validation
        /// bootloaders in front of the image's own UEFI loaders. ISO
        /// file-copy media only.
        #[serde(default)]
        uefi_media_validation: bool,
    },
    /// Format only.
    FormatMedia {
        format: FormatSpec,
        /// Test the whole device first, with these passes and patterns.
        bad_blocks: Option<BadBlockPasses>,
        /// Make the volume boot FreeDOS with this keyboard and code page.
        #[serde(default)]
        freedos: Option<FreeDosOptions>,
    },
    /// Capture the device to a raw image file (user-owned path via fd in future).
    CaptureImage {
        output: PathBuf,
        kind: ImageSourceKind,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HelperRequest {
    pub protocol_version: u32,
    pub job_id: JobId,
    pub target: TargetIdentity,
    pub operation: HelperOperation,
    pub action_name: String,
}

impl HelperRequest {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.protocol_version != PROTOCOL_VERSION {
            return Err(ProtocolError::VersionMismatch {
                expected: PROTOCOL_VERSION,
                got: self.protocol_version,
            });
        }
        self.target
            .fingerprint
            .validate()
            .map_err(|msg| ProtocolError::InvalidRequest(msg.into()))?;
        if !self.target.node.is_absolute() {
            return Err(ProtocolError::InvalidRequest(
                "target node must be absolute".into(),
            ));
        }
        match &self.operation {
            HelperOperation::WriteMedia {
                write_mode,
                source,
                format,
                windows_customization,
                uefi_media_validation,
                ..
            } => {
                format.validate()?;
                // A disk image brings its own partitions and files.
                if *write_mode == WriteMode::DdImage && format.extended_label.is_some() {
                    return Err(ProtocolError::InvalidRequest(
                        "extended label files do not apply to a disk-image write".into(),
                    ));
                }
                if !source.path.is_absolute() {
                    return Err(ProtocolError::InvalidRequest(
                        "source path must be absolute".into(),
                    ));
                }
                if *uefi_media_validation && *write_mode != WriteMode::IsoFileCopy {
                    return Err(ProtocolError::InvalidRequest(
                        "UEFI media validation applies to ISO file-copy media only".into(),
                    ));
                }
                // A disk image brings its own boot code and partitions.
                if *write_mode == WriteMode::DdImage && format.bios.old_bios_fixes {
                    return Err(ProtocolError::InvalidRequest(
                        "the old-BIOS fixes do not apply to a disk image write".into(),
                    ));
                }
                format.validate_bios()?;
                if let Some(customization) = windows_customization {
                    customization.validate()?;
                }
            }
            HelperOperation::CaptureImage { output, .. } => {
                if !output.is_absolute() {
                    return Err(ProtocolError::InvalidRequest(
                        "output path must be absolute".into(),
                    ));
                }
            }
            HelperOperation::FormatMedia {
                format, freedos, ..
            } => {
                format.validate()?;
                match freedos {
                    Some(options) => {
                        options.locale()?;
                        if format.extended_label.is_some() {
                            return Err(ProtocolError::InvalidRequest(
                                "FreeDOS media does not support extended label files".into(),
                            ));
                        }
                        if format.scheme != PartitionScheme::Mbr
                            || format.boot_mode != BootMode::Bios
                            || !matches!(format.filesystem, FileSystem::Fat | FileSystem::Fat32)
                        {
                            return Err(ProtocolError::InvalidRequest(
                                "FreeDOS media needs MBR, BIOS, and FAT16 or FAT32".into(),
                            ));
                        }
                        // FreeDOS media is bootable on an MBR disk, so upstream
                        // enables the old-BIOS fixes for it.
                        format.validate_bios()?;
                    }
                    // Upstream disables the fixes for "Non bootable".
                    None if format.bios.old_bios_fixes => {
                        return Err(ProtocolError::InvalidRequest(
                            "the old-BIOS fixes need bootable media".into(),
                        ));
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }
}

impl FormatSpec {
    /// The old-BIOS fixes only make sense where a BIOS boots an MBR disk
    /// (upstream `EnableOldBiosFixes`).
    pub fn validate_bios(&self) -> Result<(), ProtocolError> {
        self.bios
            .validate(self.scheme, self.boot_mode)
            .map_err(ProtocolError::InvalidRequest)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum HelperEvent {
    Accepted {
        job_id: JobId,
    },
    Progress {
        job_id: JobId,
        stage: ProgressStage,
        unit: ProgressUnit,
        completed: u64,
        total: Option<u64>,
        bytes_per_second: Option<u64>,
        detail: Option<String>,
        cancellability: Cancellability,
    },
    Log {
        job_id: JobId,
        line: String,
    },
    Finished {
        job_id: JobId,
        result: HelperResult,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum HelperResult {
    Success,
    Cancelled { message: String },
    Failed { code: String, message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ClientMessage {
    Cancel { job_id: JobId },
}

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("protocol version mismatch: expected {expected}, got {got}")]
    VersionMismatch { expected: u32, got: u32 },
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("encode/decode error: {0}")]
    Codec(String),
    #[error("io error: {0}")]
    Io(String),
}

/// Encode a message as a single newline-delimited JSON object.
pub fn encode_line<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    let mut bytes = serde_json::to_vec(value).map_err(|e| ProtocolError::Codec(e.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(ProtocolError::Codec(
            "message exceeds protocol size limit".into(),
        ));
    }
    Ok(bytes)
}

/// Decode a single newline-terminated JSON object.
pub fn decode_line<T: for<'de> Deserialize<'de>>(line: &[u8]) -> Result<T, ProtocolError> {
    if line.len() > MAX_MESSAGE_BYTES {
        return Err(ProtocolError::Codec(
            "message exceeds protocol size limit".into(),
        ));
    }
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    serde_json::from_slice(trimmed).map_err(|e| ProtocolError::Codec(e.to_string()))
}

// Serde support for core types used on the wire.
// These mirror definitions so the protocol crate can serialize without
// requiring every consumer to enable core's serde feature for local types.

mod serde_impls {
    use super::*;
    use serde::{Deserialize, Serialize};

    // Re-export through wrapper if needed later.
    #[allow(dead_code)]
    #[derive(Serialize, Deserialize)]
    struct DeviceNumberWire {
        major: u32,
        minor: u32,
    }

    impl From<DeviceNumber> for DeviceNumberWire {
        fn from(value: DeviceNumber) -> Self {
            Self {
                major: value.major,
                minor: value.minor,
            }
        }
    }
}

// Provide serde for rufust-core types via remote impls when feature is on.
// The core crate enables serde feature; we add derives there via cfg.

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_core::device::DeviceNumber;

    /// Unix fixture paths, made absolute on Windows too.
    fn test_path(unix: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(if cfg!(windows) {
            format!("C:{unix}")
        } else {
            unix.to_owned()
        })
    }

    use rufust_core::plan::{PartitionScheme, VerificationLevel, WriteMode};

    fn sample_request() -> HelperRequest {
        HelperRequest {
            protocol_version: PROTOCOL_VERSION,
            job_id: JobId::new(42),
            target: TargetIdentity {
                node: test_path("/dev/sdb"),
                fingerprint: DeviceFingerprint {
                    number: DeviceNumber::new(8, 16),
                    canonical_sysfs_path: test_path("/sys/devices/pci0000:00/usb"),
                    size_bytes: 32_000_000_000,
                    logical_block_size: 512,
                    serial: Some("SN123".into()),
                    wwn: None,
                },
                display_name: "SanDisk Ultra".into(),
                model: "Ultra".into(),
                serial: "SN123".into(),
            },
            operation: HelperOperation::WriteMedia {
                write_mode: WriteMode::DdImage,
                source: SourceSpec {
                    path: test_path("/home/user/image.iso"),
                    kind: ImageSourceKind::Iso,
                    size_bytes: 700_000_000,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: FormatSpec {
                    scheme: PartitionScheme::Gpt,
                    boot_mode: BootMode::Uefi,
                    filesystem: FileSystem::Fat32,
                    label: "RUFUST".into(),
                    cluster_size: None,
                    persistence_bytes: 0,
                    quick_format: true,
                    bios: BiosBootOptions::default(),
                    extended_label: None,
                },
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
            action_name: "Write image".into(),
        }
    }

    /// A Windows-style file-copy request for an MBR disk a BIOS boots.
    fn file_copy_request(bios: BiosBootOptions) -> HelperRequest {
        let mut req = sample_request();
        if let HelperOperation::WriteMedia {
            write_mode, format, ..
        } = &mut req.operation
        {
            *write_mode = WriteMode::IsoFileCopy;
            format.scheme = PartitionScheme::Mbr;
            format.boot_mode = BootMode::Dual;
            format.filesystem = FileSystem::Ntfs;
            format.bios = bios;
        }
        req
    }

    #[test]
    fn bios_options_round_trip_and_older_requests_still_decode() {
        let options = BiosBootOptions {
            old_bios_fixes: true,
            disable_rufus_mbr: true,
        };
        let req = file_copy_request(options);
        let bytes = encode_line(&req).expect("encode");
        let json = String::from_utf8(bytes.clone()).expect("UTF-8");
        assert!(
            json.contains("\"bios\":{\"old_bios_fixes\":true,\"disable_rufus_mbr\":true}"),
            "{json}"
        );
        let decoded: HelperRequest = decode_line(&bytes).expect("decode");
        assert_eq!(decoded, req);
        assert!(decoded.validate().is_ok());

        // A request from a desktop that predates the options has no field:
        // no fixes, and upstream's default of the Rufus MBR.
        let older = file_copy_request(BiosBootOptions::default());
        let json = String::from_utf8(encode_line(&older).expect("encode"))
            .expect("UTF-8")
            .replace(
                ",\"bios\":{\"old_bios_fixes\":false,\"disable_rufus_mbr\":false}",
                "",
            );
        assert!(!json.contains("bios"), "{json}");
        let decoded: HelperRequest = decode_line(json.as_bytes()).expect("decode");
        assert_eq!(decoded, older);
        assert!(!decoded_options(&decoded).disable_rufus_mbr);
        // Either field alone decodes, the other keeping its default.
        let partial = json.replace(
            "\"quick_format\":true",
            "\"quick_format\":true,\"bios\":{\"disable_rufus_mbr\":true}",
        );
        let decoded: HelperRequest = decode_line(partial.as_bytes()).expect("decode");
        assert_eq!(
            decoded_options(&decoded),
            BiosBootOptions {
                old_bios_fixes: false,
                disable_rufus_mbr: true,
            }
        );
        // Anything that is not a flag does not decode.
        let tampered = partial.replace(
            "\"disable_rufus_mbr\":true",
            "\"disable_rufus_mbr\":\"0x81\"",
        );
        assert!(decode_line::<HelperRequest>(tampered.as_bytes()).is_err());
    }

    fn decoded_options(req: &HelperRequest) -> BiosBootOptions {
        match &req.operation {
            HelperOperation::WriteMedia { format, .. } => format.bios,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn old_bios_fixes_are_refused_where_nothing_can_use_them() {
        let fixes = BiosBootOptions {
            old_bios_fixes: true,
            disable_rufus_mbr: false,
        };
        assert!(file_copy_request(fixes).validate().is_ok());
        // GPT, UEFI-only and non-bootable media have no BIOS to fix.
        for (scheme, mode) in [
            (PartitionScheme::Gpt, BootMode::Dual),
            (PartitionScheme::SuperFloppy, BootMode::Bios),
            (PartitionScheme::Mbr, BootMode::Uefi),
            (PartitionScheme::Mbr, BootMode::NonBootable),
        ] {
            let mut req = file_copy_request(fixes);
            if let HelperOperation::WriteMedia { format, .. } = &mut req.operation {
                format.scheme = scheme;
                format.boot_mode = mode;
            }
            assert!(req.validate().is_err(), "{scheme:?} {mode:?}");
        }
        // A disk image brings its own partitions.
        let mut req = file_copy_request(fixes);
        if let HelperOperation::WriteMedia { write_mode, .. } = &mut req.operation {
            *write_mode = WriteMode::DdImage;
        }
        assert!(req.validate().is_err());
        // Format-only media is not bootable.
        let mut req = file_copy_request(fixes);
        if let HelperOperation::WriteMedia { format, .. } = req.operation.clone() {
            req.operation = HelperOperation::FormatMedia {
                format,
                bad_blocks: None,
                freedos: None,
            };
        }
        assert!(req.validate().is_err());
    }

    #[test]
    fn the_rufus_mbr_setting_rides_along_with_any_request() {
        // Upstream's flag is global, so a desktop that disabled the Rufus MBR
        // sends it with GPT media and plain formats too; it changes nothing there.
        let disabled = BiosBootOptions {
            old_bios_fixes: false,
            disable_rufus_mbr: true,
        };
        assert!(file_copy_request(disabled).validate().is_ok());
        let mut req = file_copy_request(disabled);
        if let HelperOperation::WriteMedia {
            write_mode, format, ..
        } = &mut req.operation
        {
            *write_mode = WriteMode::DdImage;
            format.scheme = PartitionScheme::Gpt;
            format.boot_mode = BootMode::Uefi;
        }
        assert!(req.validate().is_ok());
        let mut req = file_copy_request(disabled);
        if let HelperOperation::WriteMedia { format, .. } = req.operation.clone() {
            req.operation = HelperOperation::FormatMedia {
                format: FormatSpec {
                    boot_mode: BootMode::NonBootable,
                    ..format
                },
                bad_blocks: None,
                freedos: None,
            };
        }
        assert!(req.validate().is_ok(), "plain formats accept the setting");
    }

    #[test]
    fn roundtrip_request() {
        let req = sample_request();
        let bytes = encode_line(&req).expect("encode sample request");
        let decoded: HelperRequest = decode_line(&bytes).expect("decode sample request");
        assert_eq!(req, decoded);
        assert!(decoded.validate().is_ok());
    }

    #[test]
    fn windows_customization_round_trips_and_rejects_markup() {
        let mut req = sample_request();
        let customization = WindowsCustomization {
            bypass_requirements: true,
            local_account: Some("Ana María".into()),
            regional: Some(RegionalSettings {
                input_locale: "0409:00000409".into(),
                system_locale: "en-PH".into(),
                user_locale: "fil-PH".into(),
                ui_language: "en-US".into(),
                time_zone: Some("Singapore Standard Time".into()),
            }),
            silent_install_index: Some(6),
            ..WindowsCustomization::default()
        };
        if let HelperOperation::WriteMedia {
            windows_customization,
            ..
        } = &mut req.operation
        {
            *windows_customization = Some(Box::new(customization.clone()));
        }
        let decoded: HelperRequest =
            decode_line(&encode_line(&req).expect("encode")).expect("decode");
        assert_eq!(decoded, req);
        assert!(decoded.validate().is_ok());

        let mut bad = customization.clone();
        bad.regional.as_mut().expect("regional").time_zone = Some("<x/>".into());
        assert!(bad.validate().is_err());
        let mut bad = customization.clone();
        bad.regional.as_mut().expect("regional").user_locale = "en-US\"><x".into();
        assert!(bad.validate().is_err());
        let mut bad = customization;
        bad.local_account = Some("a\nb".into());
        assert!(bad.validate().is_err());
    }

    #[test]
    fn uefi_media_validation_needs_file_copy_media_and_defaults_off() {
        let mut req = sample_request();
        let json = String::from_utf8(encode_line(&req).expect("encode")).expect("UTF-8");
        assert!(json.contains("\"uefi_media_validation\":false"));
        // An older sender that does not know the field still decodes.
        let older = json.replace(",\"uefi_media_validation\":false", "");
        assert!(!older.contains("uefi_media_validation"));
        let decoded: HelperRequest = decode_line(older.as_bytes()).expect("decode");
        assert_eq!(decoded, req);

        if let HelperOperation::WriteMedia {
            write_mode,
            uefi_media_validation,
            ..
        } = &mut req.operation
        {
            *uefi_media_validation = true;
            // The sample writes a raw image, which has no files to list.
            assert_eq!(*write_mode, WriteMode::DdImage);
        }
        assert!(req.validate().is_err());
        if let HelperOperation::WriteMedia { write_mode, .. } = &mut req.operation {
            *write_mode = WriteMode::IsoFileCopy;
        }
        let round: HelperRequest =
            decode_line(&encode_line(&req).expect("encode")).expect("decode");
        assert_eq!(round, req);
        assert!(round.validate().is_ok());
    }

    #[test]
    fn requests_without_customization_still_decode() {
        let mut json =
            String::from_utf8(encode_line(&sample_request()).expect("encode")).expect("UTF-8");
        json = json.replace(",\"windows_customization\":null", "");
        assert!(!json.contains("windows_customization"));
        let decoded: HelperRequest = decode_line(json.as_bytes()).expect("decode");
        assert_eq!(decoded, sample_request());
    }

    #[test]
    fn freedos_requests_carry_only_loadable_locales_and_bios_fat_layouts() {
        let mut req = sample_request();
        let format = FormatSpec {
            scheme: PartitionScheme::Mbr,
            boot_mode: BootMode::Bios,
            filesystem: FileSystem::Fat32,
            label: "FREEDOS".into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: BiosBootOptions::default(),
            extended_label: None,
        };
        req.operation = HelperOperation::FormatMedia {
            format: format.clone(),
            bad_blocks: None,
            freedos: Some(FreeDosOptions {
                keyboard: "gr".into(),
                codepage: 858,
            }),
        };
        let decoded: HelperRequest =
            decode_line(&encode_line(&req).expect("encode")).expect("decode");
        assert_eq!(decoded, req);
        assert!(decoded.validate().is_ok());

        let with = |keyboard: &str, codepage: u16, format: FormatSpec| {
            let mut req = req.clone();
            req.operation = HelperOperation::FormatMedia {
                format,
                bad_blocks: None,
                freedos: Some(FreeDosOptions {
                    keyboard: keyboard.into(),
                    codepage,
                }),
            };
            req.validate()
        };
        assert!(with("gr\r\n", 858, format.clone()).is_err());
        assert!(with("gr", 65001, format.clone()).is_err());
        assert!(with(
            "gr",
            858,
            FormatSpec {
                extended_label: Some("DOS".into()),
                ..format.clone()
            }
        )
        .is_err());
        for bad in [
            FormatSpec {
                scheme: PartitionScheme::Gpt,
                ..format.clone()
            },
            FormatSpec {
                boot_mode: BootMode::Dual,
                ..format.clone()
            },
            FormatSpec {
                filesystem: FileSystem::Ntfs,
                ..format.clone()
            },
        ] {
            assert!(with("us", 437, bad).is_err());
        }

        // Plain format requests from older desktops still decode.
        req.operation = HelperOperation::FormatMedia {
            format,
            bad_blocks: None,
            freedos: None,
        };
        let json = String::from_utf8(encode_line(&req).expect("encode"))
            .expect("UTF-8")
            .replace(",\"freedos\":null", "");
        assert!(!json.contains("freedos"));
        assert_eq!(
            decode_line::<HelperRequest>(json.as_bytes()).expect("decode"),
            req
        );
    }

    #[test]
    fn bad_block_passes_and_extended_label_round_trip() {
        let mut req = sample_request();
        if let HelperOperation::WriteMedia {
            write_mode,
            bad_blocks,
            format,
            ..
        } = &mut req.operation
        {
            *write_mode = WriteMode::IsoFileCopy;
            *bad_blocks = Some(BadBlockPasses::FourTlc);
            format.extended_label = Some("My stick – 日本語".into());
        }
        let bytes = encode_line(&req).expect("encode");
        let json = String::from_utf8(bytes.clone()).expect("UTF-8");
        assert!(json.contains("\"bad_blocks\":\"FourTlc\""), "{json}");
        let decoded: HelperRequest = decode_line(&bytes).expect("decode");
        assert_eq!(decoded, req);
        decoded.validate().expect("valid");

        // Only the listed choices exist.
        assert!(
            decode_line::<HelperRequest>(json.replace("FourTlc", "FiveHundred").as_bytes())
                .is_err()
        );
        assert!(
            decode_line::<HelperRequest>(json.replace("\"FourTlc\"", "true").as_bytes()).is_err()
        );
    }

    #[test]
    fn requests_without_an_extended_label_still_decode() {
        let json = String::from_utf8(encode_line(&sample_request()).expect("encode"))
            .expect("UTF-8")
            .replace(",\"extended_label\":null", "");
        assert!(!json.contains("extended_label"));
        let decoded: HelperRequest = decode_line(json.as_bytes()).expect("decode");
        assert_eq!(decoded, sample_request());
    }

    #[test]
    fn an_extended_label_cannot_add_inf_keys_or_grow_without_bound() {
        let check = |label: &str| {
            let mut req = sample_request();
            if let HelperOperation::WriteMedia {
                write_mode, format, ..
            } = &mut req.operation
            {
                *write_mode = WriteMode::IsoFileCopy;
                format.extended_label = Some(label.into());
            }
            req.validate()
        };
        assert!(check("").is_ok());
        assert!(check(&"ü".repeat(MAX_EXTENDED_LABEL_CHARS)).is_ok());
        assert!(check(&"ü".repeat(MAX_EXTENDED_LABEL_CHARS + 1)).is_err());
        for hostile in [
            "a\nopen = evil.exe",
            "a\r\nb",
            "tab\there",
            "nul\0",
            "\u{85}",
        ] {
            assert!(check(hostile).is_err(), "{hostile:?}");
        }
        // Format-only requests are checked too.
        let mut req = sample_request();
        let HelperOperation::WriteMedia { format, .. } = req.operation.clone() else {
            unreachable!("sample is a write")
        };
        let format_only = |format: FormatSpec| HelperOperation::FormatMedia {
            format,
            bad_blocks: None,
            freedos: None,
        };
        req.operation = format_only(FormatSpec {
            extended_label: Some("a\nb".into()),
            ..format.clone()
        });
        assert!(req.validate().is_err());
        req.operation = format_only(FormatSpec {
            extended_label: Some("Fine".into()),
            ..format.clone()
        });
        req.validate().expect("a format with an extended label");
    }

    #[test]
    fn an_extended_label_needs_a_file_system_windows_can_read_and_a_file_copy() {
        let mut req = sample_request();
        let HelperOperation::WriteMedia { format, .. } = req.operation.clone() else {
            unreachable!("sample is a write")
        };
        let format = FormatSpec {
            extended_label: Some("Label".into()),
            ..format
        };
        // A disk image brings its own partitions and files.
        assert!(req.validate().is_ok());
        if let HelperOperation::WriteMedia {
            format: slot,
            write_mode,
            ..
        } = &mut req.operation
        {
            *slot = format.clone();
            assert_eq!(*write_mode, WriteMode::DdImage);
        }
        assert!(req.validate().is_err());
        for filesystem in [
            FileSystem::Ext2,
            FileSystem::Ext3,
            FileSystem::Ext4,
            FileSystem::Refs,
        ] {
            req.operation = HelperOperation::FormatMedia {
                format: FormatSpec {
                    filesystem,
                    ..format.clone()
                },
                bad_blocks: None,
                freedos: None,
            };
            assert!(req.validate().is_err(), "{filesystem:?}");
        }
        for filesystem in [
            FileSystem::Fat,
            FileSystem::Fat32,
            FileSystem::ExFat,
            FileSystem::Ntfs,
            FileSystem::Udf,
        ] {
            req.operation = HelperOperation::FormatMedia {
                format: FormatSpec {
                    filesystem,
                    ..format.clone()
                },
                bad_blocks: None,
                freedos: None,
            };
            assert!(req.validate().is_ok(), "{filesystem:?}");
        }
    }

    #[test]
    fn rejects_wrong_version() {
        let mut req = sample_request();
        req.protocol_version = 0;
        assert!(matches!(
            req.validate(),
            Err(ProtocolError::VersionMismatch { .. })
        ));
    }

    #[test]
    fn rejects_oversized_messages_before_json_decode() {
        let oversized = vec![b' '; MAX_MESSAGE_BYTES + 1];
        let error = decode_line::<HelperRequest>(&oversized).expect_err("oversized input");
        assert!(error.to_string().contains("size limit"));
    }
}
