//! UI-facing application state and planning glue.

use std::path::PathBuf;

use rufust_core::capability::Capability;
use rufust_core::device::{BlockDevice, DeviceClass, DeviceFingerprint};
use rufust_core::plan::{
    build_steps, BadBlockPasses, BiosBootOptions, BootMode, FileSystem, ImageSource,
    ImageSourceKind, OperationPlan, PartitionPlan, PartitionScheme, PlanError, VerificationLevel,
    WriteMode,
};
use rufust_core::progress::{CancellationToken, JobId, ProgressStage};
use rufust_core::safety::{confirmation_message, SafetyPolicy, SafetySnapshot};
use rufust_helper_protocol::{
    FormatSpec, FreeDosOptions, HelperEvent, HelperOperation, HelperRequest, HelperResult,
    SourceSpec, TargetIdentity, WindowsCustomization, MAX_EXTENDED_LABEL_CHARS, PROTOCOL_VERSION,
};
use rufust_image::ImageReport;
use rufust_platform::{list_block_devices, probe_capabilities};

use crate::checksum::Checksums;
use crate::confirmation::{self, LinuxLoader};
use crate::helper_client::{detect_backend, Backend};
use crate::settings::{Settings, ThemePreference};
use crate::units::{SizeUnit, SpeedUnit};
use crate::wue::{self, WueOption};

pub const DEFAULT_VOLUME_LABEL: &str = "RUFUST";
/// The label proposed for FreeDOS media.
pub const FREEDOS_LABEL: &str = rufust_boot::freedos::DEFAULT_LABEL;
/// The only target system FreeDOS boots on.
const BIOS_TARGET: &str = "BIOS (CSM)";
/// The status line of an idle window.
const READY_LINE: &str = "Select a device and image, then Start.";
/// The Log window keeps this many of the newest lines.
const MAX_LOG_LINES: usize = 500;
/// Upstream's name for a whole-device filesystem without a partition table.
pub const SUPER_FLOPPY_LABEL: &str = "Super Floppy Disk";
/// What the destructive confirmation says about runtime UEFI media validation.
const UEFI_VALIDATION_SUMMARY: &str = "Runtime UEFI media validation: md5sum.txt is added and \
each UEFI boot loader is replaced by a validator that checks the files, then starts the original \
(kept as boot<arch>_original.efi).";
const REFS_UNAVAILABLE: &str = if cfg!(windows) {
    "ReFS creation is not available on Windows."
} else {
    "ReFS creation is unavailable on Linux."
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSelection {
    DiskOrIso,
    NonBootable,
    FreeDos,
    WindowsToGo,
}

impl BootSelection {
    pub fn label(self) -> &'static str {
        match self {
            Self::DiskOrIso => "Disk or ISO image",
            Self::NonBootable => "Non bootable",
            Self::FreeDos => "FreeDOS",
            Self::WindowsToGo => "Windows To Go",
        }
    }

    pub fn from_label(s: &str) -> Self {
        match s {
            "Non bootable" => Self::NonBootable,
            "FreeDOS" => Self::FreeDos,
            "Windows To Go" => Self::WindowsToGo,
            _ => Self::DiskOrIso,
        }
    }

    /// Whether this choice writes an image, so the Select button is shown.
    pub fn uses_image(self) -> bool {
        matches!(self, Self::DiskOrIso | Self::WindowsToGo)
    }
}

/// What the Windows User Experience dialog shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WuePrompt {
    pub options: Vec<WueOption>,
    pub selected: Vec<WueOption>,
    pub username: String,
    pub editions: Vec<String>,
    pub edition: usize,
}

pub struct AppState {
    pub devices: Vec<BlockDevice>,
    pub selected_device: Option<usize>,
    /// The selected drive, once it disappeared while others remained. Until
    /// it returns or the user picks a drive, none is selected: the write
    /// target never moves to another drive by itself.
    lost_device: Option<DeviceFingerprint>,
    pub boot_selection: BootSelection,
    pub image_path: Option<PathBuf>,
    pub image_report: Option<ImageReport>,
    pub image_summary: String,
    pub image_notes: String,
    pub image_inspecting: bool,
    pub close_after_inspection: bool,
    image_generation: u64,
    image_cancel: Option<CancellationToken>,
    pub checksums: Checksums,
    pub partition_scheme_label: String,
    pub target_system_label: String,
    pub filesystem_label: String,
    pub cluster_label: String,
    pub volume_label: String,
    /// Set once the user types a label; image selection then stops proposing one.
    pub volume_label_edited: bool,
    pub quick_format: bool,
    pub check_bad_blocks: bool,
    /// Passes and patterns of the bad-block test, as upstream's list.
    pub bad_block_passes: BadBlockPasses,
    /// "Create extended label and icon files", on at startup as upstream.
    pub extended_label: bool,
    pub verify_write: bool,
    pub list_usb_hdd: bool,
    pub list_fixed_disks: bool,
    /// "Add fixes for old BIOSes", as the user last set it. It only takes
    /// effect where [`AppState::old_bios_fixes_available`] holds.
    pub old_bios_fixes: bool,
    pub persistence_enabled: bool,
    pub persistence_gb: f64,
    pub persistence_max_gb: f64,
    pub can_start: bool,
    pub is_busy: bool,
    /// The user cancelled, and the worker has not reported its end yet.
    pub is_cancelling: bool,
    pub status_phase: String,
    pub status_operation: String,
    pub status_progress: f64,
    pub status_telemetry: String,
    last_sample: Option<crate::units::Sample>,
    pub settings: Settings,
    /// Accepted Windows User Experience choices for the next write.
    pub windows_customization: Option<WindowsCustomization>,
    /// Write the selected ISOHybrid in ISO (file copy) mode rather than DD
    /// mode, as chosen in upstream's "ISOHybrid image detected" dialog.
    pub hybrid_iso_mode: bool,
    pub status_tone: String,
    pub status_active: bool,
    pub status_line: String,
    pub log: Vec<String>,
    /// Changes with every line, so the window redraws only a log that grew.
    pub log_revision: i32,
    /// Oldest log lines `push_log` has discarded to keep the log bounded.
    log_dropped: usize,
    pub capability_hint: String,
    capabilities: rufust_core::capability::CapabilityReport,
    /// How writes run here, or why they cannot.
    pub backend: Result<Backend, String>,
}

impl AppState {
    pub fn new() -> Self {
        let capabilities = probe_capabilities();
        let mut s = Self {
            devices: Vec::new(),
            selected_device: None,
            lost_device: None,
            boot_selection: BootSelection::DiskOrIso,
            image_path: None,
            image_report: None,
            image_summary: "No image selected".into(),
            image_notes: String::new(),
            image_inspecting: false,
            close_after_inspection: false,
            image_generation: 0,
            image_cancel: None,
            checksums: Checksums::default(),
            partition_scheme_label: "GPT".into(),
            target_system_label: "UEFI (non CSM)".into(),
            filesystem_label: "FAT32".into(),
            cluster_label: "Default".into(),
            volume_label: DEFAULT_VOLUME_LABEL.into(),
            volume_label_edited: false,
            quick_format: true,
            check_bad_blocks: false,
            bad_block_passes: BadBlockPasses::default(),
            extended_label: true,
            verify_write: true,
            list_usb_hdd: false,
            list_fixed_disks: false,
            old_bios_fixes: false,
            persistence_enabled: false,
            persistence_gb: 0.0,
            persistence_max_gb: 0.0,
            can_start: false,
            is_busy: false,
            is_cancelling: false,
            status_phase: "READY".into(),
            status_operation: "Ready".into(),
            status_progress: 0.0,
            status_telemetry: String::new(),
            last_sample: None,
            settings: Settings::load(),
            windows_customization: None,
            hybrid_iso_mode: false,
            status_tone: "neutral".into(),
            status_active: false,
            status_line: READY_LINE.into(),
            log: vec![format!("Rufust {} ready.", env!("CARGO_PKG_VERSION"))],
            log_revision: 0,
            log_dropped: 0,
            capability_hint: String::new(),
            capabilities,
            backend: detect_backend(),
        };
        match &s.backend {
            Ok(backend) => s.push_log(format!("Disk access through {}.", backend.describe())),
            Err(reason) => s.push_log(reason.clone()),
        }
        s.refresh_devices();
        s.recompute();
        s
    }

    pub fn push_log(&mut self, line: String) {
        self.log.push(line);
        self.log_revision = self.log_revision.wrapping_add(1);
        if self.log.len() > MAX_LOG_LINES {
            let excess = self.log.len() - MAX_LOG_LINES;
            self.log.drain(0..excess);
            self.log_dropped += excess;
        }
    }

    /// Whether the Windows User Experience dialog offers the expert-only
    /// choices: while Advanced is open, or after Ctrl+Alt+E, as upstream's
    /// `ExpertMode`.
    pub fn expert(&self, advanced_open: bool) -> bool {
        advanced_open || self.settings.expert_mode
    }

    pub fn set_show_advanced(&mut self, show: bool) {
        self.settings.show_advanced = show;
        self.settings.save();
    }

    pub fn toggle_expert_mode(&mut self) -> bool {
        let on = self.settings.toggle_expert_mode();
        self.settings.save();
        on
    }

    /// Alt+A. Returns whether the Rufus MBR is used from now on.
    pub fn toggle_rufus_mbr(&mut self) -> bool {
        let on = self.settings.toggle_rufus_mbr();
        self.settings.save();
        on
    }

    pub fn toggle_persistent_log(&mut self) -> bool {
        let on = self.settings.toggle_persistent_log();
        self.settings.save();
        on
    }

    /// The window switched to `dark` by hand.
    pub fn remember_theme(&mut self, dark: bool) {
        self.settings
            .remember_theme(dark, crate::desktop::prefers_dark());
        self.settings.save();
    }

    /// The user picked a theme from the Theme list.
    pub fn choose_theme(&mut self, theme: ThemePreference) {
        self.settings.theme = theme;
        self.settings.save();
    }

    /// A dropped image is meant to be written, so the boot selection moves to
    /// an image choice if it is not on one, as picking it with Select would
    /// have required.
    pub fn prepare_for_dropped_image(&mut self) {
        if !self.boot_selection.uses_image() {
            self.select_boot(BootSelection::DiskOrIso);
            self.push_log(format!(
                "Boot selection changed to {} for the dropped image.",
                BootSelection::DiskOrIso.label()
            ));
        }
    }

    /// With the persistent log on, append this session's log to `rufust.log`
    /// beside the settings. Failing to write only loses the log.
    pub fn persist_session_log(&self) {
        if !self.settings.persistent_log {
            return;
        }
        let Some(dir) = crate::settings::directory() else {
            return;
        };
        if let Err(error) = crate::session_log::append_session(
            &dir,
            std::time::SystemTime::now(),
            self.log_dropped,
            &self.log,
        ) {
            eprintln!("Could not append to the persistent log: {error}");
        }
    }

    pub fn selected(&self) -> Option<&BlockDevice> {
        self.selected_device
            .and_then(|index| self.devices.get(index))
    }

    pub fn select_device(&mut self, idx: usize) {
        if idx < self.devices.len() {
            self.selected_device = Some(idx);
            self.clear_lost_device();
        }
        self.recompute();
    }

    fn clear_lost_device(&mut self) {
        // Withdraw the notice that the drive went missing.
        if self.lost_device.take().is_some() && self.status_phase == "READY" {
            self.status_line = READY_LINE.into();
        }
    }

    pub fn refresh_devices(&mut self) {
        // udisks2 may have started or stopped since the last scan.
        if self.backend.is_err() {
            self.backend = detect_backend();
        }
        let show_fixed = self.list_fixed_disks || self.list_usb_hdd;
        match list_block_devices(show_fixed) {
            Ok(mut devices) => {
                let policy = SafetyPolicy {
                    show_fixed_disks: self.list_fixed_disks,
                    show_usb_hard_disks: self.list_usb_hdd,
                };
                devices.retain(|d| {
                    if d.has_risk(rufust_core::device::DeviceRisk::ContainsRoot)
                        || d.has_risk(rufust_core::device::DeviceRisk::ContainsBoot)
                    {
                        return false;
                    }
                    if !self.list_fixed_disks && d.class == DeviceClass::Internal {
                        return false;
                    }
                    if !self.list_usb_hdd && d.class == DeviceClass::ExternalFixed {
                        return false;
                    }
                    policy.is_listed(d) || d.class == DeviceClass::Removable
                });
                // When only USB HDD flag is on, allow ExternalFixed.
                if self.list_usb_hdd {
                    // already handled
                }
                self.adopt_devices(devices);
                self.push_log(format!("Found {} candidate device(s).", self.devices.len()));
            }
            Err(e) => {
                // The drive may well still be there: look for it next time.
                if let Some(device) = self.selected() {
                    self.lost_device = Some(device.fingerprint.clone());
                }
                self.devices.clear();
                self.selected_device = None;
                self.push_log(format!("Device scan failed: {e}"));
            }
        }
        self.recompute();
    }

    /// Show a new list of drives. The selection follows its drive and is never
    /// handed to another one; only a list that starts out fresh, or refills
    /// after becoming empty, selects its first drive as upstream does.
    fn adopt_devices(&mut self, devices: Vec<BlockDevice>) {
        let previous = self
            .selected()
            .map(|device| (device.fingerprint.clone(), device.display_name.clone()));
        let wanted = previous
            .as_ref()
            .map(|(fingerprint, _)| fingerprint.clone())
            .or_else(|| self.lost_device.clone());
        self.selected_device = match &wanted {
            Some(fingerprint) => devices
                .iter()
                .position(|device| device.fingerprint.matches(fingerprint)),
            None => (!devices.is_empty()).then_some(0),
        };
        self.devices = devices;
        if self.selected_device.is_some() {
            self.clear_lost_device();
        } else if self.devices.is_empty() {
            self.lost_device = None;
        } else {
            self.lost_device = wanted;
        }
        if let (Some((_, name)), None) = (previous, self.selected_device) {
            let message = format!("{name} is no longer listed.");
            if self.status_phase == "READY" {
                self.status_line = if self.devices.is_empty() {
                    message.clone()
                } else {
                    format!("{message} Select the drive to use.")
                };
            }
            self.push_log(message);
        }
    }

