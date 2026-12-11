//! Immutable operation plans. Desktop validation is UX only; the helper revalidates.

use std::path::PathBuf;

use crate::device::DeviceFingerprint;
use crate::progress::JobId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PartitionScheme {
    Mbr,
    Gpt,
    SuperFloppy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BootMode {
    Bios,
    Uefi,
    Dual,
    NonBootable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FileSystem {
    Fat,
    Fat32,
    ExFat,
    Ntfs,
    Udf,
    Ext2,
    Ext3,
    Ext4,
    Refs,
}

impl FileSystem {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fat => "FAT",
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
            Self::Ntfs => "NTFS",
            Self::Udf => "UDF",
            Self::Ext2 => "ext2",
            Self::Ext3 => "ext3",
            Self::Ext4 => "ext4",
            Self::Refs => "ReFS",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "fat" | "fat12" | "fat16" => Some(Self::Fat),
            "fat32" | "vfat" => Some(Self::Fat32),
            "exfat" => Some(Self::ExFat),
            "ntfs" => Some(Self::Ntfs),
            "udf" => Some(Self::Udf),
            "ext2" => Some(Self::Ext2),
            "ext3" => Some(Self::Ext3),
            "ext4" => Some(Self::Ext4),
            "refs" => Some(Self::Refs),
            _ => None,
        }
    }

    /// Convert a proposed label into one this filesystem's formatter accepts,
    /// following upstream Rufus `ToValidLabel`: FAT-family labels drop
    /// reserved characters, replace non-ASCII with `_`, are uppercased, and
    /// keep 11 characters; other labels keep 32 characters (ext: 16 bytes).
    pub fn volume_label(self, label: &str) -> String {
        const FAT_RESERVED: &str = "*?,;:/\\|+=<>[]\"";
        let fat = matches!(self, Self::Fat | Self::Fat32 | Self::ExFat);
        let mut out = String::new();
        for c in label.chars() {
            if c == '\t' || c == '.' {
                out.push('_');
            } else if c.is_control() || (fat && FAT_RESERVED.contains(c)) {
                continue;
            } else if fat && !c.is_ascii() {
                out.push('_');
            } else if fat {
                out.push(c.to_ascii_uppercase());
            } else {
                out.push(c);
            }
        }
        let limit = if fat { 11 } else { 32 };
        let mut out: String = out.chars().take(limit).collect();
        if matches!(self, Self::Ext2 | Self::Ext3 | Self::Ext4) {
            while out.len() > 16 {
                out.pop();
            }
        }
        // A label that is mostly substitutes says nothing; use the default.
        let underscores = out.chars().filter(|&c| c == '_').count();
        if fat && out.chars().count() < 2 * underscores {
            return "RUFUST".into();
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WriteMode {
    /// Sector-for-sector image write (DD / ISOHybrid disk-image path).
    DdImage,
    /// File-copy ISO extraction with bootloader installation.
    IsoFileCopy,
    /// Format only (no image source).
    FormatOnly,
    /// FreeDOS system files on a FAT volume.
    FreeDos,
    /// Windows To Go apply path.
    WindowsToGo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImageSourceKind {
    None,
    Iso,
    IsoHybrid,
    Raw,
    CompressedRaw,
    Vhd,
    Vhdx,
    Wim,
    Esd,
    Ffu,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageSource {
    pub path: PathBuf,
    pub kind: ImageSourceKind,
    pub size_bytes: u64,
    pub decompressed_size_bytes: Option<u64>,
    pub sha256: Option<[u8; 32]>,
}

/// The BIOS options of upstream's drive properties and settings.
///
/// Both are about the boot code and partitions of bootable media on an MBR
/// disk that a BIOS boots (upstream `EnableOldBiosFixes`, `WriteMBR`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct BiosBootOptions {
    /// "Add fixes for old BIOSes (extra partition, align, etc.)": start the
    /// first partition two tracks in and add a one-track "BIOS Compatibility"
    /// partition (type 0xEA) at the end of the disk.
    pub old_bios_fixes: bool,
    /// Upstream's `SETTING_DISABLE_RUFUS_MBR` ("Use Rufus MBR" turned off with
    /// Alt-A): write the Windows 7 MBR instead of the Rufus MBR, which
    /// upstream uses by default (`use_rufus_mbr = TRUE`).
    pub disable_rufus_mbr: bool,
}

impl BiosBootOptions {
    /// Whether the old-BIOS fixes can take effect: bootable media that a BIOS
    /// boots from an MBR disk (upstream `EnableOldBiosFixes`).
    pub fn applies_to(scheme: PartitionScheme, boot_mode: BootMode) -> bool {
        scheme == PartitionScheme::Mbr && matches!(boot_mode, BootMode::Bios | BootMode::Dual)
    }

    /// The old-BIOS fixes are refused where nothing could use them. Disabling
    /// the Rufus MBR is a setting, not a choice about this media, so it is
    /// accepted anywhere and has no effect where no MBR boot code is written.
    pub fn validate(&self, scheme: PartitionScheme, boot_mode: BootMode) -> Result<(), String> {
        if self.old_bios_fixes && !Self::applies_to(scheme, boot_mode) {
            return Err("the old-BIOS fixes need an MBR disk that a BIOS boots".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartitionPlan {
    pub scheme: PartitionScheme,
    pub boot_mode: BootMode,
    pub filesystem: FileSystem,
    pub label: String,
    pub cluster_size: Option<u32>,
    /// Extra Linux persistence partition size in bytes (0 = none).
    pub persistence_bytes: u64,
    pub quick_format: bool,
    /// The old-BIOS fixes (off unless chosen) and the Rufus MBR setting.
    pub bios: BiosBootOptions,
}

/// The choices of upstream Rufus's number-of-passes list next to "Check device
/// for bad blocks" (`IDC_NB_PASSES`), with the test patterns of
/// `BADBLOCK_PATTERN_*` in upstream's `rufus.h`. A pass writes one pattern
/// over the whole device and reads it back; the NAND choices use four
/// patterns meant to expose flash that stores fewer levels per cell than it
/// claims.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum BadBlockPasses {
    /// One pass: 0x55 (upstream's default).
    #[default]
    One,
    /// Two passes: 0x55, 0xaa.
    Two,
    /// Four passes for SLC NAND: 0x00, 0xff, 0x55, 0xaa.
    FourSlc,
    /// Four passes for MLC NAND: 0x00, 0xff, 0x33, 0xcc.
    FourMlc,
    /// Four passes for TLC NAND: 0x00, 0xff, 0x1c71c7, 0xe38e38.
    FourTlc,
}

impl BadBlockPasses {
    /// Every choice, in the order upstream lists them.
    pub const ALL: [Self; 5] = [
        Self::One,
        Self::Two,
        Self::FourSlc,
        Self::FourMlc,
        Self::FourTlc,
    ];

    /// One pattern per pass, written over the device and then read back. A
    /// pattern is repeated big-endian without leading zero bytes, so
    /// `0x1c71c7` fills the device with `1c 71 c7 1c 71 c7 ...`.
    pub const fn patterns(self) -> &'static [u32] {
        match self {
            Self::One => &[0x55],
            Self::Two => &[0x55, 0xaa],
            Self::FourSlc => &[0x00, 0xff, 0x55, 0xaa],
            Self::FourMlc => &[0x00, 0xff, 0x33, 0xcc],
            Self::FourTlc => &[0x00, 0xff, 0x001c_71c7, 0x00e3_8e38],
        }
    }

    pub const fn passes(self) -> usize {
        self.patterns().len()
    }

    /// The list entry's text, as upstream's `MSG_034`, `MSG_035`, and `MSG_087`
    /// compose it.
    pub const fn label(self) -> &'static str {
        match self {
            Self::One => "1 pass",
            Self::Two => "2 passes",
            Self::FourSlc => "4 passes for SLC NAND",
            Self::FourMlc => "4 passes for MLC NAND",
            Self::FourTlc => "4 passes for TLC NAND",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|choice| choice.label() == label)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum VerificationLevel {
    None,
    SizeOnly,
    FullReadback,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PlanStep {
    Authorize,
    InhibitAutomount,
    UnmountTarget,
    DisableSwap,
    BadBlocksCheck,
    WipeLeadingSectors {
        bytes: u64,
    },
    CreatePartitionTable {
        scheme: PartitionScheme,
    },
    CreatePartitions,
    Format {
        filesystem: FileSystem,
        label: String,
    },
    WriteImage {
        mode: WriteMode,
    },
    ExtractIsoFiles,
    InstallBootloader {
        name: String,
    },
    CreatePersistence {
        size_bytes: u64,
    },
    ApplyWindowsCustomization,
    Sync,
    Verify {
        level: VerificationLevel,
    },
    RereadPartitionTable,
    Eject,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct OperationPlan {
    pub job_id: JobId,
    pub target_node: PathBuf,
    pub target_fingerprint: DeviceFingerprint,
    pub source: Option<ImageSource>,
    pub partition: PartitionPlan,
    pub write_mode: WriteMode,
    pub verification: VerificationLevel,
    pub steps: Vec<PlanStep>,
    /// User-visible action name used in confirmations.
    pub action_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanError {
    InvalidDevice(&'static str),
    IncompatibleOptions(String),
    UnavailableCapability(String),
    SourceMissing,
    SourceTooLarge,
    LabelInvalid(String),
    ArithmeticOverflow,
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDevice(msg) => write!(f, "invalid device: {msg}"),
            Self::IncompatibleOptions(msg) => write!(f, "incompatible options: {msg}"),
            Self::UnavailableCapability(msg) => write!(f, "unavailable: {msg}"),
            Self::SourceMissing => write!(f, "no image source selected"),
            Self::SourceTooLarge => write!(f, "image is larger than the target device"),
            Self::LabelInvalid(msg) => write!(f, "invalid volume label: {msg}"),
            Self::ArithmeticOverflow => write!(f, "size arithmetic overflow"),
        }
    }
}

impl std::error::Error for PlanError {}

impl OperationPlan {
    pub fn validate(&self) -> Result<(), PlanError> {
        self.target_fingerprint
            .validate()
            .map_err(PlanError::InvalidDevice)?;
        if self.steps.is_empty() {
            return Err(PlanError::IncompatibleOptions(
                "operation plan has no steps".into(),
            ));
        }
        if self.partition.label.chars().count() > 32 {
            return Err(PlanError::LabelInvalid(
                "label must be 32 characters or fewer".into(),
            ));
        }
        if self.partition.filesystem == FileSystem::Refs {
            return Err(PlanError::UnavailableCapability(
                "ReFS creation is not available on Linux".into(),
            ));
        }
        if matches!(
            self.write_mode,
            WriteMode::DdImage | WriteMode::IsoFileCopy | WriteMode::WindowsToGo
        ) && self.source.is_none()
        {
            return Err(PlanError::SourceMissing);
        }
        if let Some(source) = &self.source {
            if matches!(source.kind, ImageSourceKind::Vhd | ImageSourceKind::Vhdx)
                && !source
                    .decompressed_size_bytes
                    .is_some_and(|size| size > 0 && size % 512 == 0)
            {
                return Err(PlanError::IncompatibleOptions(
                    "inspect a valid VHD/VHDX disk capacity before planning a write".into(),
                ));
            }
            let needed = source.decompressed_size_bytes.unwrap_or(source.size_bytes);
            if needed > self.target_fingerprint.size_bytes {
                return Err(PlanError::SourceTooLarge);
            }
        }
        self.partition
            .bios
            .validate(self.partition.scheme, self.partition.boot_mode)
            .map_err(PlanError::IncompatibleOptions)?;
        // A disk image or a plain format brings its own partitions.
        if self.partition.bios.old_bios_fixes
            && matches!(self.write_mode, WriteMode::DdImage | WriteMode::FormatOnly)
        {
            return Err(PlanError::IncompatibleOptions(
                "the old-BIOS fixes need bootable media with partitions of its own".into(),
            ));
        }
        if self.partition.persistence_bytes > 0 {
            let remaining = self
                .target_fingerprint
                .size_bytes
                .checked_sub(
                    self.source
                        .as_ref()
                        .map(|s| s.decompressed_size_bytes.unwrap_or(s.size_bytes))
                        .unwrap_or(0),
                )
                .ok_or(PlanError::ArithmeticOverflow)?;
            if self.partition.persistence_bytes > remaining {
                return Err(PlanError::IncompatibleOptions(
                    "persistence size exceeds free capacity".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Build a default step sequence from high-level options.
pub fn build_steps(
    write_mode: WriteMode,
    partition: &PartitionPlan,
    verification: VerificationLevel,
    bad_blocks: bool,
) -> Vec<PlanStep> {
    let mut steps = vec![
        PlanStep::Authorize,
        PlanStep::InhibitAutomount,
        PlanStep::UnmountTarget,
        PlanStep::DisableSwap,
    ];
    if bad_blocks {
        steps.push(PlanStep::BadBlocksCheck);
    }
    steps.push(PlanStep::WipeLeadingSectors {
        bytes: 8 * 1024 * 1024,
    });
    steps.push(PlanStep::CreatePartitionTable {
        scheme: partition.scheme,
    });
    steps.push(PlanStep::CreatePartitions);
    steps.push(PlanStep::Format {
        filesystem: partition.filesystem,
        label: partition.label.clone(),
    });
    match write_mode {
        WriteMode::DdImage => steps.push(PlanStep::WriteImage { mode: write_mode }),
        WriteMode::IsoFileCopy => {
            steps.push(PlanStep::ExtractIsoFiles);
            steps.push(PlanStep::InstallBootloader {
                name: "auto".into(),
            });
        }
        WriteMode::FormatOnly => {}
        WriteMode::FreeDos => {
            steps.push(PlanStep::InstallBootloader {
                name: "freedos".into(),
            });
        }
        WriteMode::WindowsToGo => {
            steps.push(PlanStep::WriteImage { mode: write_mode });
            steps.push(PlanStep::ApplyWindowsCustomization);
        }
    }
    if partition.persistence_bytes > 0 {
        steps.push(PlanStep::CreatePersistence {
            size_bytes: partition.persistence_bytes,
        });
    }
    steps.push(PlanStep::Sync);
    if verification != VerificationLevel::None {
        steps.push(PlanStep::Verify {
            level: verification,
        });
    }
    steps.push(PlanStep::RereadPartitionTable);
    steps
}

#[cfg(test)]
mod tests {
    #[test]
    fn bad_block_choices_follow_upstream() {
        use super::BadBlockPasses::*;
        assert_eq!(BadBlockPasses::default(), One);
        let table: [(BadBlockPasses, &str, &[u32]); 5] = [
            (One, "1 pass", &[0x55]),
            (Two, "2 passes", &[0x55, 0xaa]),
            (FourSlc, "4 passes for SLC NAND", &[0x00, 0xff, 0x55, 0xaa]),
            (FourMlc, "4 passes for MLC NAND", &[0x00, 0xff, 0x33, 0xcc]),
            (
                FourTlc,
                "4 passes for TLC NAND",
                &[0x00, 0xff, 0x1c71c7, 0xe38e38],
            ),
        ];
        assert_eq!(table.map(|row| row.0), BadBlockPasses::ALL);
        for (choice, label, patterns) in table {
            assert_eq!(choice.label(), label);
            assert_eq!(choice.patterns(), patterns);
            assert_eq!(choice.passes(), patterns.len());
            assert_eq!(BadBlockPasses::from_label(label), Some(choice));
        }
        assert_eq!(BadBlockPasses::from_label("3 passes"), None);
    }

    #[test]
    fn volume_labels_fit_each_filesystem_like_upstream() {
        use super::FileSystem::*;
        let windows = "CCCOMA_X64FRE_EN-US_DV9";
        assert_eq!(Fat32.volume_label(windows), "CCCOMA_X64F");
        assert_eq!(ExFat.volume_label(windows), "CCCOMA_X64F");
        assert_eq!(Ntfs.volume_label(windows), windows);
        assert_eq!(Ext4.volume_label(windows), "CCCOMA_X64FRE_EN");
        assert_eq!(Fat32.volume_label("my usb"), "MY USB");
        assert_eq!(Ntfs.volume_label("my usb"), "my usb");
        assert_eq!(Fat32.volume_label("a*b?c.d"), "ABC_D");
        assert_eq!(Ntfs.volume_label("a*b?c.d"), "a*b?c_d");
        assert_eq!(Fat32.volume_label("ÄÖÜ"), "RUFUST");
        assert_eq!(Ntfs.volume_label(&"x".repeat(40)), "x".repeat(32));
        // ext labels are limited to 16 bytes without splitting a character.
        assert_eq!(Ext4.volume_label("ééééééééé"), "éééééééé");
        assert_eq!(Fat32.volume_label(""), "");
    }

    use super::*;
    use crate::device::{DeviceFingerprint, DeviceNumber};
    use crate::progress::JobId;

    /// Unix fixture paths, made absolute on Windows too.
    fn test_path(unix: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(if cfg!(windows) {
            format!("C:{unix}")
        } else {
            unix.to_owned()
        })
    }

    fn sample_plan() -> OperationPlan {
        OperationPlan {
            job_id: JobId::new(1),
            target_node: test_path("/dev/sdb"),
            target_fingerprint: DeviceFingerprint {
                number: DeviceNumber::new(8, 16),
                canonical_sysfs_path: test_path("/sys/devices/example"),
                size_bytes: 32 * 1024 * 1024 * 1024,
                logical_block_size: 512,
                serial: Some("ABC".into()),
                wwn: None,
            },
            source: Some(ImageSource {
                path: test_path("/tmp/test.iso"),
                kind: ImageSourceKind::Iso,
                size_bytes: 700 * 1024 * 1024,
                decompressed_size_bytes: None,
                sha256: None,
            }),
            partition: PartitionPlan {
                scheme: PartitionScheme::Gpt,
                boot_mode: BootMode::Uefi,
                filesystem: FileSystem::Fat32,
                label: "RUFUST".into(),
                cluster_size: None,
                persistence_bytes: 0,
                quick_format: true,
                bios: BiosBootOptions::default(),
            },
            write_mode: WriteMode::IsoFileCopy,
            verification: VerificationLevel::FullReadback,
            steps: build_steps(
                WriteMode::IsoFileCopy,
                &PartitionPlan {
                    scheme: PartitionScheme::Gpt,
                    boot_mode: BootMode::Uefi,
                    filesystem: FileSystem::Fat32,
                    label: "RUFUST".into(),
                    cluster_size: None,
                    persistence_bytes: 0,
                    quick_format: true,
                    bios: BiosBootOptions::default(),
                },
                VerificationLevel::FullReadback,
                false,
            ),
            action_name: "Write image".into(),
        }
    }

    #[test]
    fn valid_plan_passes() {
        assert!(sample_plan().validate().is_ok());
    }

    #[test]
    fn refs_is_rejected() {
        let mut plan = sample_plan();
        plan.partition.filesystem = FileSystem::Refs;
        assert!(matches!(
            plan.validate(),
            Err(PlanError::UnavailableCapability(_))
        ));
    }

    #[test]
    fn old_bios_fixes_need_an_mbr_disk_that_a_bios_boots() {
        let mut plan = sample_plan();
        plan.partition.bios = BiosBootOptions {
            old_bios_fixes: true,
            disable_rufus_mbr: false,
        };
        // GPT with UEFI: nothing for the fixes to change.
        assert!(matches!(
            plan.validate(),
            Err(PlanError::IncompatibleOptions(_))
        ));
        plan.partition.scheme = PartitionScheme::Mbr;
        plan.partition.boot_mode = BootMode::NonBootable;
        assert!(plan.validate().is_err());
        plan.partition.boot_mode = BootMode::Uefi;
        assert!(plan.validate().is_err());
        for mode in [BootMode::Bios, BootMode::Dual] {
            plan.partition.boot_mode = mode;
            assert!(plan.validate().is_ok());
        }
        // A disk image brings its own partitions.
        plan.write_mode = WriteMode::DdImage;
        assert!(plan.validate().is_err());
        // Without the fixes nothing is checked.
        plan.write_mode = WriteMode::IsoFileCopy;
        plan.partition.scheme = PartitionScheme::Gpt;
        plan.partition.boot_mode = BootMode::Uefi;
        plan.partition.bios = BiosBootOptions::default();
        assert!(plan.validate().is_ok());
    }

    #[test]
    fn disabling_the_rufus_mbr_is_a_setting_that_any_media_may_carry() {
        // Upstream's flag is global; it only matters where an MBR is written.
        let mut plan = sample_plan();
        plan.partition.bios.disable_rufus_mbr = true;
        assert!(plan.validate().is_ok());
        plan.write_mode = WriteMode::DdImage;
        assert!(plan.validate().is_ok());
        assert!(!BiosBootOptions::default().disable_rufus_mbr);
    }

    #[test]
    fn oversized_source_is_rejected() {
        let mut plan = sample_plan();
        if let Some(source) = plan.source.as_mut() {
            source.size_bytes = plan.target_fingerprint.size_bytes + 1;
        }
        assert_eq!(plan.validate(), Err(PlanError::SourceTooLarge));
    }

    #[test]
    fn virtual_disk_plan_requires_valid_decoded_capacity() {
        for kind in [ImageSourceKind::Vhd, ImageSourceKind::Vhdx] {
            let mut plan = sample_plan();
            let capacity = plan.target_fingerprint.size_bytes;
            for size in [None, Some(0), Some(513)] {
                let source = plan.source.as_mut().expect("source fixture");
                source.kind = kind;
                source.decompressed_size_bytes = size;
                assert!(matches!(
                    plan.validate(),
                    Err(PlanError::IncompatibleOptions(_))
                ));
            }
            plan.source
                .as_mut()
                .expect("source")
                .decompressed_size_bytes = Some(capacity + 512);
            assert_eq!(plan.validate(), Err(PlanError::SourceTooLarge));
            plan.source
                .as_mut()
                .expect("source")
                .decompressed_size_bytes = Some(capacity);
            assert!(plan.validate().is_ok());
        }
    }
}