    pub fn begin_image_inspection(&mut self, path: PathBuf) -> Option<(u64, CancellationToken)> {
        if self.is_busy || self.close_after_inspection {
            return None;
        }
        self.cancel_image_inspection();
        // Checksums of the previous image must not appear for this one.
        self.checksums.discard();
        self.image_generation = self.image_generation.wrapping_add(1);
        let cancel = CancellationToken::new();
        self.image_cancel = Some(cancel.clone());
        self.image_inspecting = true;
        self.image_path = Some(path);
        self.image_report = None;
        self.hybrid_iso_mode = false;
        self.image_summary = "Inspecting image…".into();
        self.image_notes.clear();
        self.recompute();
        Some((self.image_generation, cancel))
    }

    /// Start hashing the selected image: its path, the job's generation, and
    /// how to cancel it. `None` while a write, an inspection, or another
    /// checksum job runs, or without an image.
    pub fn begin_checksums(&mut self) -> Option<(PathBuf, u64, CancellationToken)> {
        if self.is_busy || self.image_inspecting {
            return None;
        }
        let path = self.image_path.clone()?;
        let (generation, cancel) = self.checksums.begin(&path)?;
        Some((path, generation, cancel))
    }

    /// Take a checksum job's message. A finished result also goes to the log;
    /// the status card belongs to disk operations and is left alone.
    pub fn update_checksums(&mut self, generation: u64, update: crate::checksum::Update) -> bool {
        let was_running = self.checksums.view.running;
        if !self.checksums.update(generation, update) {
            return false;
        }
        if was_running && !self.checksums.view.running {
            let view = &self.checksums.view;
            self.push_log(if view.error.is_empty() {
                // One line per digest reads well in the log.
                format!("Checksums: {}", view.text.replace("\n\n", "\n"))
            } else {
                format!("Checksum error: {}", view.error)
            });
        }
        true
    }

    pub fn cancel_image_inspection(&self) {
        if let Some(cancel) = &self.image_cancel {
            cancel.request();
        }
    }

    pub fn finish_image_inspection(
        &mut self,
        generation: u64,
        result: Result<ImageReport, rufust_image::ImageError>,
    ) -> bool {
        if generation != self.image_generation || !self.image_inspecting {
            return false;
        }
        self.image_inspecting = false;
        self.image_cancel = None;
        match result {
            Ok(report) => {
                self.image_summary = if let Some(expanded) = report.decompressed_size_bytes {
                    format!(
                        "{} · {} file · {} disk",
                        report.display_kind(),
                        rufust_image::format_size(report.size_bytes),
                        rufust_image::format_size(expanded)
                    )
                } else {
                    format!(
                        "{} · {}",
                        report.display_kind(),
                        rufust_image::format_size(report.size_bytes)
                    )
                };
                self.image_notes = report.notes.join(" ");
                // Like upstream Rufus, propose the image's own volume name
                // (some distros boot only from a USB carrying that label).
                if !self.volume_label_edited {
                    self.volume_label = report
                        .label_hint
                        .clone()
                        .unwrap_or_else(|| DEFAULT_VOLUME_LABEL.into());
                }
                if let Some(fs) = report.preferred_filesystem {
                    if self.filesystem_available(fs.as_str()) {
                        self.filesystem_label = fs.as_str().to_owned();
                    }
                }
                if report.windows_installer {
                    // Upstream's default for current Windows media.
                    self.partition_scheme_label = "GPT".into();
                    self.target_system_label = "UEFI (non CSM)".into();
                } else if report.linux.is_some() && report.has_bios {
                    // Upstream prefers MBR for images that boot from BIOS.
                    self.partition_scheme_label = "MBR".into();
                    self.target_system_label = if report.has_efi {
                        "BIOS or UEFI"
                    } else {
                        "BIOS (CSM)"
                    }
                    .into();
                } else if report.linux.is_some() {
                    self.partition_scheme_label = "GPT".into();
                    self.target_system_label = "UEFI (non CSM)".into();
                }
                self.persistence_enabled = report.persistence_supported
                    && self.capabilities.supports(Capability::LinuxPersistence);
                if self.persistence_enabled {
                    if let Some(dev) = self.selected() {
                        let free = dev.fingerprint.size_bytes.saturating_sub(report.size_bytes)
                            as f64
                            / (1024.0 * 1024.0 * 1024.0);
                        self.persistence_max_gb = free.max(0.0);
                    }
                }
                self.image_path = Some(report.path.clone());
                let mut windows_log = Vec::new();
                if let Some(windows) = &report.windows {
                    windows_log.push(format!(
                        "Windows version: {} (Build {}), {} edition(s)",
                        windows.major,
                        windows.build,
                        windows.editions.len()
                    ));
                    if windows.has_panther_unattend {
                        windows_log.push(
                            "NOTICE: A '/sources/$OEM$/$$/Panther/unattend.xml' was detected on the ISO. \
                             As a result, the 'Windows User Experience dialog' will not be displayed."
                                .into(),
                        );
                    }
                }
                self.image_report = Some(report);
                self.push_log(format!("Image: {}", self.image_summary));
                for line in windows_log {
                    self.push_log(line);
                }
            }
            Err(e) => {
                self.image_path = None;
                self.image_report = None;
                self.image_summary = "Failed to open image".into();
                self.image_notes = e.to_string();
                self.push_log(format!("Image error: {e}"));
            }
        }
        self.recompute();
        true
    }

    #[cfg(test)]
    pub fn set_image(&mut self, path: PathBuf) {
        let (generation, _) = self
            .begin_image_inspection(path.clone())
            .expect("begin image test");
        self.finish_image_inspection(generation, rufust_image::analyze(&path));
    }

    pub fn available_filesystems(&self) -> Vec<String> {
        // Upstream allows FAT16 ("FAT") and FAT32 for DOS media.
        let dos = self.boot_selection == BootSelection::FreeDos;
        let candidates = [
            (Capability::FormatFat, "FAT"),
            (Capability::FormatFat32, "FAT32"),
            (Capability::FormatExfat, "exFAT"),
            (Capability::FormatNtfs, "NTFS"),
            (Capability::FormatUdf, "UDF"),
            (Capability::FormatExt2, "ext2"),
            (Capability::FormatExt3, "ext3"),
            (Capability::FormatExt4, "ext4"),
            (Capability::FormatRefs, "ReFS"),
        ];
        candidates
            .into_iter()
            .filter(|(_, label)| !dos || matches!(*label, "FAT" | "FAT32"))
            .map(|(cap, label)| {
                if self.capabilities.supports(cap) {
                    label.to_owned()
                } else {
                    format!("{label} (unavailable)")
                }
            })
            .collect()
    }

    fn filesystem_available(&self, label: &str) -> bool {
        self.available_filesystems().iter().any(|f| f == label)
    }

    pub fn recompute(&mut self) {
        let mut hints = Vec::new();
        if self.filesystem_label.starts_with("ReFS") {
            hints.push(REFS_UNAVAILABLE.to_owned());
        }
        if self.boot_selection == BootSelection::WindowsToGo {
            hints.push(
                "Windows To Go is not available yet; raw-copying WIM/ESD files is not valid."
                    .to_owned(),
            );
        }
        if let Err(reason) = &self.backend {
            hints.push(reason.clone());
        }
        if let Some(reason) = self.operation_unavailable_reason() {
            hints.push(reason);
        }
        self.capability_hint = hints.join(" ");

        let has_device = self.selected().is_some();
        let needs_image = self.boot_selection.uses_image();
        let has_image = self.image_path.is_some();
        self.can_start = has_device
            && !self.is_busy
            && (!needs_image || has_image)
            && !self.filesystem_label.starts_with("ReFS")
            && self.backend.is_ok()
            && self.operation_unavailable_reason().is_none();

        if let Some(report) = &self.image_report {
            self.persistence_enabled = report.persistence_supported
                && self.boot_selection == BootSelection::DiskOrIso
                && self.capabilities.supports(Capability::LinuxPersistence);
        } else {
            self.persistence_enabled = false;
        }
    }

    fn operation_unavailable_reason(&self) -> Option<String> {
        if self.image_inspecting {
            return Some("Wait for image inspection to finish.".into());
        }
        let filesystem_name = self.filesystem_label.replace(" (unavailable)", "");
        let filesystem_capability = match filesystem_name.as_str() {
            "FAT" => Capability::FormatFat,
            "FAT32" => Capability::FormatFat32,
            "exFAT" => Capability::FormatExfat,
            "NTFS" => Capability::FormatNtfs,
            "UDF" => Capability::FormatUdf,
            "ext2" => Capability::FormatExt2,
            "ext3" => Capability::FormatExt3,
            "ext4" => Capability::FormatExt4,
            _ => Capability::FormatRefs,
        };
        if matches!(
            self.boot_selection,
            BootSelection::NonBootable | BootSelection::FreeDos
        ) && !self.capabilities.supports(filesystem_capability)
        {
            if filesystem_name == "ReFS" {
                return Some(REFS_UNAVAILABLE.into());
            }
            if cfg!(windows) {
                return Some(format!(
                    "{filesystem_name} creation is not available on Windows yet."
                ));
            }
            return Some(format!(
                "Install the formatter provider for {filesystem_name} to enable this option."
            ));
        }
        let own_bad_block_test = self
            .backend
            .as_ref()
            .is_ok_and(Backend::has_own_bad_block_test);
        if self.check_bad_blocks
            && !own_bad_block_test
            && !self.capabilities.supports(Capability::BadBlocksCheck)
        {
            return Some("Install badblocks from e2fsprogs to test the complete device.".into());
        }
        match self.boot_selection {
            BootSelection::FreeDos => return self.freedos_unavailable_reason(),
            BootSelection::WindowsToGo => {
                return Some(
                    "Windows To Go needs a tested wimlib, partition, BCD, and registry workflow."
                        .into(),
                );
            }
            BootSelection::NonBootable => return None,
            BootSelection::DiskOrIso => {}
        }

        match self.image_report.as_ref().map(|report| report.kind) {
            None => None,
            Some(ImageSourceKind::Raw) => None,
            Some(ImageSourceKind::IsoHybrid) => self
                .hybrid_iso_mode
                .then(|| self.file_copy_unavailable_reason())
                .flatten(),
            Some(ImageSourceKind::CompressedRaw) => {
                (!self.capabilities.supports(Capability::CompressedImageWrite))
                    .then(|| "Install the matching decompressor for this image.".into())
            }
            Some(ImageSourceKind::Iso) => self.file_copy_unavailable_reason(),
            Some(ImageSourceKind::Vhd | ImageSourceKind::Vhdx) => {
                (!self.capabilities.supports(Capability::VirtualDiskWrite)).then(|| {
                    "Install qemu-nbd, nbdinfo, and nbdcopy to write this virtual disk. Container bytes are never copied as a disk image.".into()
                })
            }
            Some(ImageSourceKind::Wim | ImageSourceKind::Esd) => Some(
                "WIM/ESD files require a Windows deployment workflow and cannot be raw-written."
                    .into(),
            ),
            Some(ImageSourceKind::Ffu) => {
                Some(if cfg!(windows) {
                    "FFU apply is not available yet.".into()
                } else {
                    "FFU apply is unavailable because Linux has no selected safe provider.".into()
                })
            }
            Some(ImageSourceKind::None) => Some("Select a supported disk image.".into()),
        }
    }

    /// Why the image cannot be written in ISO (file copy) mode with the
    /// selected options.
    fn file_copy_unavailable_reason(&self) -> Option<String> {
        let report = self.image_report.as_ref()?;
        if report.windows_installer {
            self.windows_media_unavailable_reason()
        } else {
            self.linux_media_unavailable_reason()
        }
    }

    /// Why a non-Windows ISO cannot become file-copy media, following the
    /// helper's own checks.
    fn linux_media_unavailable_reason(&self) -> Option<String> {
        let report = self.image_report.as_ref()?;
        let Some(linux) = &report.linux else {
            return Some(
                "The ISO file system could not be read, so this image cannot be copied file by file."
                    .into(),
            );
        };
        if !report.file_copy_capable() {
            return Some(match (&linux.dd_only, report.isohybrid) {
                (Some(reason), true) => reason.clone(),
                _ => "This ISO has no UEFI boot loader, Syslinux, or GRUB that Rufust can set up."
                    .into(),
            });
        }
        if let Ok(backend) = &self.backend {
            if !backend.supports_file_copy() {
                return Some(
                    "ISO file-copy media is created through the udisks2 disk service; install or start udisks2."
                        .into(),
                );
            }
        }
        let filesystem = self.parse_filesystem().ok()?;
        if !matches!(
            filesystem,
            FileSystem::Fat32 | FileSystem::Ntfs | FileSystem::ExFat
        ) {
            return Some("ISO file-copy media needs FAT32, NTFS, or exFAT.".into());
        }
        if filesystem == FileSystem::Fat32 && linux.has_4gb_file {
            return Some(
                "This image has a file larger than 4 GB, which FAT32 cannot store. Choose NTFS."
                    .into(),
            );
        }
        let scheme = self.parse_scheme();
        if scheme == PartitionScheme::SuperFloppy {
            return Some("ISO file-copy media needs the MBR or GPT partition scheme.".into());
        }
        let boot_mode = self.parse_boot_mode();
        let bios = matches!(boot_mode, BootMode::Bios | BootMode::Dual);
        let uefi = matches!(boot_mode, BootMode::Uefi | BootMode::Dual);
        if bios && scheme != PartitionScheme::Mbr {
            return Some("BIOS boot needs the MBR partition scheme.".into());
        }
        if uefi && !linux.uefi_bootable() {
            return Some("This image has no UEFI boot loader; choose BIOS (CSM).".into());
        }
        if bios {
            let sector = self
                .selected()
                .map_or(512, |dev| u64::from(dev.fingerprint.logical_block_size));
            if let Some(reason) = rufust_helper::bios_boot_unavailable(linux, filesystem, sector) {
                return Some(sentence(&reason));
            }
        }
        None
    }

    /// Why the selected options cannot build FreeDOS media. Upstream offers
    /// FreeDOS on MBR for BIOS with FAT16 or FAT32 only.
    fn freedos_unavailable_reason(&self) -> Option<String> {
        if !self.capabilities.supports(Capability::FreeDos) {
            return Some("Install dosfstools (mkfs.fat) to create FreeDOS media.".into());
        }
        if !matches!(
            self.parse_filesystem().ok(),
            Some(FileSystem::Fat | FileSystem::Fat32)
        ) {
            return Some("FreeDOS media needs FAT or FAT32.".into());
        }
        if self.parse_scheme() != PartitionScheme::Mbr || self.parse_boot_mode() != BootMode::Bios {
            return Some("FreeDOS boots from MBR through BIOS (CSM) only.".into());
        }
        let device = self.selected()?;
        if device.fingerprint.logical_block_size != 512 {
            return Some("FreeDOS needs a drive with 512-byte sectors.".into());
        }
        if device.fingerprint.size_bytes / 512 > u64::from(u32::MAX) {
            return Some("MBR cannot address a drive this large, and FreeDOS needs MBR.".into());
        }
        None
    }

    /// Upstream's "ISOHybrid image detected" choice, asked on Start when an
    /// ISOHybrid can also be written in ISO mode. `Err` carries why ISO
    /// mode is unavailable with the current options.
    pub fn hybrid_prompt(&self) -> Option<Result<(), String>> {
        if self.boot_selection != BootSelection::DiskOrIso {
            return None;
        }
        let report = self.image_report.as_ref()?;
        if report.kind != ImageSourceKind::IsoHybrid || !report.file_copy_capable() {
            return None;
        }
        Some(match self.file_copy_unavailable_reason() {
            Some(reason) => Err(reason),
            None => Ok(()),
        })
    }

    /// Target systems offered for the current boot selection.
    pub fn target_choices(&self) -> Vec<&'static str> {
        if self.boot_selection == BootSelection::FreeDos {
            vec![BIOS_TARGET]
        } else {
            vec!["BIOS or UEFI", "UEFI (non CSM)", BIOS_TARGET]
        }
    }

    /// Why the selected options cannot build Windows installer media.
    fn windows_media_unavailable_reason(&self) -> Option<String> {
        let report = self.image_report.as_ref()?;
        if !report.windows_installer {
            return self.linux_media_unavailable_reason();
        }
        if let Ok(backend) = &self.backend {
            if !backend.supports_file_copy() {
                return Some(
                    "Windows installer media is created through the udisks2 disk service; install or start udisks2."
                        .into(),
                );
            }
        }
        let filesystem = self.parse_filesystem().ok()?;
        if !matches!(
            filesystem,
            FileSystem::Ntfs | FileSystem::ExFat | FileSystem::Fat32
        ) {
            return Some("Windows installer media needs NTFS, exFAT, or FAT32.".into());
        }
        // A lone install.wim over 4 GB is split into .swm parts; anything
        // else FAT32 cannot hold blocks it, with the reason.
        if filesystem == FileSystem::Fat32 {
            if let Some(reason) = &report.fat32_blocker {
                return Some(reason.clone());
            }
        }
        let scheme = self.parse_scheme();
        if scheme == PartitionScheme::SuperFloppy {
            return Some("Windows installer media needs the MBR or GPT partition scheme.".into());
        }
        let boot_mode = self.parse_boot_mode();
        let bios = matches!(boot_mode, BootMode::Bios | BootMode::Dual);
        let uefi = matches!(boot_mode, BootMode::Uefi | BootMode::Dual);
        if bios && scheme != PartitionScheme::Mbr {
            return Some("BIOS boot needs the MBR partition scheme.".into());
        }
        if bios && filesystem == FileSystem::ExFat {
            return Some(
                "BIOS boot needs NTFS or FAT32; exFAT media boots through UEFI only.".into(),
            );
        }
        if bios && !report.has_bios {
            return Some("This image has no BIOS boot manager; choose UEFI (non CSM).".into());
        }
        if uefi && !report.has_efi {
            return Some("This image has no UEFI boot loader; choose BIOS (CSM).".into());
        }
        None
    }

    /// Partition schemes offered for the current boot selection. As upstream,
    /// a super floppy disk is a plain format only: bootable media needs a
    /// partition table.
    pub fn partition_choices(&self) -> Vec<&'static str> {
        if self.boot_selection == BootSelection::FreeDos {
            return vec!["MBR"];
        }
        let mut choices = vec!["MBR", "GPT"];
        if self.boot_selection == BootSelection::NonBootable {
            choices.push(SUPER_FLOPPY_LABEL);
        }
        choices
    }

    pub fn select_boot(&mut self, selection: BootSelection) {
        let leaving_dos =
            self.boot_selection == BootSelection::FreeDos && selection != BootSelection::FreeDos;
        self.boot_selection = selection;
        if selection == BootSelection::FreeDos {
            // Upstream: MBR for BIOS, FAT16 or FAT32 (FAT32 unless FAT is chosen).
            if !matches!(self.filesystem_label.as_str(), "FAT" | "FAT32") {
                self.filesystem_label = "FAT32".into();
            }
            if !self.volume_label_edited {
                self.volume_label = FREEDOS_LABEL.into();
            }
            self.partition_scheme_label = "MBR".into();
            self.target_system_label = BIOS_TARGET.into();
            self.recompute();
            return;
        }
        if leaving_dos {
            if !self.volume_label_edited {
                self.volume_label = self
                    .image_report
                    .as_ref()
                    .and_then(|report| report.label_hint.clone())
                    .unwrap_or_else(|| DEFAULT_VOLUME_LABEL.into());
            }
            // Back to the scheme's own target system.
            self.select_partition_scheme(&self.partition_scheme_label.clone());
            return;
        }
        if !self
            .partition_choices()
            .contains(&self.partition_scheme_label.as_str())
        {
            // Return to the startup default rather than an unexpected scheme.
            self.select_partition_scheme("GPT");
        } else {
            self.recompute();
        }
    }

    /// Keep the target system consistent with the scheme, as upstream does.
    pub fn select_partition_scheme(&mut self, label: &str) {
        self.partition_scheme_label = label.to_owned();
        let (has_bios, has_efi) = self
            .image_report
            .as_ref()
            .map_or((true, true), |report| (report.has_bios, report.has_efi));
        match self.parse_scheme() {
            PartitionScheme::Gpt => self.target_system_label = "UEFI (non CSM)".into(),
            PartitionScheme::Mbr if has_bios && has_efi => {
                self.target_system_label = "BIOS or UEFI".into()
            }
            PartitionScheme::Mbr if has_bios => self.target_system_label = "BIOS (CSM)".into(),
            _ => {}
        }
        self.recompute();
    }

    pub fn action_name(&self) -> &'static str {
        match self.boot_selection {
            BootSelection::NonBootable | BootSelection::FreeDos => "Format device",
            _ => "Write image",
        }
    }

    /// The Windows User Experience dialog for this Start, when upstream
    /// would show one: Windows 10 or later media written file by file.
    pub fn wue_prompt(&self, expert: bool) -> Option<WuePrompt> {
        if self.write_mode() != WriteMode::IsoFileCopy {
            return None;
        }
        let windows = self.image_report.as_ref()?.windows.as_ref()?;
        if !wue::applies(windows) {
            return None;
        }
        let options = wue::offered(windows, expert);
        let selected = options
            .iter()
            .copied()
            .filter(|option| self.settings.wue_options.contains(option))
            .collect();
        Some(WuePrompt {
            selected,
            editions: windows
                .editions
                .iter()
                .map(|edition| edition.display_name.clone())
                .collect(),
            edition: wue::default_edition(windows),
            username: wue::default_username(),
            options,
        })
    }

    /// Record the dialog's answer and remember the choices, keeping the
    /// remembered state of options this image did not offer, as upstream.
    pub fn accept_wue(
        &mut self,
        prompt: &WuePrompt,
        selection: &[WueOption],
        username: &str,
        edition: usize,
    ) {
        let Some(windows) = self
            .image_report
            .as_ref()
            .and_then(|report| report.windows.as_ref())
        else {
            return;
        };
        let regional = selection
            .contains(&WueOption::Regional)
            .then(|| crate::regional::current(&windows.languages));
        let edition_index = windows.editions.get(edition).map(|edition| edition.index);
        self.windows_customization = wue::customization(wue::Choices {
            selection,
            username,
            edition_index,
            regional,
        });
        self.settings
            .wue_options
            .retain(|option| !prompt.options.contains(option));
        self.settings.wue_options.extend(selection.iter().copied());
        self.settings.save();
    }

    /// The destructive confirmation for the current choices, or why the
    /// operation cannot start.
    pub fn build_confirm(&self) -> Result<String, String> {
        self.confirm_with(self.selected().and_then(rufust_platform::partition_count))
    }

    /// Whether Start can go on, without reading the drive.
    pub fn check_start(&self) -> Result<(), String> {
        self.confirm_with(None).map(drop)
    }

    /// `partitions` is how many the target has now; `None` when that could not
    /// be read.
    fn confirm_with(&self, partitions: Option<usize>) -> Result<String, String> {
        if self.image_inspecting {
            return Err("Wait for image inspection to finish.".into());
        }
        let dev = self.selected().ok_or("No device selected")?;
        let policy = SafetyPolicy {
            show_fixed_disks: self.list_fixed_disks,
            show_usb_hard_disks: self.list_usb_hdd,
        };
        let snapshot = SafetySnapshot {
            show_fixed_disks: self.list_fixed_disks,
            show_usb_hard_disks: self.list_usb_hdd,
            allow_zero_wipe: false,
            allow_fast_zero: false,
            allow_bad_blocks: self.check_bad_blocks,
            source_on_target: self.source_on_target(dev),
        };
        policy
            .evaluate_target(dev, &snapshot)
            .map_err(|e| e.to_string())?;

        // Also validate plan construction.
        let plan = self.build_plan().map_err(|e| e.to_string())?;

        let mut body = confirmation_message(
            self.action_name(),
            &dev.display_name,
            &dev.node.display().to_string(),
            &rufust_image::format_size(dev.fingerprint.size_bytes),
            dev.fingerprint.serial.as_deref(),
        );
        body.push_str("\n\n");
        body.push_str(&confirmation::existing_partitions(partitions));
        if let Some(source) = &plan.source {
            body.push_str("\n\n");
            body.push_str(&confirmation::source_details(source));
        }
        body.push_str("\n\n");
        body.push_str(&confirmation::media_details(&plan, self.linux_loader()));
        if plan.write_mode == WriteMode::FreeDos {
            body.push_str(&format!(
                "\n\nFreeDOS will be installed with a {}.",
                crate::regional::dos_locale().describe()
            ));
        }
        if let Some(customization) = self.request_customization(plan.write_mode) {
            body.push_str("\n\n");
            body.push_str(&wue::summary(customization));
        }
        if plan.partition.bios.old_bios_fixes {
            body.push_str(
                "\n\nFixes for old BIOSes: an extra hidden partition and an aligned layout.",
            );
        }
        if plan.write_mode == WriteMode::IsoFileCopy && self.uefi_validation_checked() {
            body.push_str("\n\n");
            body.push_str(UEFI_VALIDATION_SUMMARY);
        }
        // An unknown count has its own line above.
        for extra in policy.extra_confirmations(dev, &snapshot, partitions.unwrap_or(0)) {
            body.push_str("\n\n");
            body.push_str(extra);
        }
        if self.check_bad_blocks {
            body.push_str(&format!(
                "\nBad-block test: {}.",
                self.bad_block_passes.label()
            ));
        }
        Ok(body)
    }

    /// The BIOS loader of the selected image, as the helper picks it: the
    /// image's own for Linux, none for Windows media, which get an MBR of ours.
    fn linux_loader(&self) -> Option<LinuxLoader> {
        if self.boot_selection != BootSelection::DiskOrIso {
            return None;
        }
        let report = self.image_report.as_ref()?;
        if report.windows_installer {
            return None;
        }
        let linux = report.linux.as_ref()?;
        if linux.syslinux.is_some() {
            Some(LinuxLoader::Syslinux)
        } else {
            linux.grub2.as_ref().map(|_| LinuxLoader::Grub2)
        }
    }

    /// Upstream's `EnableUefiValidation`: runtime UEFI media validation
    /// applies to ISO file-copy media whose image has a UEFI boot loader
    /// (`IS_EFI_BOOTABLE`, which counts a FAT boot image), and not to
    /// Windows media that only boots BIOS. An ISOHybrid that can still be
    /// written in ISO mode keeps the option, as upstream does; Start asks.
    /// Windows To Go, raw images, DD-only images, and format-only never reach
    /// the file-copy mode.
    pub fn uefi_validation_available(&self) -> bool {
        self.boot_selection == BootSelection::DiskOrIso
            && self.iso_mode_possible()
            && self.file_copy_unavailable_reason().is_none()
            && self.image_report.as_ref().is_some_and(|report| {
                let uefi_bootable = report.has_efi
                    || report
                        .linux
                        .as_ref()
                        .is_some_and(rufust_image::linux::LinuxBoot::uefi_bootable);
                uefi_bootable
                    && !(report.windows_installer && self.parse_boot_mode() == BootMode::Bios)
            })
    }

    /// Whether the next write validates its media at boot: the stored choice,
    /// where it applies. Where it does not, the checkbox shows unchecked but
    /// the stored choice is kept, as upstream does.
    pub fn uefi_validation_checked(&self) -> bool {
        self.settings.uefi_media_validation && self.uefi_validation_available()
    }

    /// The user ticked or cleared the checkbox. Only a choice made while the
    /// option applies is stored.
    pub fn set_uefi_validation(&mut self, enabled: bool) {
        if self.uefi_validation_available() {
            self.settings.uefi_media_validation = enabled;
            self.settings.save();
        }
    }

    /// Whether "Create extended label and icon files" can apply: as upstream,
    /// not to ext2/3/4 (Windows cannot read them) and not to a disk image,
    /// which brings its own partitions and files. ReFS is never formatted, and
    /// FreeDOS media does not carry them yet.
    pub fn extended_label_applies(&self) -> bool {
        self.boot_selection != BootSelection::FreeDos
            && self.parse_filesystem().is_ok_and(|filesystem| {
                !matches!(
                    filesystem,
                    FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 | FileSystem::Refs
                )
            })
            && (self.write_mode() != WriteMode::DdImage || self.iso_mode_possible())
    }

    /// The line under the disabled checkbox where the other choices do not
    /// make the reason plain.
    pub fn extended_label_note(&self) -> &'static str {
        if self.boot_selection == BootSelection::FreeDos {
            "Extended label and icon files are not added to FreeDOS media."
        } else {
            ""
        }
    }

    /// Whether the image is, or may still become, ISO file-copy media: an
    /// ISOHybrid keeps the ISO-mode options until Start asks how to write it.
    fn iso_mode_possible(&self) -> bool {
        self.write_mode() == WriteMode::IsoFileCopy || self.hybrid_prompt().is_some()
    }

    /// Take the checkbox's value from the window. While the option does not
    /// apply the box shows unchecked and disabled, as upstream does, and the
    /// earlier choice is kept for when it applies again.
    pub fn read_extended_label(&mut self, checked: bool) {
        if self.extended_label_applies() {
            self.extended_label = checked;
        }
    }

    /// The label as typed, for the extended label files, when they are
    /// wanted: upstream writes what is in the label field, not the version
    /// shortened for the file system.
    fn extended_label_text(&self) -> Option<String> {
        let wanted = self.extended_label
            && self.extended_label_applies()
            && self.write_mode() != WriteMode::DdImage;
        wanted.then(|| {
            self.volume_label
                .chars()
                .filter(|c| !c.is_control())
                .take(MAX_EXTENDED_LABEL_CHARS)
                .collect()
        })
    }

    fn request_customization(&self, write_mode: WriteMode) -> Option<&WindowsCustomization> {
        (write_mode == WriteMode::IsoFileCopy)
            .then_some(self.windows_customization.as_ref())
            .flatten()
    }

    fn source_on_target(&self, dev: &BlockDevice) -> bool {
        let Some(path) = &self.image_path else {
            return false;
        };
        rufust_platform::path_is_on_block_device(path, dev)
    }

    fn parse_scheme(&self) -> PartitionScheme {
        match self.partition_scheme_label.as_str() {
            "MBR" => PartitionScheme::Mbr,
            SUPER_FLOPPY_LABEL => PartitionScheme::SuperFloppy,
            _ => PartitionScheme::Gpt,
        }
    }

    fn parse_boot_mode(&self) -> BootMode {
        match self.boot_selection {
            BootSelection::NonBootable => BootMode::NonBootable,
            _ => match self.target_system_label.as_str() {
                "BIOS (CSM)" => BootMode::Bios,
                "BIOS or UEFI" => BootMode::Dual,
                _ => BootMode::Uefi,
            },
        }
    }

    pub fn edit_volume_label(&mut self, label: &str) {
        self.volume_label = label.to_owned();
        self.volume_label_edited = !label.is_empty();
    }

    /// Explains when the chosen filesystem will store a shortened label.
    pub fn volume_label_note(&self) -> String {
        let Ok(filesystem) = self.parse_filesystem() else {
            return String::new();
        };
        let written = filesystem.volume_label(&self.volume_label);
        if written == self.volume_label {
            String::new()
        } else {
            format!(
                "{} will store this label as “{written}”.",
                filesystem.as_str()
            )
        }
    }

    fn parse_filesystem(&self) -> Result<FileSystem, PlanError> {
        let raw = self.filesystem_label.replace(" (unavailable)", "");
        FileSystem::parse(&raw).ok_or_else(|| {
            PlanError::IncompatibleOptions(format!("unknown filesystem {}", self.filesystem_label))
        })
    }

    fn parse_cluster_size(&self) -> Option<u32> {
        match self.cluster_label.as_str() {
            "512 bytes" => Some(512),
            "1024 bytes" => Some(1024),
            "2048 bytes" => Some(2048),
            "4096 bytes" => Some(4096),
            "8192 bytes" => Some(8192),
            "16 KB" => Some(16 * 1024),
            "32 KB" => Some(32 * 1024),
            "64 KB" => Some(64 * 1024),
            _ => None,
        }
    }

    /// Why "Add fixes for old BIOSes" is disabled now, or `None` where upstream
    /// enables it (`EnableOldBiosFixes`): bootable media on an MBR disk that a
    /// BIOS boots, never a disk image with its own boot code. Rufust makes two
    /// kinds of such media: FreeDOS (always MBR and BIOS) and Windows installers.
    pub fn old_bios_fixes_reason(&self) -> Option<&'static str> {
        if self.boot_selection == BootSelection::FreeDos {
            return self
                .freedos_unavailable_reason()
                .map(|_| "FreeDOS media cannot be made with these choices.");
        }
        if self.boot_selection != BootSelection::DiskOrIso {
            return Some("Needs bootable media made from an ISO image.");
        }
        // As upstream, any image written in ISO mode that a BIOS boots:
        // Windows installer media, or a Linux image with Syslinux or GRUB.
        if self.image_report.is_none() {
            return Some("Select an ISO image first.");
        }
        if !self.iso_mode_possible() {
            return Some("A disk image brings its own boot code and partitions.");
        }
        if self.file_copy_unavailable_reason().is_some() {
            return Some("These choices cannot make bootable media in ISO mode.");
        }
        if !BiosBootOptions::applies_to(self.parse_scheme(), self.parse_boot_mode()) {
            return Some("Needs the MBR partition scheme with a BIOS target system.");
        }
        None
    }

    pub fn old_bios_fixes_available(&self) -> bool {
        self.old_bios_fixes_reason().is_none()
    }

    /// The BIOS options as the request carries them: the old-BIOS fixes where
    /// they apply and the user chose them, and upstream's "disable Rufus MBR"
    /// setting (the Rufus MBR is the default).
    pub fn bios_options(&self) -> BiosBootOptions {
        BiosBootOptions {
            old_bios_fixes: self.old_bios_fixes
                && self.old_bios_fixes_available()
                && matches!(
                    self.write_mode(),
                    WriteMode::IsoFileCopy | WriteMode::FreeDos
                ),
            disable_rufus_mbr: self.settings.disable_rufus_mbr,
        }
    }

    /// The line under the option: upstream's tooltip (`MSG_169`), or why it
    /// is disabled.
    pub fn old_bios_fixes_note(&self) -> String {
        match self.old_bios_fixes_reason() {
            Some(reason) => reason.into(),
            None => "Create an extra hidden partition and try to align partitions boundaries. This can improve boot detection for older BIOSes.".into(),
        }
    }

    fn write_mode(&self) -> WriteMode {
        match self.boot_selection {
            BootSelection::NonBootable => WriteMode::FormatOnly,
            BootSelection::FreeDos => WriteMode::FreeDos,
            BootSelection::WindowsToGo => WriteMode::WindowsToGo,
            BootSelection::DiskOrIso => {
                if let Some(report) = &self.image_report {
                    if report.isohybrid && self.hybrid_iso_mode {
                        WriteMode::IsoFileCopy
                    } else if report.isohybrid
                        || matches!(
                            report.kind,
                            ImageSourceKind::Raw
                                | ImageSourceKind::CompressedRaw
                                | ImageSourceKind::Vhd
                                | ImageSourceKind::Vhdx
                        )
                    {
                        WriteMode::DdImage
                    } else {
                        WriteMode::IsoFileCopy
                    }
                } else {
                    WriteMode::IsoFileCopy
                }
            }
        }
    }

    pub fn build_plan(&self) -> Result<OperationPlan, PlanError> {
        let dev = self
            .selected()
            .ok_or(PlanError::InvalidDevice("no device"))?;
        let filesystem = self.parse_filesystem()?;
        if filesystem == FileSystem::Refs {
            return Err(PlanError::UnavailableCapability(if cfg!(windows) {
                "ReFS creation is not available on Windows".into()
            } else {
                "ReFS creation is not available on Linux".into()
            }));
        }
        let write_mode = self.write_mode();
        let partition = PartitionPlan {
            scheme: self.parse_scheme(),
            boot_mode: self.parse_boot_mode(),
            filesystem,
            label: filesystem.volume_label(&self.volume_label),
            cluster_size: self.parse_cluster_size(),
            persistence_bytes: if self.persistence_enabled {
                (self.persistence_gb * 1024.0 * 1024.0 * 1024.0) as u64
            } else {
                0
            },
            quick_format: self.quick_format,
            bios: self.bios_options(),
        };
        let verification = if self.verify_write {
            VerificationLevel::FullReadback
        } else {
            VerificationLevel::None
        };
        let source = match (&self.image_path, &self.image_report, write_mode) {
            (_, _, WriteMode::FormatOnly | WriteMode::FreeDos) => None,
            (Some(path), Some(report), _) => Some(ImageSource {
                path: path.clone(),
                kind: report.kind,
                size_bytes: report.size_bytes,
                decompressed_size_bytes: report.decompressed_size_bytes,
                sha256: None,
            }),
            _ => None,
        };
        let steps = build_steps(write_mode, &partition, verification, self.check_bad_blocks);
        let plan = OperationPlan {
            job_id: JobId::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(1),
            ),
            target_node: dev.node.clone(),
            target_fingerprint: dev.fingerprint.clone(),
            source,
            partition,
            write_mode,
            verification,
            steps,
            action_name: self.action_name().into(),
        };
        plan.validate()?;
        Ok(plan)
    }

    pub fn build_helper_request(&self) -> Result<HelperRequest, String> {
        if let Some(reason) = self.operation_unavailable_reason() {
            return Err(reason);
        }
        let plan = self.build_plan().map_err(|e| e.to_string())?;
        let dev = self.selected().ok_or("No device")?;
        let customization = self.request_customization(plan.write_mode).cloned();
        // Upstream marks fully unattended media in its label.
        let label = if customization
            .as_ref()
            .is_some_and(|options| options.silent_install_index.is_some())
            && !self.volume_label.contains(" (SILENT)")
        {
            plan.partition
                .filesystem
                .volume_label(&format!("{} (SILENT)", self.volume_label))
        } else {
            plan.partition.label.clone()
        };
        let format = FormatSpec {
            scheme: plan.partition.scheme,
            boot_mode: plan.partition.boot_mode,
            filesystem: plan.partition.filesystem,
            label,
            cluster_size: plan.partition.cluster_size,
            persistence_bytes: plan.partition.persistence_bytes,
            quick_format: plan.partition.quick_format,
            bios: plan.partition.bios,
            extended_label: self.extended_label_text(),
        };
        let bad_blocks = self.check_bad_blocks.then_some(self.bad_block_passes);
        let operation = match plan.write_mode {
            WriteMode::FormatOnly => HelperOperation::FormatMedia {
                format,
                bad_blocks,
                freedos: None,
            },
            WriteMode::FreeDos => HelperOperation::FormatMedia {
                format,
                bad_blocks,
                freedos: Some(FreeDosOptions::from_locale(&crate::regional::dos_locale())),
            },
            other => {
                let source = plan.source.ok_or("Image required")?;
                HelperOperation::WriteMedia {
                    write_mode: other,
                    source: SourceSpec {
                        path: source.path,
                        kind: source.kind,
                        size_bytes: source.size_bytes,
                        decompressed_size_bytes: source.decompressed_size_bytes,
                        expected_sha256: None,
                    },
                    format,
                    verification: plan.verification,
                    bad_blocks,
                    install_bootloader: None,
                    windows_customization: customization.map(Box::new),
                    uefi_media_validation: other == WriteMode::IsoFileCopy
                        && self.uefi_validation_checked(),
                }
            }
        };
        Ok(HelperRequest {
            protocol_version: PROTOCOL_VERSION,
            job_id: plan.job_id,
            target: TargetIdentity {
                node: dev.node.clone(),
                fingerprint: dev.fingerprint.clone(),
                display_name: dev.display_name.clone(),
                model: dev.model.clone().unwrap_or_default(),
                serial: dev.fingerprint.serial.clone().unwrap_or_default(),
            },
            operation,
            action_name: plan.action_name,
        })
    }

    pub fn begin_operation(&mut self) {
        self.checksums.discard();
        self.is_busy = true;
        self.is_cancelling = false;
        self.status_active = true;
        self.status_tone = "neutral".into();
        self.status_phase = "PREPARE".into();
        self.status_operation = "Starting…".into();
        self.status_progress = 0.0;
        self.last_sample = None;
        self.status_telemetry.clear();
        self.status_line = "Authorizing and preparing…".into();
        self.push_log(format!("Starting {}.", self.action_name()));
        self.recompute();
    }

    /// The user asked to stop. False when there is nothing to stop or it was
    /// already asked. The window says so until the worker reports its end;
    /// later progress does not take the message away.
    pub fn request_cancel(&mut self) -> bool {
        if !self.is_busy || self.is_cancelling {
            return false;
        }
        self.is_cancelling = true;
        self.status_phase = "CANCELLING".into();
        self.status_operation = "Cancelling".into();
        self.status_tone = "warning".into();
        self.status_line =
            "Cancelling… waiting for the current step to stop safely. Keep the drive connected."
                .into();
        self.push_log("Cancel requested.".into());
        true
    }

    /// The request never reached the worker, which is still running: let the
    /// user try again.
    pub fn cancel_undelivered(&mut self, error: &str) {
        self.is_cancelling = false;
        self.status_phase = "RUNNING".into();
        self.status_tone = "neutral".into();
        self.status_line = format!("Could not cancel, and the operation is still running: {error}");
        self.push_log(format!("Cancel failed: {error}"));
    }

    pub fn handle_helper_event(&mut self, event: &HelperEvent) {
        match event {
            HelperEvent::Accepted { job_id } => {
                self.push_log(format!("Helper accepted job {job_id}"));
            }
            HelperEvent::Progress {
                stage,
                unit,
                completed,
                total,
                bytes_per_second,
                detail,
                ..
            } => {
                if !self.is_cancelling {
                    self.status_phase = stage_label(*stage).into();
                    self.status_operation = detail.clone().unwrap_or_else(|| format!("{stage:?}"));
                    self.status_line = self.status_operation.clone();
                }
                if let Some(t) = total {
                    if *t > 0 {
                        self.status_progress = (*completed as f64 / *t as f64) * 100.0;
                    }
                }
                self.last_sample = Some(crate::units::Sample {
                    unit: *unit,
                    completed: *completed,
                    total: *total,
                    bytes_per_second: *bytes_per_second,
                });
                self.refresh_telemetry();
            }
            HelperEvent::Log { line, .. } => self.push_log(line.clone()),
            HelperEvent::Finished { result, .. } => match result {
                HelperResult::Success => {}
                HelperResult::Cancelled { message } => self.push_log(message.clone()),
                HelperResult::Failed { message, .. } => self.push_log(message.clone()),
            },
        }
    }

    pub fn set_display_units(&mut self, size: Option<SizeUnit>, speed: Option<SpeedUnit>) {
        if let Some(size) = size {
            self.settings.size_unit = size;
        }
        if let Some(speed) = speed {
            self.settings.speed_unit = speed;
        }
        self.settings.save();
        self.refresh_telemetry();
    }

    fn refresh_telemetry(&mut self) {
        self.status_telemetry = self
            .last_sample
            .map(|sample| {
                crate::units::telemetry(&sample, self.settings.size_unit, self.settings.speed_unit)
            })
            .unwrap_or_default();
    }

    pub fn finish_ok(&mut self) {
        self.is_busy = false;
        self.is_cancelling = false;
        self.last_sample = None;
        self.status_telemetry.clear();
        self.status_active = false;
        self.status_phase = "DONE".into();
        self.status_operation = "Completed".into();
        self.status_progress = 100.0;
        self.status_tone = "neutral".into();
        self.status_line = "Operation completed successfully and the device was flushed.".into();
        self.push_log("Finished OK.".into());
        self.recompute();
    }

    pub fn fail_operation(&mut self, msg: String) {
        self.is_busy = false;
        self.is_cancelling = false;
        self.status_active = false;
        self.status_phase = "ERROR".into();
        self.status_operation = "Failed".into();
        self.status_tone = "error".into();
        self.status_line = msg.clone();
        self.push_log(format!("Failed: {msg}"));
        self.recompute();
    }

    pub fn cancel_operation(&mut self) {
        self.is_busy = false;
        self.is_cancelling = false;
        self.status_active = false;
        self.status_phase = "CANCELLED".into();
        self.status_operation = "Cancelled".into();
        self.status_tone = "warning".into();
        self.status_line =
            "Operation stopped. The target may be incomplete; rewrite or reformat it before use."
                .into();
        self.push_log("Operation cancelled; target may be incomplete.".into());
        self.recompute();
    }
}

fn stage_label(stage: ProgressStage) -> &'static str {
    match stage {
        ProgressStage::Preparing => "PREPARE",
        ProgressStage::Authorizing => "AUTH",
        ProgressStage::Unmounting => "UNMOUNT",
        ProgressStage::TestingMedia => "TEST",
        ProgressStage::Wiping => "WIPE",
        ProgressStage::Partitioning => "PARTITION",
        ProgressStage::Formatting => "FORMAT",
        ProgressStage::WritingImage => "WRITE",
        ProgressStage::ExtractingFiles => "EXTRACT",
        ProgressStage::InstallingBootloader => "BOOT",
        ProgressStage::ApplyingCustomization => "CUSTOM",
        ProgressStage::Syncing => "SYNC",
        ProgressStage::Verifying => "VERIFY",
        ProgressStage::Finalizing => "FINAL",
    }
}

/// A helper message as a sentence: capitalized, ending in a period.
fn sentence(message: &str) -> String {
    let mut chars = message.chars();
    let mut out: String = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    if !out.ends_with('.') {
        out.push('.');
    }
    out
}

/// The warning shown under the device picker, naming why the selected target
/// is unusual, or `None` for an ordinary flash drive or card. Mounted volumes
/// are ordinary: the engine unmounts or dismounts them before writing.
pub fn device_warning(device: &BlockDevice) -> Option<String> {
    use rufust_core::device::DeviceRisk;

    let name = &device.display_name;
    let has = |risk| device.risks.contains(&risk);
    let reason = if has(DeviceRisk::ContainsRoot) {
        "holds the running system. Rufust will not write to it."
    } else if has(DeviceRisk::ContainsBoot) {
        "holds this computer's boot partition. Rufust will not write to it."
    } else if has(DeviceRisk::ContainsSwap) {
        "holds active swap or a page file. Rufust will not write to it."
    } else if has(DeviceRisk::ActiveRaidMember)
        || has(DeviceRisk::ActiveVolumeMember)
        || has(DeviceRisk::HasDependents)
    {
        "is part of a RAID, LVM, or multi-disk volume. Rufust will not write to it."
    } else if has(DeviceRisk::ReadOnly) {
        "is read-only. Rufust cannot write to it."
    } else if has(DeviceRisk::IdentityUnstable) {
        "did not report a usable size or identity. Rufust will not write to it."
    } else if has(DeviceRisk::Internal) || device.class == DeviceClass::Internal {
        "is an internal disk. Check that it is the drive you mean to erase."
    } else if device.class == DeviceClass::ExternalFixed {
        "is an external hard disk or SSD, not a flash drive. Check that it is the drive you mean to erase."
    } else {
        return None;
    };
    Some(format!("{name} {reason}"))
}

pub trait DeviceListLabel {
    fn list_label(&self) -> String;
}

impl DeviceListLabel for BlockDevice {
    fn list_label(&self) -> String {
        format!(
            "{} ({}) — {}",
            self.display_name,
            self.node.display(),
            rufust_image::format_size(self.fingerprint.size_bytes)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_core::device::{DeviceFingerprint, DeviceNumber, DeviceRisk, Transport};

    /// Unix fixture paths, made absolute on Windows too.
    fn test_path(unix: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(if cfg!(windows) {
            format!("C:{unix}")
        } else {
            unix.to_owned()
        })
    }

    use std::path::PathBuf;

    fn sample_device() -> BlockDevice {
        BlockDevice {
            node: test_path("/dev/sdb"),
            display_name: "Test Stick".into(),
            vendor: Some("Test".into()),
            model: Some("Stick".into()),
            class: DeviceClass::Removable,
            transport: Transport::Usb,
            fingerprint: DeviceFingerprint {
                number: DeviceNumber::new(8, 16),
                canonical_sysfs_path: test_path("/sys/devices/example"),
                size_bytes: 32 * 1024 * 1024 * 1024,
                logical_block_size: 512,
                serial: Some("SN".into()),
                wwn: None,
            },
            risks: vec![],
        }
    }

    #[test]
    fn a_mounted_flash_drive_is_not_flagged() {
        let mut stick = sample_device();
        assert_eq!(device_warning(&stick), None);
        stick.risks = vec![DeviceRisk::MountedChildren];
        assert_eq!(device_warning(&stick), None);
    }

    #[test]
    fn unusual_targets_name_their_reason() {
        let mut ssd = sample_device();
        ssd.class = DeviceClass::ExternalFixed;
        ssd.risks = vec![DeviceRisk::MountedChildren];
        let warning = device_warning(&ssd).expect("external disk warning");
        assert!(warning.starts_with("Test Stick is an external hard disk or SSD"));

        let mut internal = sample_device();
        internal.class = DeviceClass::Internal;
        internal.risks = vec![DeviceRisk::Internal];
        assert!(device_warning(&internal)
            .expect("internal warning")
            .contains("internal disk"));

        let mut system = sample_device();
        system.class = DeviceClass::Internal;
        system.risks = vec![DeviceRisk::Internal, DeviceRisk::ContainsRoot];
        assert!(device_warning(&system)
            .expect("system warning")
            .contains("running system"));

        let mut locked = sample_device();
        locked.risks = vec![DeviceRisk::ReadOnly];
        assert!(device_warning(&locked)
            .expect("read-only warning")
            .contains("read-only"));
    }

    #[test]
    fn format_only_plan_without_image() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.boot_selection = BootSelection::NonBootable;
        st.filesystem_label = "FAT32".into();
        st.recompute();
        let plan = st.build_plan().expect("plan");
        assert_eq!(plan.write_mode, WriteMode::FormatOnly);
    }

    #[test]
    fn confirmation_names_the_source_and_distinguishes_virtual_capacity() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.set_image(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"));
        let report = st.image_report.as_mut().expect("regular source fixture");
        report.kind = ImageSourceKind::Vhdx;
        report.size_bytes = 8 * 1024 * 1024;
        report.decompressed_size_bytes = Some(16 * 1024 * 1024);
        let body = st.build_confirm().expect("advisory confirmation fixture");
        assert!(body.contains("File size: 8.0 MB\nDisk size: 16.0 MB"));
        assert!(
            body.find("Serial: SN").expect("target identity")
                < body.find("Image:").expect("source details")
        );
        if st.capabilities.supports(Capability::VirtualDiskWrite) {
            let request = st.build_helper_request().expect("conversion request");
            let rufust_helper_protocol::HelperOperation::WriteMedia { source, .. } =
                request.operation
            else {
                panic!("conversion must use a media write");
            };
            assert_eq!(source.kind, ImageSourceKind::Vhdx);
        } else {
            assert!(
                st.build_helper_request()
                    .expect_err("missing conversion providers")
                    .contains("qemu-nbd"),
                "missing providers must fail closed"
            );
        }

        st.image_report
            .as_mut()
            .expect("fixture")
            .decompressed_size_bytes = Some(64 * 1024 * 1024 * 1024);
        assert!(
            st.build_confirm().is_err(),
            "expanded image must fit the target"
        );
        st.boot_selection = BootSelection::NonBootable;
        let body = st
            .build_confirm()
            .expect("format ignores stale selected image");
        assert!(!body.contains("Image:"));
        assert!(st.build_plan().expect("format plan").source.is_none());
    }

    #[test]
    fn image_inspection_blocks_requests_and_ignores_stale_results() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        let (first, cancelled) = st
            .begin_image_inspection("first.img".into())
            .expect("first request");
        assert!(st.image_report.is_none());
        assert!(!st.can_start);
        assert!(st
            .build_confirm()
            .expect_err("inspection confirmation guard")
            .contains("inspection"));
        st.boot_selection = BootSelection::NonBootable;
        assert!(st
            .build_helper_request()
            .expect_err("inspection request guard")
            .contains("inspection"));
        let (second, _) = st
            .begin_image_inspection("second.img".into())
            .expect("replacement request");
        assert!(cancelled.is_requested());
        assert!(!st.finish_image_inspection(
            first,
            Err(rufust_image::ImageError::Unsupported("stale".into()))
        ));
        assert!(st.image_inspecting);
        assert_eq!(
            st.image_path.as_deref(),
            Some(std::path::Path::new("second.img"))
        );
        assert!(st.finish_image_inspection(
            second,
            Err(rufust_image::ImageError::Unsupported(
                "current error".into()
            ))
        ));
        assert!(!st.image_inspecting);
        assert!(st.image_report.is_none());
        assert!(st.image_path.is_none());
        assert_eq!(
            st.image_notes,
            "unsupported or unreadable image: current error"
        );
    }

    fn report_with_label(label: Option<&str>) -> ImageReport {
        // Tests run in parallel; every fixture needs its own file.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "rufust-label-{}-{}.img",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::write(&path, vec![0; 4096]).expect("write image fixture");
        let mut report = rufust_image::analyze(&path).expect("analyze image fixture");
        std::fs::remove_file(&path).expect("remove image fixture");
        report.label_hint = label.map(str::to_owned);
        report
    }

    fn inspect(st: &mut AppState, report: ImageReport) {
        let (generation, _) = st
            .begin_image_inspection(report.path.clone())
            .expect("begin inspection");
        assert!(st.finish_image_inspection(generation, Ok(report)));
    }

    #[test]
    fn image_volume_name_is_proposed_until_the_user_types_a_label() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);

        inspect(&mut st, report_with_label(Some("CCCOMA_X64FRE_EN-US_DV9")));
        assert_eq!(st.volume_label, "CCCOMA_X64FRE_EN-US_DV9");
        inspect(&mut st, report_with_label(None));
        assert_eq!(st.volume_label, DEFAULT_VOLUME_LABEL);

        st.edit_volume_label("MY_STICK");
        inspect(&mut st, report_with_label(Some("ARCH_202610")));
        assert_eq!(st.volume_label, "MY_STICK");

        // Clearing the field hands the label back to image proposals.
        st.edit_volume_label("");
        inspect(&mut st, report_with_label(Some("ARCH_202610")));
        assert_eq!(st.volume_label, "ARCH_202610");
    }

    #[test]
    fn plan_stores_a_label_the_filesystem_accepts() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.boot_selection = BootSelection::NonBootable;
        st.edit_volume_label("CCCOMA_X64FRE_EN-US_DV9");

        st.filesystem_label = "FAT32".into();
        st.recompute();
        assert_eq!(
            st.build_plan().expect("FAT32 plan").partition.label,
            "CCCOMA_X64F"
        );
        assert_eq!(
            st.volume_label_note(),
            "FAT32 will store this label as “CCCOMA_X64F”."
        );

        if st.filesystem_available("NTFS") {
            st.filesystem_label = "NTFS".into();
            st.recompute();
            let plan = st.build_plan().expect("NTFS plan");
            assert_eq!(plan.partition.label, "CCCOMA_X64FRE_EN-US_DV9");
            assert_eq!(st.volume_label_note(), "");
        }
    }

    #[test]
    fn the_extended_label_follows_upstreams_rules_and_keeps_the_typed_label() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.boot_selection = BootSelection::NonBootable;
        let typed = "Ünï étiquette longer than eleven characters";
        st.edit_volume_label(typed);

        // On at startup, and it carries the label, not the file system's.
        st.filesystem_label = "FAT32".into();
        assert!(st.extended_label && st.extended_label_applies());
        assert_eq!(st.extended_label_text().as_deref(), Some(typed));
        assert_eq!(
            st.build_plan().expect("plan").partition.label,
            "_N_ _TIQUET"
        );

        // ext2/3/4 and ReFS: not offered; the choice returns with FAT or NTFS.
        for filesystem in ["ext2", "ext3", "ext4", "ReFS"] {
            st.filesystem_label = filesystem.into();
            assert!(!st.extended_label_applies(), "{filesystem}");
            st.read_extended_label(false);
            assert!(st.extended_label, "{filesystem}: the choice is kept");
            assert_eq!(st.extended_label_text(), None);
        }
        st.filesystem_label = "NTFS".into();
        assert!(st.extended_label_applies());
        st.read_extended_label(false);
        assert!(!st.extended_label);
        assert_eq!(st.extended_label_text(), None);
        st.read_extended_label(true);

        // Whatever the keyboard produced, no control character reaches the INF.
        st.edit_volume_label("a\u{7}b\nc");
        assert_eq!(st.extended_label_text().as_deref(), Some("abc"));
        st.edit_volume_label(&"x".repeat(300));
        assert_eq!(
            st.extended_label_text().expect("label").chars().count(),
            127
        );

        // A disk image brings its own partitions and files.
        let image = std::env::temp_dir().join(format!("rufust-raw-{}.img", std::process::id()));
        std::fs::write(&image, vec![0u8; 4096]).expect("raw image fixture");
        st.boot_selection = BootSelection::DiskOrIso;
        st.set_image(image.clone());
        std::fs::remove_file(image).expect("remove image fixture");
        assert_eq!(st.write_mode(), WriteMode::DdImage);
        assert!(!st.extended_label_applies());
        assert_eq!(st.extended_label_text(), None);
    }

    #[test]
    fn the_request_carries_the_passes_and_label_when_the_options_are_on() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.boot_selection = BootSelection::NonBootable;
        st.filesystem_label = "FAT32".into();
        st.edit_volume_label("My stick");
        st.recompute();
        if st.operation_unavailable_reason().is_some() {
            return;
        }
        let request = |st: &AppState| match st.build_helper_request().expect("request").operation {
            HelperOperation::FormatMedia {
                format, bad_blocks, ..
            } => (format, bad_blocks),
            other => panic!("unexpected {other:?}"),
        };
        let (format, bad_blocks) = request(&st);
        assert_eq!(bad_blocks, None);
        assert_eq!(format.extended_label.as_deref(), Some("My stick"));
        assert_eq!(format.label, "MY STICK");

        // The pass choice is only sent with the test itself. Where neither the
        // backend nor this host has a bad-block tester (Fedora CI has no
        // badblocks), treat the tool as installed so the request is built.
        st.capabilities.set(
            Capability::BadBlocksCheck,
            rufust_core::capability::CapabilityState::Available,
        );
        st.bad_block_passes = BadBlockPasses::FourSlc;
        assert_eq!(request(&st).1, None);
        st.check_bad_blocks = true;
        assert_eq!(request(&st).1, Some(BadBlockPasses::FourSlc));
        for passes in BadBlockPasses::ALL {
            st.bad_block_passes = passes;
            assert_eq!(request(&st).1, Some(passes));
            assert!(st
                .build_confirm()
                .expect("confirmation")
                .contains(&format!("Bad-block test: {}.", passes.label())));
        }

        st.extended_label = false;
        assert_eq!(request(&st).0.extended_label, None);
        assert!(!st.build_confirm().expect("confirmation").is_empty());
    }

    #[test]
    fn image_inspection_respects_active_operations_and_shutdown() {
        let mut st = AppState::new();
        st.is_busy = true;
        assert!(st.begin_image_inspection("ignored.img".into()).is_none());
        st.is_busy = false;
        let (_, cancel) = st
            .begin_image_inspection("image.img".into())
            .expect("inspection request");
        st.close_after_inspection = true;
        st.cancel_image_inspection();
        assert!(cancel.is_requested());
        assert!(st.begin_image_inspection("ignored.img".into()).is_none());
    }

    #[test]
    fn root_device_fails_confirm() {
        let mut st = AppState::new();
        let mut dev = sample_device();
        dev.risks.push(DeviceRisk::ContainsRoot);
        st.devices = vec![dev];
        st.selected_device = Some(0);
        st.boot_selection = BootSelection::NonBootable;
        st.recompute();
        assert!(st.build_confirm().is_err());
    }

    #[test]
    fn renamed_fixed_vhd_cannot_produce_a_write_request() {
        let path = std::env::temp_dir().join(format!(
            "rufust-renamed-vhd-{}-{}.img",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after Unix epoch")
                .as_nanos()
        ));
        let mut bytes = vec![0u8; 4096 + 512];
        bytes[4096..4104].copy_from_slice(b"conectix");
        std::fs::write(&path, bytes).expect("write renamed VHD fixture");
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.set_image(path.clone());
        assert_eq!(
            st.image_report.as_ref().map(|report| report.kind),
            Some(ImageSourceKind::Vhd)
        );
        let error = st
            .build_helper_request()
            .expect_err("this footer-only fixture is not a writable virtual disk");
        assert!(
            error.contains("qemu-nbd") || error.contains("inspect a valid VHD/VHDX"),
            "recognized VHD must not be raw-written: {error}"
        );

        std::fs::write(&path, vec![0u8; 4096]).expect("replace with raw fixture");
        st.set_image(path.clone());
        assert!(st.build_helper_request().is_ok());
        std::fs::remove_file(path).expect("remove image fixture");
    }

    #[test]
    fn refs_plan_rejected() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.filesystem_label = "ReFS (unavailable)".into();
        st.boot_selection = BootSelection::NonBootable;
        assert!(st.build_plan().is_err());
    }

    fn windows_report() -> ImageReport {
        let mut report = report_with_label(Some("CCCOMA_X64FRE_EN-US_DV9"));
        report.kind = ImageSourceKind::Iso;
        report.windows_installer = true;
        report.has_efi = true;
        report.has_bios = true;
        report.preferred_filesystem = Some(FileSystem::Ntfs);
        report.largest_file_bytes = Some(8_155_984_950);
        report
    }

    #[test]
    fn windows_iso_options_follow_upstream_rules() {
        let mut st = AppState::new();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        inspect(&mut st, windows_report());
        st.filesystem_label = "NTFS".into();
        st.recompute();
        assert_eq!(st.partition_scheme_label, "GPT");
        assert_eq!(st.target_system_label, "UEFI (non CSM)");
        assert_eq!(st.windows_media_unavailable_reason(), None);
        assert_eq!(
            st.build_plan().expect("Windows plan").write_mode,
            WriteMode::IsoFileCopy
        );

        // An 8 GB install.wim that can be split does not block FAT32.
        st.filesystem_label = "FAT32".into();
        assert_eq!(st.windows_media_unavailable_reason(), None);
        st.image_report.as_mut().expect("report").fat32_blocker = Some(
            "sources/install.esd is larger than 4 GB, which FAT32 cannot store. Choose NTFS."
                .into(),
        );
        let reason = st
            .windows_media_unavailable_reason()
            .expect("FAT32 cannot hold the image");
        assert!(reason.contains("larger than 4 GB"), "{reason}");
        st.filesystem_label = "NTFS".into();
        assert_eq!(st.windows_media_unavailable_reason(), None);
        st.image_report.as_mut().expect("report").fat32_blocker = None;

        st.filesystem_label = "exFAT".into();
        assert_eq!(st.windows_media_unavailable_reason(), None);

        st.filesystem_label = "NTFS".into();
        st.select_partition_scheme("MBR");
        assert_eq!(st.target_system_label, "BIOS or UEFI");
        assert_eq!(st.windows_media_unavailable_reason(), None);
        st.filesystem_label = "exFAT".into();
        assert!(st
            .windows_media_unavailable_reason()
            .expect("exFAT has no BIOS boot record")
            .contains("UEFI only"));

        st.filesystem_label = "NTFS".into();
        st.target_system_label = "BIOS (CSM)".into();
        st.select_partition_scheme("GPT");
        assert_eq!(st.target_system_label, "UEFI (non CSM)");

        st.backend = Ok(Backend::NativeHelper);
        assert!(st
            .windows_media_unavailable_reason()
            .expect("native helper cannot copy files")
            .contains("udisks2"));
    }

    fn validation_flag(st: &AppState) -> bool {
        let request = st.build_helper_request().expect("request");
        request.validate().expect("valid request");
        let HelperOperation::WriteMedia {
            uefi_media_validation,
            ..
        } = request.operation
        else {
            panic!("write request");
        };
        uefi_media_validation
    }

    #[test]
    fn uefi_media_validation_applies_like_upstream_and_keeps_the_stored_choice() {
        let mut st = AppState::new();
        st.settings = Settings::default();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        inspect(&mut st, windows_report());
        st.filesystem_label = "NTFS".into();
        st.recompute();

        // Off until chosen; the request says so and the confirmation is quiet.
        assert!(st.uefi_validation_available());
        assert!(!st.uefi_validation_checked());
        assert!(!validation_flag(&st));
        assert!(!st
            .build_confirm()
            .expect("confirmation")
            .contains("Runtime UEFI media validation"));

        st.set_uefi_validation(true);
        assert!(st.settings.uefi_media_validation);
        assert!(st.uefi_validation_checked());
        assert!(validation_flag(&st));
        let body = st.build_confirm().expect("confirmation");
        assert!(body.contains("Runtime UEFI media validation"), "{body}");
        assert!(body.contains("_original.efi"), "{body}");

        // Windows media that only boots BIOS has nothing to validate; the
        // checkbox is unchecked and disabled, the stored choice is kept.
        st.select_partition_scheme("MBR");
        st.target_system_label = "BIOS (CSM)".into();
        assert!(!st.uefi_validation_available());
        assert!(!st.uefi_validation_checked());
        assert!(!validation_flag(&st));
        st.set_uefi_validation(false);
        assert!(
            st.settings.uefi_media_validation,
            "not applicable, so not changed"
        );
        // BIOS or UEFI is UEFI-bootable again, with the choice restored.
        st.target_system_label = "BIOS or UEFI".into();
        assert!(st.uefi_validation_checked());
        assert!(validation_flag(&st));

        // An image with no UEFI loader cannot carry it.
        st.select_partition_scheme("GPT");
        let mut bios_only = windows_report();
        bios_only.has_efi = false;
        inspect(&mut st, bios_only);
        assert!(!st.uefi_validation_available());
        // Formatting has no files to validate.
        inspect(&mut st, windows_report());
        assert!(st.uefi_validation_checked());
        st.select_boot(BootSelection::NonBootable);
        assert!(!st.uefi_validation_available());
        assert!(!st.uefi_validation_checked());
        st.select_boot(BootSelection::DiskOrIso);
        // A raw image is written byte for byte.
        let mut raw = windows_report();
        raw.kind = ImageSourceKind::Raw;
        raw.isohybrid = true;
        inspect(&mut st, raw);
        assert!(!st.uefi_validation_available());
    }

    /// Linux (and other) ISOs in file-copy mode get the option too, wherever
    /// upstream's `IS_EFI_BOOTABLE` image can be written in ISO mode, and the
    /// request asks for it only once ISO mode is the mode.
    #[test]
    fn uefi_media_validation_reaches_linux_file_copy_media() {
        let mut st = udisks_state();
        st.settings = Settings::default();
        inspect(&mut st, linux_report((0x0407, ""), false));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        assert_eq!(st.write_mode(), WriteMode::IsoFileCopy);
        assert!(st.uefi_validation_available());
        // BIOS-only Linux media is fine: its UEFI files are still there.
        st.select_partition_scheme("MBR");
        st.target_system_label = "BIOS (CSM)".into();
        assert!(st.uefi_validation_available());
        st.target_system_label = "BIOS or UEFI".into();
        st.set_uefi_validation(true);
        assert!(validation_flag(&st));
        assert!(st
            .build_confirm()
            .expect("confirmation")
            .contains("Runtime UEFI media validation"));

        // An ISOHybrid keeps the option while it is still DD mode; the
        // request carries it once ISO mode is chosen.
        let mut st = udisks_state();
        st.settings = Settings::default();
        inspect(&mut st, linux_report((0x0604, "/pre1"), true));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        st.set_uefi_validation(true);
        assert_eq!(st.write_mode(), WriteMode::DdImage);
        assert!(st.uefi_validation_available());
        let request = st.build_helper_request().expect("DD request");
        let HelperOperation::WriteMedia {
            uefi_media_validation,
            ..
        } = request.operation
        else {
            panic!("write request");
        };
        assert!(!uefi_media_validation, "DD mode has no files to list");
        st.hybrid_iso_mode = true;
        st.recompute();
        assert!(validation_flag(&st));

        // An ISOHybrid upstream writes in DD mode only, and an image that
        // ISO mode cannot build with these options, do not offer it.
        let mut report = linux_report((0x0604, "/pre1"), true);
        if let Some(linux) = report.linux.as_mut() {
            linux.dd_only = Some("Manjaro images boot only when written in DD mode.".into());
        }
        let mut st = udisks_state();
        inspect(&mut st, report);
        assert!(!st.uefi_validation_available());
        let mut st = udisks_state();
        inspect(&mut st, linux_report((0x0407, ""), false));
        st.filesystem_label = "NTFS".into();
        st.select_partition_scheme("MBR");
        assert!(st.file_copy_unavailable_reason().is_some());
        assert!(!st.uefi_validation_available());

        // No UEFI loader at all (BIOS-only image): nothing to put it in
        // front of.
        let mut report = linux_report((0x0407, ""), false);
        report.has_efi = false;
        if let Some(linux) = report.linux.as_mut() {
            linux.efi_loaders.clear();
        }
        let mut st = udisks_state();
        inspect(&mut st, report);
        assert!(!st.uefi_validation_available());
    }

    fn windows_11_report() -> ImageReport {
        let mut report = windows_report();
        report.windows = Some(rufust_image::windows::WindowsImage {
            major: 11,
            build: 26100,
            arch: Some(rufust_image::windows::WindowsArch::Amd64),
            editions: vec![
                rufust_image::windows::WindowsEdition {
                    index: 1,
                    name: "Windows 11 Home".into(),
                    display_name: "Windows 11 Home".into(),
                },
                rufust_image::windows::WindowsEdition {
                    index: 6,
                    name: "Windows 11 Pro".into(),
                    display_name: "Windows 11 Pro".into(),
                },
            ],
            languages: vec!["en-US".into()],
            setup_language: Some("en-US".into()),
            has_bootmgr_efi: true,
            ..Default::default()
        });
        report
    }

    #[test]
    fn expert_mode_offers_s_mode_without_opening_advanced() {
        let mut st = AppState::new();
        st.settings = Settings::default();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        inspect(&mut st, windows_11_report());
        st.filesystem_label = "NTFS".into();
        st.recompute();

        assert!(!st.expert(false));
        assert!(st.expert(true));
        let offered = |st: &AppState, advanced: bool| {
            st.wue_prompt(st.expert(advanced))
                .expect("prompt")
                .options
                .contains(&WueOption::ForceSMode)
        };
        assert!(!offered(&st, false));
        assert!(offered(&st, true));
        st.settings.expert_mode = true;
        assert!(offered(&st, false));
    }

    #[test]
    fn a_dropped_image_moves_the_boot_selection_to_an_image_choice() {
        let mut st = AppState::new();
        st.select_boot(BootSelection::NonBootable);
        st.prepare_for_dropped_image();
        assert_eq!(st.boot_selection, BootSelection::DiskOrIso);
        assert!(st
            .log
            .last()
            .is_some_and(|line| line.contains("Disk or ISO image")));
        // Windows To Go also takes an image, so it is left alone.
        st.select_boot(BootSelection::WindowsToGo);
        let lines = st.log.len();
        st.prepare_for_dropped_image();
        assert_eq!(st.boot_selection, BootSelection::WindowsToGo);
        assert_eq!(st.log.len(), lines);
        assert!(!BootSelection::NonBootable.uses_image());
        assert!(!BootSelection::FreeDos.uses_image());
    }

    #[test]
    fn the_bounded_log_counts_what_it_drops() {
        let mut st = AppState::new();
        let kept = st.log.len();
        for index in 0..(MAX_LOG_LINES + 10) {
            st.push_log(format!("line {index}"));
        }
        assert_eq!(st.log.len(), MAX_LOG_LINES);
        assert_eq!(st.log_dropped, kept + 10);
        assert_eq!(st.log.last().map(String::as_str), Some("line 509"));
    }

    #[test]
    fn windows_experience_choices_reach_the_confirmation_and_request() {
        let mut st = AppState::new();
        st.settings = Settings::default();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        inspect(&mut st, windows_11_report());
        st.filesystem_label = "NTFS".into();
        st.recompute();

        let prompt = st.wue_prompt(false).expect("Windows 11 prompt");
        assert_eq!(prompt.options[0], WueOption::BypassRequirements);
        assert_eq!(
            prompt.selected,
            [WueOption::BypassRequirements, WueOption::NoOnlineAccount]
        );
        assert_eq!(prompt.editions[prompt.edition], "Windows 11 Pro");
        assert!(!prompt.options.contains(&WueOption::ForceSMode));
        assert!(st
            .wue_prompt(true)
            .expect("expert prompt")
            .options
            .contains(&WueOption::ForceSMode));

        let selection = [
            WueOption::BypassRequirements,
            WueOption::LocalAccount,
            WueOption::Regional,
            WueOption::NoDataCollection,
            WueOption::SilentInstall,
        ];
        st.accept_wue(&prompt, &selection, "ana", 1);
        let customization = st.windows_customization.clone().expect("customization");
        assert!(customization.bypass_requirements);
        assert!(!customization.no_online_account);
        assert_eq!(customization.local_account.as_deref(), Some("ana"));
        assert_eq!(customization.silent_install_index, Some(6));
        assert!(customization.regional.is_some());
        // Silent install is not remembered; the rest replaces the old choice.
        assert_eq!(
            st.settings.wue_options,
            [
                WueOption::BypassRequirements,
                WueOption::LocalAccount,
                WueOption::Regional,
                WueOption::NoDataCollection,
                WueOption::SilentInstall,
            ]
        );
        assert!(
            !crate::wue::remembered(&st.settings.wue_options).contains(&WueOption::SilentInstall)
        );

        let body = st.build_confirm().expect("confirmation");
        assert!(body.contains("Windows customization:"), "{body}");
        assert!(body.contains("SILENT install of image 6"), "{body}");
        let request = st.build_helper_request().expect("request");
        request.validate().expect("valid request");
        let HelperOperation::WriteMedia {
            windows_customization,
            format,
            ..
        } = request.operation
        else {
            panic!("write request");
        };
        assert_eq!(windows_customization, Some(Box::new(customization)));
        assert_eq!(format.label, "CCCOMA_X64FRE_EN-US_DV9 (SILENT)");

        // Formatting never carries Windows choices.
        st.select_boot(BootSelection::NonBootable);
        assert!(st.wue_prompt(false).is_none());
        assert_eq!(st.write_mode(), WriteMode::FormatOnly);
        assert!(st.request_customization(WriteMode::FormatOnly).is_none());
    }

    #[test]
    fn media_with_its_own_answer_file_or_older_windows_gets_no_prompt() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        let mut report = windows_11_report();
        report
            .windows
            .as_mut()
            .expect("windows")
            .has_panther_unattend = true;
        inspect(&mut st, report);
        assert!(st.wue_prompt(false).is_none());
        assert!(st
            .log
            .iter()
            .any(|line| line.contains("will not be displayed")));
        let mut report = windows_11_report();
        report.windows.as_mut().expect("windows").major = 8;
        inspect(&mut st, report);
        assert!(st.wue_prompt(false).is_none());
    }

    #[test]
    fn iso_without_a_boot_loader_explains_why() {
        let mut st = AppState::new();
        let mut report = windows_report();
        report.windows_installer = false;
        report.linux = Some(rufust_image::linux::LinuxBoot::default());
        inspect(&mut st, report);
        assert!(st
            .file_copy_unavailable_reason()
            .expect("nothing to boot")
            .contains("no UEFI boot loader, Syslinux, or GRUB"));
    }

    fn linux_report(syslinux: (u16, &str), hybrid: bool) -> ImageReport {
        use rufust_image::linux::{LinuxBoot, Syslinux};
        let mut report = report_with_label(Some("Live Media"));
        report.kind = if hybrid {
            ImageSourceKind::IsoHybrid
        } else {
            ImageSourceKind::Iso
        };
        report.isohybrid = hybrid;
        report.has_efi = true;
        report.has_bios = true;
        report.preferred_filesystem = Some(FileSystem::Fat32);
        report.linux = Some(LinuxBoot {
            syslinux: Some(Syslinux {
                version: syslinux.0,
                ext: syslinux.1.into(),
                config: "/isolinux/isolinux.cfg".into(),
                has_ldlinux_c32: syslinux.0 >= 0x500,
                old_c32: Vec::new(),
                replaces_root_config: false,
            }),
            efi_loaders: vec!["efi/boot/bootx64.efi".into()],
            ..LinuxBoot::default()
        });
        report
    }

    fn udisks_state() -> AppState {
        let mut st = AppState::new();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st
    }

    #[test]
    fn linux_iso_file_copy_follows_the_embedded_boot_loaders() {
        let mut st = udisks_state();
        inspect(&mut st, linux_report((0x0407, ""), false));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        assert_eq!(st.partition_scheme_label, "MBR");
        assert_eq!(st.target_system_label, "BIOS or UEFI");
        assert_eq!(st.file_copy_unavailable_reason(), None);
        assert!(st.can_start);
        let request = st.build_helper_request().expect("request");
        match request.operation {
            HelperOperation::WriteMedia {
                write_mode, source, ..
            } => {
                assert_eq!(write_mode, WriteMode::IsoFileCopy);
                assert_eq!(source.kind, ImageSourceKind::Iso);
            }
            other => panic!("unexpected operation {other:?}"),
        }

        // Syslinux on NTFS is not offered; UEFI only on NTFS is.
        st.filesystem_label = "NTFS".into();
        let reason = st.file_copy_unavailable_reason().expect("NTFS + Syslinux");
        assert!(reason.contains("FAT32"), "{reason}");
        st.select_partition_scheme("GPT");
        assert_eq!(st.file_copy_unavailable_reason(), None);

        // A Syslinux version Rufust does not carry: BIOS is refused with
        // the reason, UEFI still works.
        let mut st = udisks_state();
        inspect(&mut st, linux_report((0x0603, "/2014-10-06"), false));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        let reason = st.file_copy_unavailable_reason().expect("other Syslinux");
        assert!(
            reason.starts_with("This image uses Syslinux 6.03/2014-10-06") && reason.ends_with('.'),
            "{reason}"
        );
        assert!(!st.can_start);
        st.select_partition_scheme("GPT");
        assert_eq!(st.file_copy_unavailable_reason(), None);
        assert!(st.can_start);
    }

    #[test]
    fn isohybrid_images_ask_for_iso_or_dd_mode() {
        let mut st = udisks_state();
        inspect(&mut st, linux_report((0x0604, "/pre1"), true));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        assert_eq!(st.hybrid_prompt(), Some(Ok(())));
        // DD until ISO mode is chosen.
        assert_eq!(
            st.build_plan().expect("plan").write_mode,
            WriteMode::DdImage
        );
        st.hybrid_iso_mode = true;
        st.recompute();
        let request = st.build_helper_request().expect("request");
        match request.operation {
            HelperOperation::WriteMedia {
                write_mode, source, ..
            } => {
                assert_eq!(write_mode, WriteMode::IsoFileCopy);
                assert_eq!(source.kind, ImageSourceKind::IsoHybrid);
            }
            other => panic!("unexpected operation {other:?}"),
        }

        // ISO mode is shown disabled, with the reason, when it cannot work.
        st.hybrid_iso_mode = false;
        st.filesystem_label = "NTFS".into();
        assert!(matches!(st.hybrid_prompt(), Some(Err(reason)) if reason.contains("FAT32")));

        // Images upstream writes in DD mode only get no prompt.
        let mut report = linux_report((0x0604, "/pre1"), true);
        if let Some(linux) = report.linux.as_mut() {
            linux.dd_only = Some("Manjaro images boot only when written in DD mode.".into());
        }
        let mut st = udisks_state();
        inspect(&mut st, report);
        assert_eq!(st.hybrid_prompt(), None);
        // A new image starts in DD mode again.
        assert!(!st.hybrid_iso_mode);
    }

    #[test]
    fn freedos_follows_upstreams_choices_and_builds_a_typed_request() {
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.filesystem_label = "NTFS".into();
        st.select_boot(BootSelection::FreeDos);
        assert_eq!(st.partition_choices(), ["MBR"]);
        assert_eq!(st.target_choices(), ["BIOS (CSM)"]);
        assert_eq!(st.partition_scheme_label, "MBR");
        assert_eq!(st.target_system_label, "BIOS (CSM)");
        assert_eq!(st.filesystem_label, "FAT32");
        assert_eq!(st.volume_label, "FREEDOS");
        let names: Vec<String> = st
            .available_filesystems()
            .into_iter()
            .map(|name| name.replace(" (unavailable)", ""))
            .collect();
        assert_eq!(names, ["FAT", "FAT32"]);
        assert_eq!(st.action_name(), "Format device");

        if st.capabilities.supports(Capability::FreeDos)
            && st.capabilities.supports(Capability::FormatFat32)
        {
            assert_eq!(st.operation_unavailable_reason(), None);
            let plan = st.build_plan().expect("FreeDOS plan");
            assert_eq!(plan.write_mode, WriteMode::FreeDos);
            assert!(plan.source.is_none());
            if st.backend.is_ok() {
                let request = st.build_helper_request().expect("FreeDOS request");
                let HelperOperation::FormatMedia {
                    format, freedos, ..
                } = &request.operation
                else {
                    panic!("FreeDOS is a format request");
                };
                assert_eq!(format.label, "FREEDOS");
                assert_eq!(format.scheme, PartitionScheme::Mbr);
                assert_eq!(format.boot_mode, BootMode::Bios);
                freedos
                    .as_ref()
                    .expect("FreeDOS options")
                    .locale()
                    .expect("valid locale");
                request.validate().expect("valid request");
                assert_eq!(format.bios, BiosBootOptions::default());

                // FreeDOS is bootable MBR media, so upstream enables the
                // old-BIOS fixes for it, and the Rufus MBR setting reaches it.
                assert_eq!(st.old_bios_fixes_reason(), None);
                st.old_bios_fixes = true;
                st.settings.disable_rufus_mbr = true;
                let request = st.build_helper_request().expect("FreeDOS request");
                let HelperOperation::FormatMedia { format, .. } = &request.operation else {
                    panic!("FreeDOS is a format request");
                };
                assert_eq!(
                    format.bios,
                    BiosBootOptions {
                        old_bios_fixes: true,
                        disable_rufus_mbr: true,
                    }
                );
                request.validate().expect("valid request with the fixes");
                st.old_bios_fixes = false;
                st.settings.disable_rufus_mbr = false;
            }
        }

        // 4Kn drives cannot hold DOS media.
        st.devices[0].fingerprint.logical_block_size = 4096;
        if st.capabilities.supports(Capability::FreeDos) {
            assert!(st
                .operation_unavailable_reason()
                .is_some_and(|reason| reason.contains("512-byte")));
        }

        // Leaving FreeDOS restores the default label and the scheme's target.
        st.select_boot(BootSelection::NonBootable);
        assert_eq!(st.volume_label, DEFAULT_VOLUME_LABEL);
        assert_eq!(st.target_choices().len(), 3);
        assert_eq!(st.partition_scheme_label, "MBR");

        // A typed label is kept.
        st.edit_volume_label("MYDOS");
        st.select_boot(BootSelection::FreeDos);
        assert_eq!(st.volume_label, "MYDOS");
    }

    #[test]
    fn super_floppy_is_offered_for_plain_formats_only() {
        let mut st = AppState::new();
        assert!(!st.partition_choices().contains(&SUPER_FLOPPY_LABEL));

        st.select_boot(BootSelection::NonBootable);
        assert_eq!(st.partition_choices(), ["MBR", "GPT", SUPER_FLOPPY_LABEL]);
        st.select_partition_scheme(SUPER_FLOPPY_LABEL);
        assert_eq!(st.parse_scheme(), PartitionScheme::SuperFloppy);

        st.select_boot(BootSelection::DiskOrIso);
        assert_eq!(st.partition_scheme_label, "GPT");
        assert_eq!(st.target_system_label, "UEFI (non CSM)");
        assert!(!st.partition_choices().contains(&SUPER_FLOPPY_LABEL));

        st.select_boot(BootSelection::NonBootable);
        st.select_partition_scheme("MBR");
        st.select_boot(BootSelection::DiskOrIso);
        assert_eq!(
            st.partition_scheme_label, "MBR",
            "a still-offered scheme is kept"
        );
    }

    fn media_options(st: &AppState) -> BiosBootOptions {
        match st.build_helper_request().expect("request").operation {
            HelperOperation::WriteMedia { format, .. } => format.bios,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn old_bios_fixes_apply_only_to_windows_media_on_an_mbr_bios_disk() {
        let mut st = AppState::new();
        st.settings = Settings::default();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        st.old_bios_fixes = true;

        // Nothing selected yet, then a GPT target: upstream disables it.
        assert!(!st.old_bios_fixes_available());
        inspect(&mut st, windows_report());
        st.filesystem_label = "NTFS".into();
        st.recompute();
        assert!(st.old_bios_fixes_reason().expect("GPT").contains("MBR"));
        assert!(!st.bios_options().old_bios_fixes, "disabled means off");
        assert!(!media_options(&st).old_bios_fixes);

        // MBR with BIOS or UEFI: the choice reaches the request and the
        // confirmation.
        st.select_partition_scheme("MBR");
        assert_eq!(st.old_bios_fixes_reason(), None);
        assert!(media_options(&st).old_bios_fixes);
        assert!(st.old_bios_fixes_note().contains("extra hidden partition"));
        let confirmation = st.build_confirm().expect("confirmation");
        assert!(
            confirmation.contains("Fixes for old BIOSes"),
            "{confirmation}"
        );
        st.old_bios_fixes = false;
        assert!(!media_options(&st).old_bios_fixes);
        assert!(!st
            .build_confirm()
            .expect("confirmation")
            .contains("old BIOSes"));
        st.old_bios_fixes = true;

        // UEFI-only target systems, other media, and disk images have no BIOS
        // boot code of ours to fix.
        st.target_system_label = "UEFI (non CSM)".into();
        assert!(st.old_bios_fixes_reason().is_some());
        assert!(!media_options(&st).old_bios_fixes);
        st.target_system_label = "BIOS or UEFI".into();
        assert_eq!(st.old_bios_fixes_reason(), None);
        st.boot_selection = BootSelection::NonBootable;
        assert!(st.old_bios_fixes_reason().is_some());
        st.boot_selection = BootSelection::DiskOrIso;
        let mut hybrid = windows_report();
        hybrid.isohybrid = true;
        inspect(&mut st, hybrid);
        assert!(
            st.old_bios_fixes_reason().is_some(),
            "an ISOHybrid image is written as is"
        );
    }

    #[test]
    fn the_rufus_mbr_is_the_default_and_the_setting_disables_it() {
        let mut st = AppState::new();
        st.settings = Settings::default();
        st.backend = Ok(Backend::Udisks {
            version: "2.11.2".into(),
        });
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        inspect(&mut st, windows_report());
        st.filesystem_label = "NTFS".into();
        st.select_partition_scheme("MBR");

        // Upstream's `use_rufus_mbr = TRUE`: the request does not disable it.
        assert!(!media_options(&st).disable_rufus_mbr);
        // `DisableRufusMBR` is carried as typed field, with or without the fixes.
        st.settings.disable_rufus_mbr = true;
        assert!(media_options(&st).disable_rufus_mbr);
        assert!(!media_options(&st).old_bios_fixes);
        st.old_bios_fixes = true;
        assert_eq!(
            media_options(&st),
            BiosBootOptions {
                old_bios_fixes: true,
                disable_rufus_mbr: true,
            }
        );
        // The setting is global, like upstream's: GPT media carry it too.
        st.select_partition_scheme("GPT");
        assert_eq!(
            media_options(&st),
            BiosBootOptions {
                old_bios_fixes: false,
                disable_rufus_mbr: true,
            }
        );
    }

    fn stick(serial: &str, minor: u32) -> BlockDevice {
        let mut device = sample_device();
        device.display_name = format!("Stick {serial}");
        device.node = test_path(&format!("/dev/{serial}"));
        device.fingerprint.number = DeviceNumber::new(8, minor);
        device.fingerprint.serial = Some(serial.into());
        device
    }

    fn selected_name(st: &AppState) -> Option<&str> {
        st.selected().map(|device| device.display_name.as_str())
    }

    #[test]
    fn unplugging_the_target_never_selects_another_drive() {
        let mut st = AppState::new();
        st.devices.clear();
        st.selected_device = None;
        let (a, b, c) = (stick("a", 16), stick("b", 32), stick("c", 48));
        // A fresh list selects its first drive, as upstream.
        st.adopt_devices(vec![a.clone(), b.clone()]);
        assert_eq!(selected_name(&st), Some("Stick a"));

        // However often the list is refreshed, B is never chosen for the user.
        for _ in 0..3 {
            st.adopt_devices(vec![b.clone()]);
            assert_eq!(selected_name(&st), None);
        }
        st.recompute();
        assert!(!st.can_start);
        assert_eq!(
            st.status_line,
            "Stick a is no longer listed. Select the drive to use."
        );
        st.adopt_devices(vec![b.clone(), c.clone()]);
        assert_eq!(selected_name(&st), None);

        // The same drive coming back is selected again, wherever it is listed.
        st.adopt_devices(vec![b.clone(), a.clone()]);
        assert_eq!(selected_name(&st), Some("Stick a"));
        assert_eq!(st.status_line, READY_LINE);

        // The user's own choice ends the wait for A.
        st.adopt_devices(vec![b.clone(), c.clone()]);
        st.select_device(1);
        st.adopt_devices(vec![a.clone(), b.clone(), c]);
        assert_eq!(selected_name(&st), Some("Stick c"));

        // An emptied list starts over.
        st.adopt_devices(Vec::new());
        assert_eq!(selected_name(&st), None);
        st.adopt_devices(vec![b]);
        assert_eq!(selected_name(&st), Some("Stick b"));
    }

    #[test]
    fn unplugging_after_a_write_keeps_its_result_on_screen() {
        let mut st = AppState::new();
        st.devices.clear();
        st.selected_device = None;
        st.adopt_devices(vec![stick("a", 16)]);
        st.begin_operation();
        st.finish_ok();
        let result = st.status_line.clone();
        st.adopt_devices(Vec::new());
        assert_eq!(st.status_line, result);
        assert!(st
            .log
            .iter()
            .any(|line| line == "Stick a is no longer listed."));
    }

    #[test]
    fn checksums_follow_the_image_and_never_touch_an_operation() {
        use crate::checksum::Update;
        let mut st = AppState::new();
        st.devices = vec![sample_device()];
        st.selected_device = Some(0);
        assert!(st.begin_checksums().is_none(), "no image");
        inspect(&mut st, report_with_label(None));
        let (_, first, cancel) = st.begin_checksums().expect("first job");
        assert!(st.begin_checksums().is_none(), "one job at a time");

        // Another image: A's job stops and its late result is dropped.
        inspect(&mut st, report_with_label(Some("B")));
        assert!(cancel.is_requested());
        let before = (st.status_line.clone(), st.log.len());
        assert!(!st.update_checksums(first, Update::Finished(Ok("A".into()))));
        assert_eq!((st.status_line.clone(), st.log.len()), before);
        assert!(st.checksums.view.text.is_empty());

        // A result is logged; the status card is not its place.
        let (_, second, _) = st.begin_checksums().expect("second job");
        assert!(st.update_checksums(second, Update::Finished(Ok("b.iso\n\nMD5\n00".into()))));
        assert_eq!(
            st.log.last().map(String::as_str),
            Some("Checksums: b.iso\nMD5\n00")
        );
        assert_eq!(st.status_line, before.0);

        // A write stops the job, and its messages cannot change the write's.
        let (_, third, cancel) = st.begin_checksums().expect("third job");
        st.begin_operation();
        assert!(cancel.is_requested());
        let line = st.status_line.clone();
        assert!(!st.update_checksums(third, Update::Finished(Err("late".into()))));
        assert_eq!(st.status_line, line);
        assert!(st.begin_checksums().is_none(), "not during a write");
    }

    fn progress(completed: u64) -> HelperEvent {
        HelperEvent::Progress {
            job_id: JobId::new(1),
            stage: ProgressStage::WritingImage,
            unit: rufust_core::progress::ProgressUnit::Bytes,
            completed,
            total: Some(100),
            bytes_per_second: None,
            cancellability: rufust_core::progress::Cancellability::Immediate,
            detail: Some("Writing image".into()),
        }
    }

    #[test]
    fn a_requested_cancel_stays_visible_until_the_worker_stops() {
        let mut st = AppState::new();
        assert!(!st.request_cancel(), "nothing to cancel");
        st.begin_operation();
        st.handle_helper_event(&progress(10));
        assert_eq!(st.status_phase, "WRITE");
        assert!(st.request_cancel());
        assert!(!st.request_cancel(), "asked once");
        let line = st.status_line.clone();
        st.handle_helper_event(&progress(50));
        assert_eq!(st.status_phase, "CANCELLING");
        assert_eq!(st.status_line, line);
        assert_eq!(st.status_progress, 50.0);
        assert!(st.is_busy && st.is_cancelling);

        // Undelivered: the operation is shown running, and cancel works again.
        st.cancel_undelivered("pipe closed");
        assert!(!st.is_cancelling && st.is_busy);
        assert!(st.status_line.contains("still running"));
        st.handle_helper_event(&progress(60));
        assert_eq!(st.status_phase, "WRITE");
        assert!(st.request_cancel());
        st.cancel_operation();
        assert!(!st.is_cancelling && !st.is_busy);
        assert_eq!(st.status_phase, "CANCELLED");
    }

    #[test]
    fn the_confirmation_states_the_mode_layout_and_boot_code() {
        // An ISOHybrid in each mode.
        let mut st = udisks_state();
        inspect(&mut st, linux_report((0x0604, "/pre1"), true));
        st.filesystem_label = "FAT32".into();
        st.recompute();
        let body = st.confirm_with(Some(1)).expect("DD confirmation");
        assert!(body.contains("Write mode: DD Image"), "{body}");
        assert!(body.contains("boot code: from the image"), "{body}");
        assert!(!body.contains("Partition scheme:"), "{body}");
        st.hybrid_iso_mode = true;
        st.recompute();
        let body = st.confirm_with(Some(1)).expect("ISO confirmation");
        for line in [
            "Write mode: ISO Image (file copy)",
            "Partition scheme: MBR",
            "File system: FAT32",
            "Target system: BIOS or UEFI",
            "Boot code: Syslinux",
        ] {
            assert!(body.contains(line), "{line}: {body}");
        }

        // Windows media take the MBR that Alt+A chooses, for BIOS only.
        let mut st = udisks_state();
        st.settings = Settings::default();
        inspect(&mut st, windows_report());
        st.filesystem_label = "NTFS".into();
        st.select_partition_scheme("MBR");
        assert!(st
            .confirm_with(Some(1))
            .expect("Rufus MBR")
            .contains("Boot code: Rufus MBR"));
        st.settings.disable_rufus_mbr = true;
        assert!(st
            .confirm_with(Some(1))
            .expect("Windows 7 MBR")
            .contains("Boot code: Windows 7 MBR"));
        st.select_partition_scheme("GPT");
        assert!(st
            .confirm_with(Some(1))
            .expect("UEFI")
            .contains("Boot code: none for BIOS"));

        // Plain formats say that they do not boot.
        st.select_boot(BootSelection::NonBootable);
        let body = st.confirm_with(Some(1)).expect("format");
        assert!(body.contains("will not be bootable"), "{body}");
        assert!(!body.contains("Target system:"), "{body}");
        st.select_boot(BootSelection::FreeDos);
        let body = st.confirm_with(Some(1)).expect("FreeDOS");
        assert!(body.contains("Boot code: Windows 7 MBR"), "{body}");
    }

    #[test]
    fn the_confirmation_says_what_is_known_of_the_partitions() {
        let mut st = udisks_state();
        st.select_boot(BootSelection::NonBootable);
        let body = |count| st.confirm_with(count).expect("confirmation");
        assert!(body(Some(0)).contains("Existing partitions: none found"));
        assert!(body(Some(1)).contains("Existing partitions: 1."));
        assert!(!body(Some(1)).contains("Multiple partitions"));
        let several = body(Some(4));
        assert!(several.contains("Existing partitions: 4."));
        assert!(several.contains("Multiple partitions will be permanently removed."));
        let unknown = body(None);
        assert!(unknown.contains("Existing partitions: unknown."));
        assert!(!unknown.contains("none found"));
        // The fixture's drive does not exist, so its partitions are unknown.
        assert!(st.check_start().is_ok());
    }

    #[test]
    fn freedos_offers_no_extended_label_and_keeps_the_choice() {
        let mut st = udisks_state();
        st.select_boot(BootSelection::NonBootable);
        assert!(st.extended_label_applies());
        assert_eq!(st.extended_label_note(), "");
        st.select_boot(BootSelection::FreeDos);
        assert!(!st.extended_label_applies());
        assert!(st.extended_label_note().contains("FreeDOS"));
        st.read_extended_label(false);
        assert_eq!(st.extended_label_text(), None);
        if st.operation_unavailable_reason().is_none() {
            let request = st.build_helper_request().expect("FreeDOS request");
            let HelperOperation::FormatMedia { format, .. } = &request.operation else {
                panic!("FreeDOS is a format request");
            };
            assert_eq!(format.extended_label, None);
            request.validate().expect("the helper accepts it");
        }
        st.select_boot(BootSelection::NonBootable);
        assert!(st.extended_label && st.extended_label_text().is_some());
    }
}
