//! Bootable media from non-Windows ISOs in upstream Rufus's ISO (file copy)
//! mode: one data partition (plus UEFI:NTFS for NTFS/exFAT on UEFI) holding
//! every file of the image, with
//!
//! * UEFI: the image's own `boot*.efi` loaders, or the files of its FAT
//!   `efi.img`/El Torito image when it has none (upstream `DumpFatDir`);
//! * BIOS: Syslinux (`ldlinux.sys`, its boot sector, and the Syslinux MBR)
//!   or GRUB 2 (`boot.img` as MBR and `core.img` after it), in the versions
//!   Rufust embeds. Upstream downloads other versions from rufus.ie; Rufust
//!   does not download, so such images are refused for BIOS with a reason
//!   and can still be written for UEFI.
//!
//! Configuration files that name the ISO label are patched to the USB label
//! (upstream `iso.c` `fix_config`), and a `syslinux.cfg` that loads the
//! image's own configuration is created when the image has none.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use rufust_boot::bios::Geometry;
use rufust_core::plan::{BootMode, FileSystem, PartitionScheme};
use rufust_core::progress::CancellationToken;
use rufust_image::fat::{FatVolume, ReadAt as FatReadAt};
use rufust_image::isofs::IsoListing;
use rufust_image::linux::{self, LinuxBoot};

use crate::syslinux::{self, Ldlinux};
use crate::uefi_validation;
use crate::windows_media::{self as winmedia, CopiedFile, Layout, Requirements};
use crate::{check_cancel, HelperError};

/// GRUB 2.16 `core.img` for `(hd0,msdos1)/boot/grub` with biosdisk, fat,
/// exfat, ext2, ntfs, ntfscomp, and part_msdos (upstream `res/grub2`).
const GRUB2_CORE: &[u8] = include_bytes!("../assets/grub2/core.img");
/// The first 432 bytes of GRUB 2.16 `boot.img` (upstream `mbr_grub2.h`).
const MBR_GRUB2: &[u8] = include_bytes!("../assets/ms-sys/mbr_grub2_0x0.bin");
pub(crate) const GRUB2_VERSION: &str = "2.16";
/// Largest configuration file patched in memory.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
const SECTOR: u64 = 512;

/// The BIOS boot loader installed, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BiosLoader {
    Syslinux { v6: bool, subdir: String },
    Grub2,
}

/// What file-copy media needs from a non-Windows image, decided before the
/// first write.
pub(crate) struct LinuxMediaPlan {
    pub(crate) needs: Requirements,
    pub(crate) layout: Layout,
    pub(crate) bios: Option<BiosLoader>,
    iso: File,
    listing: IsoListing,
    copy: winmedia::CopyPlan,
    boot: LinuxBoot,
    iso_label: Option<String>,
    usb_label: String,
    /// Apply upstream's Red Hat 8+ `inst.stage2` -> `inst.repo` fix.
    red_hat_repo: bool,
    /// Runtime UEFI media validation, when asked for.
    validation: Option<uefi_validation::Plan>,
    /// The data volume's file system, for what the log says about the copy.
    filesystem: FileSystem,
}

/// The general shape of file-copy media: a bootable FAT32, NTFS, or exFAT
/// data partition on MBR or GPT, with BIOS boot only on MBR.
pub(crate) fn requirements(
    filesystem: FileSystem,
    scheme: PartitionScheme,
    boot_mode: BootMode,
) -> Result<Requirements, HelperError> {
    if !matches!(
        filesystem,
        FileSystem::Fat32 | FileSystem::Ntfs | FileSystem::ExFat
    ) {
        return Err(HelperError::Operation(
            "ISO file-copy media needs FAT32, NTFS, or exFAT".into(),
        ));
    }
    if scheme == PartitionScheme::SuperFloppy {
        return Err(HelperError::Operation(
            "ISO file-copy media needs an MBR or GPT partition table".into(),
        ));
    }
    let uefi = matches!(boot_mode, BootMode::Uefi | BootMode::Dual);
    let bios = matches!(boot_mode, BootMode::Bios | BootMode::Dual);
    if !uefi && !bios {
        return Err(HelperError::Operation(
            "ISO file-copy media must be bootable".into(),
        ));
    }
    if bios && scheme != PartitionScheme::Mbr {
        return Err(HelperError::Operation(
            "BIOS boot needs the MBR partition scheme".into(),
        ));
    }
    Ok(Requirements {
        uefi_ntfs: uefi && filesystem != FileSystem::Fat32,
        bios_boot: bios,
    })
}

/// Choose the BIOS boot loader as upstream does (Syslinux before GRUB),
/// refusing versions Rufust does not carry.
fn bios_loader(
    boot: &LinuxBoot,
    filesystem: FileSystem,
    sector: u64,
) -> Result<BiosLoader, HelperError> {
    let refuse =
        |message: String| HelperError::Operation(format!("{message}; choose UEFI (non CSM)"));
    if sector != SECTOR {
        return Err(refuse(
            "BIOS boot loaders are installed on 512-byte-sector drives only".into(),
        ));
    }
    if let Some(syslinux) = &boot.syslinux {
        if filesystem != FileSystem::Fat32 {
            return Err(HelperError::Operation(
                "Syslinux is installed on FAT32 only in this release; choose FAT32".into(),
            ));
        }
        let config = syslinux.config.as_str();
        let subdir = match config.rsplit_once('/') {
            Some(("", _)) | None => "/".to_owned(),
            Some((dir, _)) => dir.to_owned(),
        };
        if syslinux.major() < 5 {
            return Ok(BiosLoader::Syslinux { v6: false, subdir });
        }
        let embedded = syslinux::EMBEDDED_V6;
        if syslinux.version == embedded.0 && syslinux.ext == embedded.1 {
            return Ok(BiosLoader::Syslinux { v6: true, subdir });
        }
        return Err(refuse(format!(
            "this image uses Syslinux {}, but Rufust includes only Syslinux 6.04/pre1 and 4.07 \
             and does not download other versions",
            syslinux.display()
        )));
    }
    if let Some(grub) = &boot.grub2 {
        if grub.nonstandard {
            return Err(refuse(
                "this image keeps its GRUB modules in /boot/grub2, which the embedded GRUB cannot load".into(),
            ));
        }
        return match grub.version.as_deref() {
            Some(GRUB2_VERSION) => Ok(BiosLoader::Grub2),
            Some(other) => Err(refuse(format!(
                "this image uses GRUB {other}, but Rufust includes only GRUB {GRUB2_VERSION} \
                 and does not download other versions"
            ))),
            None => Err(refuse(
                "the GRUB version of this image could not be read".into(),
            )),
        };
    }
    if boot.grub4dos {
        return Err(refuse("GRUB4DOS installation is not available yet".into()));
    }
    Err(refuse("this image has no BIOS boot loader".into()))
}

/// Why BIOS boot cannot be installed for this image on `filesystem` with
/// `sector`-byte sectors, or `None` when it can. The desktop shows the same
/// reason the helper would refuse with.
pub fn bios_boot_unavailable(
    boot: &LinuxBoot,
    filesystem: FileSystem,
    sector: u64,
) -> Option<String> {
    bios_loader(boot, filesystem, sector)
        .err()
        .map(|error| match error {
            HelperError::Operation(message) => message,
            other => other.to_string(),
        })
}

/// Upstream's Red Hat 8+ derivative labels (`redhat8_derivative`), whose
/// installers need `inst.repo` instead of `inst.stage2` from USB.
fn red_hat_derivative(label: &str) -> bool {
    let digit_after = |prefix: &str, digits: &[u8]| {
        label
            .strip_prefix(prefix)
            .and_then(|rest| rest.bytes().next())
            .is_some_and(|b| digits.contains(&b))
    };
    let dash_digit_anywhere = |prefix: &str, pattern: &dyn Fn(&[u8]) -> bool| {
        label.strip_prefix(prefix).is_some_and(|rest| {
            rest.as_bytes()
                .windows(3)
                .any(|w| w[0] == b'-' && pattern(&w[1..]))
                || rest
                    .as_bytes()
                    .windows(2)
                    .last()
                    .is_some_and(|w| w[0] == b'-' && pattern(&w[1..]))
        })
    };
    let eight_nine = |w: &[u8]| matches!(w.first(), Some(b'8' | b'9'));
    let fedora = |w: &[u8]| w.len() >= 2 && w[0] == b'3' && (b'3'..=b'9').contains(&w[1]);
    digit_after("AlmaLinux-", b"89")
        || dash_digit_anywhere("Fedora", &fedora)
        || dash_digit_anywhere("CentOS", &eight_nine)
        || dash_digit_anywhere("Circle", &eight_nine)
        || digit_after("OL-", b"89")
        || digit_after("RHEL-", b"89")
        || digit_after("Rocky-", b"89")
        || digit_after("MIRACLE-LINUX-", b"89")
}

/// The image the plan is for, besides its files.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    /// The image file name, which upstream consults for netinstall media.
    pub(crate) name: &'a str,
    /// Runtime UEFI media validation was asked for.
    pub(crate) validate: bool,
}

/// Check a non-Windows image against the target and plan the layout,
/// before anything is written.
pub(crate) fn plan(
    mut iso: File,
    listing: IsoListing,
    format: &rufust_helper_protocol::FormatSpec,
    source: Source<'_>,
    disk_size: u64,
    geometry: Geometry,
    log: &mut dyn FnMut(String),
) -> Result<LinuxMediaPlan, HelperError> {
    let Source {
        name: source_name,
        validate,
    } = source;
    let needs = requirements(format.filesystem, format.scheme, format.boot_mode)?;
    let sector = u64::from(geometry.sector_size);
    let iso_label = rufust_image::iso_volume_label(&mut iso).map_err(|error| {
        HelperError::Operation(format!("could not read the ISO label: {error}"))
    })?;
    let boot = linux::inspect(&mut iso, &listing, iso_label.as_deref());
    let uefi = matches!(format.boot_mode, BootMode::Uefi | BootMode::Dual);
    if uefi && !boot.uefi_bootable() {
        return Err(HelperError::Operation(
            "this image has no UEFI boot loader; choose BIOS (CSM)".into(),
        ));
    }
    let bios = if needs.bios_boot {
        Some(bios_loader(&boot, format.filesystem, sector)?)
    } else {
        None
    };
    if boot.has_4gb_file && format.filesystem == FileSystem::Fat32 {
        return Err(HelperError::Operation(
            "this image has a file larger than 4 GB, which FAT32 cannot store; choose NTFS".into(),
        ));
    }
    let layout = crate::engine::plan_iso_layout(format, needs, disk_size, geometry, log)?;
    let cluster = crate::engine::data_cluster_size(format, disk_size, geometry);
    let copy = winmedia::plan_copy(
        &mut iso,
        &listing,
        format.filesystem,
        cluster,
        layout.data.size,
    )?;
    if let Some(syslinux) = &boot.syslinux {
        log(format!(
            "Uses Syslinux {} ({})",
            syslinux.display(),
            syslinux.config
        ));
        for old in &syslinux.old_c32 {
            log(format!(
                "WARNING: {old} predates Syslinux 4 and may not run; Rufust does not download a replacement"
            ));
        }
    }
    if let Some(grub) = &boot.grub2 {
        log(format!(
            "Uses GRUB {}",
            grub.version.as_deref().unwrap_or("(unknown)")
        ));
    }
    match &bios {
        Some(BiosLoader::Syslinux { v6, subdir }) => log(format!(
            "BIOS boot: Syslinux {} from {subdir}",
            if *v6 { "6.04/pre1" } else { "4.07" }
        )),
        Some(BiosLoader::Grub2) => log(format!("BIOS boot: GRUB {GRUB2_VERSION}")),
        None => {}
    }
    let red_hat_repo =
        iso_label.as_deref().is_some_and(red_hat_derivative) && !source_name.contains("netinst");
    // Upstream offers the option for any image a UEFI firmware can boot; the
    // loaders may come from the image's FAT boot image rather than its tree.
    let validation = if validate {
        Some(crate::engine::plan_validation(
            &listing,
            copy.split.as_ref(),
            boot.efi_image
                .as_ref()
                .is_some_and(|image| !image.loaders.is_empty()),
            log,
        )?)
    } else {
        None
    };
    log(format!(
        "ISO file copy: {} files, {} MiB, {}{}",
        listing.entries.iter().filter(|entry| !entry.is_dir).count(),
        listing.total_file_bytes() / (1024 * 1024),
        format.filesystem.as_str(),
        if needs.uefi_ntfs { " + UEFI:NTFS" } else { "" }
    ));
    Ok(LinuxMediaPlan {
        needs,
        layout,
        bios,
        iso,
        listing,
        copy,
        boot,
        iso_label,
        usb_label: format.filesystem.volume_label(&format.label),
        red_hat_repo,
        validation,
        filesystem: format.filesystem,
    })
}

/// The existing path for `relative` below `root`, matching each name
/// without regard to case (NTFS mounted on Linux is case sensitive), or the
/// path as given where nothing exists yet.
fn resolve(root: &Path, relative: &str) -> Result<PathBuf, HelperError> {
    let given = winmedia::destination(root, relative)?;
    let mut path = root.to_owned();
    for component in given.strip_prefix(root).unwrap_or(&given).components() {
        let Component::Normal(name) = component else {
            return Err(HelperError::Operation("unsafe path".into()));
        };
        let wanted = name.to_string_lossy();
        let existing = std::fs::read_dir(&path).ok().and_then(|entries| {
            entries
                .filter_map(Result::ok)
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&wanted)
                })
                .map(|entry| entry.file_name())
        });
        path.push(existing.unwrap_or_else(|| name.to_owned()));
    }
    Ok(path)
}

/// Write one file Rufust adds, refusing to replace anything.
fn add_file(path: &Path, bytes: &[u8]) -> Result<(), HelperError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut output = winmedia::create_new(path).map_err(|error| {
        HelperError::Operation(format!("could not create {}: {error}", path.display()))
    })?;
    output.write_all(bytes)?;
    output.sync_all()?;
    Ok(())
}

impl LinuxMediaPlan {
    pub(crate) fn total_file_bytes(&self) -> u64 {
        self.copy.total_bytes
    }

    /// The plan for runtime UEFI media validation, when it was asked for.
    pub(crate) fn validation(&self) -> Option<&uefi_validation::Plan> {
        self.validation.as_ref()
    }

    /// Copy the image into the mounted data volume at `root`, then add what
    /// the boot loaders need. Returns every file written, for verification;
    /// `ldlinux.sys` is recorded later, once it has been patched.
    pub(crate) fn copy_files(
        &mut self,
        root: &Path,
        cancel: &CancellationToken,
        progress: &mut dyn FnMut(u64, &str),
        log: &mut dyn FnMut(String),
    ) -> Result<Vec<CopiedFile>, HelperError> {
        // Syslinux first, so that ldlinux.sys is contiguous, as upstream.
        if let Some(BiosLoader::Syslinux { v6, .. }) = &self.bios {
            let ld = Ldlinux::embedded(*v6);
            add_file(&root.join("ldlinux.sys"), &ld.file_bytes())?;
            log("Created 'ldlinux.sys'".into());
        }
        // An ldlinux.sys at the root of the image must not replace ours.
        let listing = IsoListing {
            entries: self
                .listing
                .entries
                .iter()
                .filter(|entry| !entry.path.eq_ignore_ascii_case("ldlinux.sys"))
                .cloned()
                .collect(),
            udf: self.listing.udf,
        };
        let (mut copies, report) = winmedia::copy_listing_with(
            &mut self.iso,
            &listing,
            &self.copy,
            root,
            cancel,
            winmedia::CopyOptions {
                md5: self.validation.is_some(),
            },
            progress,
        )?;
        if self.filesystem == FileSystem::Ntfs {
            if let Some(line) = report.summary() {
                log(format!("WARNING: {line}"));
            }
        }
        check_cancel(cancel)?;
        if self.boot.efi_image.is_some() {
            self.extract_efi_image(root, &mut copies, log)?;
        }
        if let Some(syslinux) = self.boot.syslinux.clone() {
            if matches!(self.bios, Some(BiosLoader::Syslinux { .. })) {
                self.write_syslinux_config(root, &syslinux, &mut copies, log)?;
            }
        }
        self.fix_configs(root, &mut copies, log)?;
        Ok(copies)
    }

    /// Upstream `DumpFatDir`: the FAT image's files, where the ISO has none.
    fn extract_efi_image(
        &mut self,
        root: &Path,
        copies: &mut Vec<CopiedFile>,
        log: &mut dyn FnMut(String),
    ) -> Result<(), HelperError> {
        let Some(image) = self.boot.efi_image.clone() else {
            return Ok(());
        };
        let source = image.path.as_deref().unwrap_or("the El Torito boot image");
        if self.boot.broken_bootx64 {
            log("Broken UEFI bootloader detected - applying workaround".into());
            let path = resolve(root, "efi/boot/bootx64.efi")?;
            if path.is_file() {
                std::fs::remove_file(&path)?;
                copies.retain(|copy| copy.path != path);
            }
        }
        let mut read = linux::image_reader(&mut self.iso, image.offset, image.length);
        let read: &mut FatReadAt<'_> = &mut read;
        let volume = FatVolume::open(read)
            .map_err(|error| HelperError::Operation(format!("could not read {source}: {error}")))?;
        let entries = volume
            .walk(read)
            .map_err(|error| HelperError::Operation(format!("could not read {source}: {error}")))?;
        for (relative, entry) in entries {
            let path = resolve(root, &relative)?;
            if entry.is_dir {
                std::fs::create_dir_all(&path)?;
                continue;
            }
            if path.exists() {
                continue;
            }
            let bytes = volume
                .read_file(read, &entry, linux::MAX_EFI_IMAGE_BYTES)
                .map_err(|error| {
                    HelperError::Operation(format!("could not read {relative}: {error}"))
                })?;
            add_file(&path, &bytes)?;
            log(format!("Extracting: {relative} (from '{source}')"));
            copies.push(CopiedFile::of(path, &bytes));
        }
        Ok(())
    }

    /// A root `syslinux.cfg` that loads the image's own configuration
    /// (upstream `ExtractISO`), and the Tails-style EFI `syslinux.cfg`.
    fn write_syslinux_config(
        &self,
        root: &Path,
        syslinux: &linux::Syslinux,
        copies: &mut Vec<CopiedFile>,
        log: &mut dyn FnMut(String),
    ) -> Result<(), HelperError> {
        let path = resolve(root, "syslinux.cfg")?;
        if path.exists() && syslinux.replaces_root_config {
            let original = path.with_file_name("syslinux.org");
            log("Renaming: syslinux.cfg -> syslinux.org".into());
            std::fs::rename(&path, &original)?;
            for copy in copies.iter_mut().filter(|copy| copy.path == path) {
                copy.path = original.clone();
                // A generated md5sum.txt lists the file under its new name:
                // the file Rufust adds at syslinux.cfg is not the image's.
                if copy.list_as.is_some() {
                    copy.list_as = Some("syslinux.org".into());
                }
            }
        }
        if !path.exists() {
            let mut text = format!(
                "DEFAULT loadconfig\n\nLABEL loadconfig\n  CONFIG {}\n",
                syslinux.config
            );
            if let Some((dir, _)) = syslinux.config.rsplit_once('/') {
                if !dir.is_empty() {
                    text.push_str(&format!("  APPEND {dir}/\n"));
                }
            }
            add_file(&path, text.as_bytes())?;
            log(format!("Created: syslinux.cfg -> {}", syslinux.config));
            copies.push(CopiedFile::of(path, text.as_bytes()));
        }
        // Fix dual BIOS + EFI support for Tails and others: an EFI
        // isolinux.cfg needs a syslinux.cfg beside it.
        let efi_isolinux = resolve(root, "efi/boot/isolinux.cfg")?;
        let efi_syslinux = efi_isolinux.with_file_name("syslinux.cfg");
        if efi_isolinux.is_file() && !resolve(root, "efi/boot/syslinux.cfg")?.exists() {
            let bytes = std::fs::read(&efi_isolinux)?;
            add_file(&efi_syslinux, &bytes)?;
            log("Duplicated efi/boot/isolinux.cfg to efi/boot/syslinux.cfg".into());
            copies.push(CopiedFile::of(efi_syslinux, &bytes));
        }
        Ok(())
    }

    /// Upstream `fix_config`: point boot configurations at the USB label.
    fn fix_configs(
        &self,
        root: &Path,
        copies: &mut [CopiedFile],
        log: &mut dyn FnMut(String),
    ) -> Result<(), HelperError> {
        let Some(iso_label) = self.iso_label.as_deref() else {
            return Ok(());
        };
        let iso_label = iso_label.replace(' ', "\\x20");
        let usb_label = self.usb_label.replace(' ', "\\x20");
        for copy in copies.iter_mut() {
            let Ok(relative) = copy.path.strip_prefix(root) else {
                continue;
            };
            let relative = relative.to_string_lossy().replace('\\', "/");
            let name = relative
                .rsplit('/')
                .next()
                .unwrap_or(&relative)
                .to_ascii_lowercase();
            let dir = relative
                .rsplit_once('/')
                .map_or("", |(dir, _)| dir)
                .to_ascii_lowercase();
            let is_cfg = name.ends_with(".cfg") || name == "extlinux.conf";
            let is_conf = dir == "loader/entries" && name.len() > 5 && name.ends_with(".conf");
            if !(is_cfg || is_conf) || copy.size > MAX_CONFIG_BYTES {
                continue;
            }
            let mut bytes = Vec::new();
            File::open(&copy.path)?.read_to_end(&mut bytes)?;
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            let mut patched = text.clone();
            if iso_label != usb_label {
                let mut changed = false;
                for token in CFG_TOKENS {
                    if let Some(next) = replace_in_token(&patched, token, &iso_label, &usb_label) {
                        patched = next;
                        changed = true;
                    }
                }
                if changed {
                    log(format!(
                        "Patched {relative}: '{iso_label}' -> '{usb_label}'"
                    ));
                }
                if self.red_hat_repo {
                    let mut changed = false;
                    for token in CFG_TOKENS {
                        if let Some(next) =
                            replace_in_token(&patched, token, "inst.stage2", "inst.repo")
                        {
                            patched = next;
                            changed = true;
                        }
                    }
                    if changed {
                        log(format!("Patched {relative}: 'inst.stage2' -> 'inst.repo'"));
                    }
                }
            }
            if name == "grub.cfg" || name == "loopback.cfg" {
                // FreeNAS names its boot device by file system and label.
                let from = format!(
                    "cd9660:/dev/iso9660/{}",
                    self.iso_label.as_deref().unwrap_or_default()
                );
                let to = format!("msdosfs:/dev/msdosfs/{}", self.usb_label);
                if let Some(next) = replace_in_token(&patched, "set", &from, &to) {
                    patched = next;
                    log(format!("Patched {relative}: '{from}' -> '{to}'"));
                }
            }
            if patched != text {
                let mut output = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&copy.path)?;
                output.write_all(patched.as_bytes())?;
                output.sync_all()?;
                // Keep the record's place in md5sum.txt, with the patched sum.
                copy.rewrite(patched.as_bytes());
            }
        }
        Ok(())
    }

    /// Install the BIOS boot loader through `disk`, the whole target with
    /// all of its volumes unmounted or locked. `data_offset` is the data
    /// partition's byte offset. Returns the final contents of
    /// `ldlinux.sys` when Syslinux was installed, for verification.
    pub(crate) fn install_bios(
        &self,
        disk: &mut BootDisk<'_>,
        data_offset: u64,
        log: &mut dyn FnMut(String),
    ) -> Result<Option<Vec<u8>>, HelperError> {
        match &self.bios {
            None => Ok(None),
            Some(BiosLoader::Grub2) => {
                install_grub2(disk, data_offset)?;
                log(format!(
                    "Installed the GRUB {GRUB2_VERSION} MBR and core.img"
                ));
                Ok(None)
            }
            Some(BiosLoader::Syslinux { v6, subdir }) => {
                let file = install_syslinux(disk, data_offset, *v6, subdir)?;
                log(format!(
                    "Installed Syslinux {} (ldlinux.sys, boot record, and MBR)",
                    if *v6 { "6.04/pre1" } else { "4.07" }
                ));
                Ok(Some(file))
            }
        }
    }
}

/// Configuration keywords whose arguments may name the ISO label (upstream
/// `cfg_token`).
const CFG_TOKENS: [&str; 7] = [
    "options", "append", "linux", "linuxefi", "$linux", "search", "for",
];

/// Upstream `replace_in_token_data`: in lines that start (after blanks)
/// with `token` and a blank, replace every `from` after the token with
/// `to`. Returns `None` when nothing changed.
pub(crate) fn replace_in_token(text: &str, token: &str, from: &str, to: &str) -> Option<String> {
    if from.is_empty() || from == to {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    for line in text.split_inclusive('\n') {
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let rest = &line[indent..];
        let matches_token = rest
            .get(..token.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(token))
            && rest[token.len()..].starts_with([' ', '\t']);
        if matches_token && rest[token.len()..].contains(from) {
            let head = indent + token.len();
            out.push_str(&line[..head]);
            out.push_str(&line[head..].replace(from, to));
            changed = true;
        } else {
            out.push_str(line);
        }
    }
    changed.then_some(out)
}

/// Positional access to the whole target for boot code: whole 512-byte
/// sectors at sector-aligned offsets, both ways.
pub(crate) type SectorRead<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), HelperError> + 'a;
pub(crate) type SectorWrite<'a> = dyn FnMut(u64, &[u8]) -> Result<(), HelperError> + 'a;

pub(crate) struct BootDisk<'a> {
    pub(crate) read: &'a mut SectorRead<'a>,
    pub(crate) write: &'a mut SectorWrite<'a>,
}

impl BootDisk<'_> {
    /// Read any byte range by way of whole sectors.
    fn read_bytes(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), HelperError> {
        let first = offset / SECTOR * SECTOR;
        let end = (offset + buf.len() as u64).div_ceil(SECTOR) * SECTOR;
        let mut staged = vec![0u8; (end - first) as usize];
        (self.read)(first, &mut staged)?;
        let skip = (offset - first) as usize;
        buf.copy_from_slice(&staged[skip..skip + buf.len()]);
        Ok(())
    }
}

/// Boot code in the MBR, keeping the disk signature and partition table.
fn write_mbr_code(disk: &mut BootDisk<'_>, code: &[u8]) -> Result<(), HelperError> {
    let mut sector = vec![0u8; SECTOR as usize];
    (disk.read)(0, &mut sector)?;
    sector[..code.len()].copy_from_slice(code);
    sector[0x1fe] = 0x55;
    sector[0x1ff] = 0xaa;
    (disk.write)(0, &sector)
}

/// Upstream `WriteMBR`/`WriteSBR` for GRUB 2: `boot.img` as the MBR and
/// `core.img` from the second sector, in the gap before the partition.
fn install_grub2(disk: &mut BootDisk<'_>, data_offset: u64) -> Result<(), HelperError> {
    let padded = (GRUB2_CORE.len() as u64).div_ceil(SECTOR) * SECTOR;
    if SECTOR + padded > data_offset {
        return Err(HelperError::Operation(
            "there is no room for GRUB's core.img before the partition".into(),
        ));
    }
    let mut core = GRUB2_CORE.to_vec();
    core.resize(padded as usize, 0);
    (disk.write)(SECTOR, &core)?;
    write_mbr_code(disk, MBR_GRUB2)
}

/// Upstream `InstallSyslinux` on a FAT volume that already holds the
/// unpatched `ldlinux.sys` in its root.
fn install_syslinux(
    disk: &mut BootDisk<'_>,
    data_offset: u64,
    v6: bool,
    subdir: &str,
) -> Result<Vec<u8>, HelperError> {
    let mut vbr = vec![0u8; SECTOR as usize];
    (disk.read)(data_offset, &mut vbr)?;
    syslinux::check_boot_sector(&vbr)?;
    let mut ld = Ldlinux::embedded(v6);
    let sectors = {
        let mut read = |offset: u64, buf: &mut [u8]| -> io::Result<()> {
            disk.read_bytes(data_offset + offset, buf)
                .map_err(io::Error::other)
        };
        let read: &mut FatReadAt<'_> = &mut read;
        let volume = FatVolume::parse(&vbr)?;
        let entry = volume
            .read_dir(read, 0)?
            .into_iter()
            .find(|entry| &entry.short_name == b"LDLINUX SYS" && !entry.is_dir)
            .ok_or_else(|| {
                HelperError::Operation("ldlinux.sys is missing from the new volume".into())
            })?;
        if u64::from(entry.size) != ld.file_bytes().len() as u64 {
            return Err(HelperError::Operation(
                "ldlinux.sys on the new volume has an unexpected size".into(),
            ));
        }
        volume.file_sectors(read, &entry)?
    };
    let needed = ld.sectors_needed();
    syslinux::patch(&mut ld, &sectors[..needed.min(sectors.len())], subdir)?;

    // Rewrite the image part of the file in place, keeping the ADV after it.
    let mut file = ld.file_bytes();
    file.truncate(ld.sys.len());
    let mut written = 0usize;
    for sector in &sectors {
        if written >= ld.sys.len() {
            break;
        }
        let at = data_offset + sector * SECTOR;
        let mut block = vec![0u8; SECTOR as usize];
        let take = (ld.sys.len() - written).min(SECTOR as usize);
        if take < SECTOR as usize {
            (disk.read)(at, &mut block)?;
        }
        block[..take].copy_from_slice(&ld.sys[written..written + take]);
        (disk.write)(at, &block)?;
        written += take;
    }

    // The boot sector, keeping the BPB, then the Syslinux MBR.
    let start = u32::try_from(data_offset / SECTOR)
        .map_err(|_| HelperError::Operation("partition start is beyond MBR reach".into()))?;
    syslinux::make_boot_sector(&mut vbr, &ld.bss, start);
    (disk.write)(data_offset, &vbr)?;
    write_mbr_code(disk, syslinux::MBR_SYSLINUX)?;
    Ok(ld.file_bytes())
}

#[cfg(test)]
pub(crate) mod fixture {
    //! A Debian-like live ISO for the unit and end-to-end tests.

    use rufust_image::isofs::fixture::{self, Node};

    pub(crate) fn isolinux_bin(version: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 1024];
        let text = format!("ISOLINUX {version} ");
        bytes[200..200 + text.len()].copy_from_slice(text.as_bytes());
        bytes
    }

    pub(crate) fn grub_module(version: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 512];
        let text = format!("GRUB  version %s\0{version}\0");
        bytes[100..100 + text.len()].copy_from_slice(text.as_bytes());
        bytes
    }

    /// A Debian-like live image: Syslinux, GRUB for BIOS, and UEFI files,
    /// with configurations that name the ISO label.
    pub(crate) fn live_image(syslinux: &str, grub: &str) -> Vec<u8> {
        let mut bytes = fixture::udf(vec![
            Node::Dir(
                "isolinux",
                vec![
                    Node::Bytes("isolinux.bin", isolinux_bin(syslinux)),
                    Node::Bytes(
                        "isolinux.cfg",
                        b"default live\nlabel live\n  kernel /live/vmlinuz\n  append boot=live live-media-label=Live\\x20Media quiet\n".to_vec(),
                    ),
                    Node::File("ldlinux.c32", 4000),
                ],
            ),
            Node::Dir(
                "boot",
                vec![Node::Dir(
                    "grub",
                    vec![
                        Node::Bytes(
                            "grub.cfg",
                            b"search --no-floppy --set=root --label Live\\x20Media\nmenuentry Live {\n  linux /live/vmlinuz root=live:CDLABEL=Live\\x20Media\n}\n".to_vec(),
                        ),
                        Node::Dir("i386-pc", vec![Node::Bytes("normal.mod", grub_module(grub))]),
                    ],
                )],
            ),
            Node::Dir("efi", vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 3000)])]),
            Node::Dir("live", vec![Node::File("vmlinuz", 70_000)]),
            Node::File("ldlinux.sys", 100),
        ]);
        // A primary volume descriptor carrying the ISO label; the UDF
        // fixture has no logical volume label.
        let pvd = 16 * 2048;
        bytes[pvd] = 1;
        bytes[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        bytes[pvd + 40..pvd + 72].fill(b' ');
        bytes[pvd + 40..pvd + 50].copy_from_slice(b"Live Media");
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_image::fat::{fixture as fat_fixture, FatKind};
    use rufust_image::isofs::fixture::{self, Node};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rufust-linuxmedia-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            std::fs::create_dir_all(&path).expect("temporary directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn spec(
        filesystem: FileSystem,
        scheme: PartitionScheme,
        boot_mode: BootMode,
        label: &str,
    ) -> rufust_helper_protocol::FormatSpec {
        rufust_helper_protocol::FormatSpec {
            scheme,
            boot_mode,
            filesystem,
            label: label.into(),
            cluster_size: None,
            persistence_bytes: 0,
            quick_format: true,
            bios: rufust_core::plan::BiosBootOptions::default(),
            extended_label: None,
        }
    }

    use super::fixture::live_image;

    fn planned(
        dir: &TempDir,
        image: Vec<u8>,
        format: &rufust_helper_protocol::FormatSpec,
    ) -> Result<LinuxMediaPlan, HelperError> {
        planned_with(dir, image, format, false)
    }

    fn planned_with(
        dir: &TempDir,
        image: Vec<u8>,
        format: &rufust_helper_protocol::FormatSpec,
        validate: bool,
    ) -> Result<LinuxMediaPlan, HelperError> {
        let path = dir.0.join("live.iso");
        std::fs::write(&path, image).expect("write fixture");
        let mut iso = File::open(&path).expect("open fixture");
        let listing = rufust_image::isofs::list(&mut iso)
            .expect("list")
            .expect("listing");
        plan(
            iso,
            listing,
            format,
            Source {
                name: "live.iso",
                validate,
            },
            2 * 1024 * 1024 * 1024,
            Geometry::new(512, 63),
            &mut |_| {},
        )
    }

    /// Upstream offers "Add fixes for old BIOSes" for any image a BIOS boots
    /// from MBR, so Linux media takes the same layout as Windows media.
    #[test]
    fn old_bios_fixes_move_the_partition_and_leave_room_for_core_img() {
        let dir = TempDir::new("old-bios");
        let mut format = spec(
            FileSystem::Fat32,
            PartitionScheme::Mbr,
            BootMode::Dual,
            "LIVE",
        );
        format.bios.old_bios_fixes = true;
        let plan = planned(&dir, live_image("4.07", "2.12"), &format).expect("plan");
        // Two tracks rounded up to FAT32's default 4 KB clusters.
        assert_eq!(plan.layout.data.offset, 65_536);
        assert!(plan.layout.compat.is_some());
        let core = (GRUB2_CORE.len() as u64).div_ceil(SECTOR) * SECTOR;
        assert!(SECTOR + core <= plan.layout.data.offset);
        drop(plan);

        format.boot_mode = BootMode::Uefi;
        assert!(planned(&dir, live_image("4.07", "2.12"), &format).is_err());
    }

    #[test]
    fn bios_loaders_follow_the_embedded_versions() {
        let dir = TempDir::new("plan");
        let dual = spec(
            FileSystem::Fat32,
            PartitionScheme::Mbr,
            BootMode::Dual,
            "LIVE MEDIA",
        );
        let plan =
            planned(&dir, live_image("6.04 6.04-pre1", "2.12"), &dual).expect("Syslinux 6.04/pre1");
        assert_eq!(
            plan.bios,
            Some(BiosLoader::Syslinux {
                v6: true,
                subdir: "/isolinux".into()
            })
        );
        assert!(plan.needs.bios_boot && !plan.needs.uefi_ntfs);
        let plan = planned(&dir, live_image("4.06", "2.12"), &dual).expect("any Syslinux 4");
        assert!(matches!(
            plan.bios,
            Some(BiosLoader::Syslinux { v6: false, .. })
        ));

        let error = planned(&dir, live_image("6.03 2014-10-06", "2.12"), &dual)
            .err()
            .expect("other Syslinux 6 versions are refused")
            .to_string();
        assert!(
            error.contains("Syslinux 6.03/2014-10-06") && error.contains("UEFI"),
            "{error}"
        );
        // UEFI only needs no BIOS loader at all.
        let uefi = spec(
            FileSystem::Fat32,
            PartitionScheme::Gpt,
            BootMode::Uefi,
            "LIVE MEDIA",
        );
        let plan = planned(&dir, live_image("6.03 2014-10-06", "2.12"), &uefi).expect("UEFI only");
        assert_eq!(plan.bios, None);
        // NTFS for UEFI adds UEFI:NTFS; Syslinux on NTFS is not offered.
        let ntfs = spec(
            FileSystem::Ntfs,
            PartitionScheme::Gpt,
            BootMode::Uefi,
            "Live Media",
        );
        assert!(
            planned(&dir, live_image("4.06", "2.12"), &ntfs)
                .expect("NTFS")
                .needs
                .uefi_ntfs
        );
        let ntfs_dual = spec(
            FileSystem::Ntfs,
            PartitionScheme::Mbr,
            BootMode::Dual,
            "Live Media",
        );
        assert!(planned(&dir, live_image("4.06", "2.12"), &ntfs_dual).is_err());
        assert!(requirements(FileSystem::Fat32, PartitionScheme::Gpt, BootMode::Bios).is_err());
    }

    #[test]
    fn grub_is_used_only_in_the_embedded_version() {
        let boot = |version: Option<&str>, nonstandard: bool| LinuxBoot {
            grub2: Some(linux::Grub2 {
                nonstandard,
                version: version.map(str::to_owned),
            }),
            ..LinuxBoot::default()
        };
        assert_eq!(
            bios_loader(&boot(Some("2.16"), false), FileSystem::Ntfs, 512).expect("2.16"),
            BiosLoader::Grub2
        );
        for (version, nonstandard) in [(Some("2.12"), false), (None, false), (Some("2.16"), true)] {
            let error = bios_loader(&boot(version, nonstandard), FileSystem::Fat32, 512)
                .expect_err("refused")
                .to_string();
            assert!(error.contains("UEFI"), "{error}");
        }
        assert!(bios_loader(&boot(Some("2.16"), false), FileSystem::Fat32, 4096).is_err());
        assert!(bios_loader(&LinuxBoot::default(), FileSystem::Fat32, 512).is_err());
    }

    #[test]
    fn red_hat_labels_match_upstream_patterns() {
        for label in [
            "AlmaLinux-9-4-x86_64-dvd",
            "Fedora-WS-Live-38-1-6",
            "CentOS-Stream-9-BaseOS-x86_64",
            "RHEL-8-10-0-BaseOS-x86_64",
            "Rocky-9-3-x86_64-dvd",
        ] {
            assert!(red_hat_derivative(label), "{label}");
        }
        for label in [
            "Fedora-WS-Live-41-1-4",
            "AlmaLinux-10",
            "Debian 12",
            "CentOS-7-x86_64",
        ] {
            assert!(!red_hat_derivative(label), "{label}");
        }
    }

    #[test]
    fn token_replacement_follows_upstream() {
        let text = "  append boot=live label=OLD\nlinuxefi /vmlinuz label=OLD\nAPPEND\tlabel=OLD OLD\nappendx label=OLD\n# append label=OLD\n";
        assert_eq!(
            replace_in_token(text, "append", "OLD", "NEW").as_deref(),
            Some("  append boot=live label=NEW\nlinuxefi /vmlinuz label=OLD\nAPPEND\tlabel=NEW NEW\nappendx label=OLD\n# append label=OLD\n")
        );
        assert_eq!(replace_in_token(text, "options", "OLD", "NEW"), None);
        assert_eq!(replace_in_token(text, "append", "OLD", "OLD"), None);
    }

    #[test]
    fn copies_patch_configs_and_add_syslinux_files() {
        let dir = TempDir::new("copy");
        let dual = spec(
            FileSystem::Fat32,
            PartitionScheme::Mbr,
            BootMode::Dual,
            "LIVE MEDIA",
        );
        let mut plan = planned(&dir, live_image("4.07", "2.12"), &dual).expect("plan");
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let cancel = CancellationToken::new();
        let mut log = Vec::new();
        let copies = plan
            .copy_files(&root, &cancel, &mut |_, _| {}, &mut |line| log.push(line))
            .expect("copy");
        // Ours, not the image's 100-byte ldlinux.sys.
        assert_eq!(
            std::fs::read(root.join("ldlinux.sys")).expect("ldlinux.sys"),
            Ldlinux::embedded(false).file_bytes()
        );
        assert!(!copies
            .iter()
            .any(|copy| copy.path == root.join("ldlinux.sys")));
        let cfg = std::fs::read_to_string(root.join("syslinux.cfg")).expect("syslinux.cfg");
        assert_eq!(
            cfg,
            "DEFAULT loadconfig\n\nLABEL loadconfig\n  CONFIG /isolinux/isolinux.cfg\n  APPEND /isolinux/\n"
        );
        let isolinux =
            std::fs::read_to_string(root.join("isolinux/isolinux.cfg")).expect("isolinux.cfg");
        assert!(
            isolinux.contains("live-media-label=LIVE\\x20MEDIA quiet"),
            "{isolinux}"
        );
        let grub = std::fs::read_to_string(root.join("boot/grub/grub.cfg")).expect("grub.cfg");
        assert!(grub.contains("--label LIVE\\x20MEDIA\n"), "{grub}");
        assert!(grub.contains("CDLABEL=LIVE\\x20MEDIA"), "{grub}");
        assert!(log.iter().any(|line| line.contains("Patched")), "{log:?}");
        // The records describe what is on the volume now.
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    /// Runtime UEFI media validation on Linux media: the sums are of the
    /// bytes written, a boot configuration patched for the USB label is
    /// listed with its patched sum, and only the image's own files are listed
    /// (not the Syslinux files Rufust adds).
    #[test]
    fn runtime_validation_lists_the_patched_configs_at_their_final_sums() {
        use md5::{Digest as _, Md5};

        let dir = TempDir::new("validate");
        let dual = spec(
            FileSystem::Fat32,
            PartitionScheme::Mbr,
            BootMode::Dual,
            "LIVE MEDIA",
        );
        let mut plan = planned_with(&dir, live_image("4.07", "2.12"), &dual, true).expect("plan");
        assert!(plan.validation().is_some());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let cancel = CancellationToken::new();
        let mut copies = plan
            .copy_files(&root, &cancel, &mut |_, _| {}, &mut |_| {})
            .expect("copy");
        let mut log = Vec::new();
        uefi_validation::finalize(
            &root,
            plan.validation().expect("validation"),
            &mut copies,
            &mut |line| log.push(line),
        )
        .expect("finalize");

        let list = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let mut lines = list.lines();
        let header = lines.next().expect("header");
        let (mut total, mut names) = (0u64, Vec::new());
        for line in lines {
            let (sum, name) = line.split_once("  ./").expect("md5sum line");
            let bytes = std::fs::read(root.join(name)).expect("listed file");
            assert_eq!(sum, crate::hex_lower(&Md5::digest(&bytes)), "{name}");
            total += bytes.len() as u64;
            names.push(name.to_owned());
        }
        assert_eq!(header, format!("# md5sum_totalbytes = 0x{total:x}"));
        // The patched configuration is listed with the patched bytes.
        let isolinux = std::fs::read(root.join("isolinux/isolinux.cfg")).expect("isolinux.cfg");
        assert!(String::from_utf8_lossy(&isolinux).contains("LIVE\\x20MEDIA"));
        assert!(names.iter().any(|name| name == "isolinux/isolinux.cfg"));
        // The loader moved aside is listed as moved, and the validator is not.
        assert!(names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("efi/boot/bootx64_original.efi")));
        assert!(!names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("efi/boot/bootx64.efi")));
        // What Rufust made is not the image's to list.
        assert!(!names
            .iter()
            .any(|name| name == "ldlinux.sys" || name == "syslinux.cfg" || name == "md5sum.txt"));
        assert!(log.iter().any(|line| line.contains("Created md5sum.txt")));
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn efi_image_files_are_extracted_without_replacing_files() {
        let dir = TempDir::new("efiimg");
        let fat = fat_fixture::image(
            FatKind::Fat12,
            b"EFIBOOT    ",
            &[
                ("EFI/BOOT/BOOTX64.EFI", &[9u8; 1500]),
                ("EFI/BOOT/GRUB.CFG", b"search --label Live Media\n"),
            ],
        );
        let mut image = fixture::udf(vec![
            Node::Dir(
                "boot",
                vec![Node::Dir("grub", vec![Node::Bytes("efi.img", fat)])],
            ),
            Node::Dir(
                "EFI",
                vec![Node::Dir(
                    "BOOT",
                    vec![Node::Bytes("grub.cfg", b"original\n".to_vec())],
                )],
            ),
        ]);
        let pvd = 16 * 2048;
        image[pvd] = 1;
        image[pvd + 1..pvd + 6].copy_from_slice(b"CD001");
        image[pvd + 40..pvd + 72].fill(b' ');
        let uefi = spec(
            FileSystem::Fat32,
            PartitionScheme::Gpt,
            BootMode::Uefi,
            "LIVE",
        );
        let mut plan = planned(&dir, image, &uefi).expect("UEFI through efi.img");
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let cancel = CancellationToken::new();
        let copies = plan
            .copy_files(&root, &cancel, &mut |_, _| {}, &mut |_| {})
            .expect("copy");
        assert_eq!(
            std::fs::read(root.join("EFI/BOOT/BOOTX64.EFI")).expect("loader"),
            vec![9u8; 1500]
        );
        // The image's own file wins over the FAT image's.
        assert_eq!(
            std::fs::read_to_string(root.join("EFI/BOOT/grub.cfg")).expect("cfg"),
            "original\n"
        );
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    /// Syslinux on a real FAT32 layout, in memory, the way the engines
    /// call it once the volume is unmounted.
    #[test]
    fn syslinux_installs_into_a_fat32_volume() {
        for v6 in [false, true] {
            let ld = Ldlinux::embedded(v6);
            let file = ld.file_bytes();
            let volume = fat_fixture::image(
                FatKind::Fat32,
                b"LIVE MEDIA ",
                &[("LDLINUX.SYS", &file), ("ISOLINUX/ISOLINUX.CFG", b"x")],
            );
            let data_offset = 1024 * 1024u64;
            let mut disk_bytes = vec![0u8; data_offset as usize];
            disk_bytes[0x1b8..0x1bc].copy_from_slice(&[1, 2, 3, 4]);
            disk_bytes[0x1be] = 0x80;
            disk_bytes[0x1c2] = 0x0c;
            disk_bytes.extend_from_slice(&volume);
            let disk_bytes = std::cell::RefCell::new(disk_bytes);
            let mut read = |offset: u64, buf: &mut [u8]| -> Result<(), HelperError> {
                assert_eq!(offset % 512, 0);
                assert_eq!(buf.len() % 512, 0);
                buf.copy_from_slice(
                    &disk_bytes.borrow()[offset as usize..offset as usize + buf.len()],
                );
                Ok(())
            };
            let mut write = |offset: u64, buf: &[u8]| -> Result<(), HelperError> {
                assert_eq!(offset % 512, 0);
                assert_eq!(buf.len() % 512, 0);
                disk_bytes.borrow_mut()[offset as usize..offset as usize + buf.len()]
                    .copy_from_slice(buf);
                Ok(())
            };
            let mut disk = BootDisk {
                read: &mut read,
                write: &mut write,
            };
            let final_file =
                install_syslinux(&mut disk, data_offset, v6, "/isolinux").expect("install");
            let bytes = disk_bytes.into_inner();
            // The MBR keeps its table and signature.
            assert_eq!(&bytes[..440], syslinux::MBR_SYSLINUX);
            assert_eq!(&bytes[0x1b8..0x1bc], &[1, 2, 3, 4]);
            assert_eq!((bytes[0x1be], bytes[0x1c2]), (0x80, 0x0c));
            assert_eq!(&bytes[0x1fe..0x200], &[0x55, 0xaa]);
            // The boot sector carries Syslinux's code and the partition start.
            let vbr = &bytes[data_offset as usize..data_offset as usize + 512];
            assert_eq!(
                &vbr[0x5a..0x1fe],
                &ld_patched_bss(v6, &bytes, data_offset)[0x5a..0x1fe]
            );
            assert_eq!(&vbr[0x1c..0x20], &2048u32.to_le_bytes());
            assert_eq!(&vbr[0x52..0x5a], b"FAT32   ");
            // The file reads back as the patched image followed by the ADV.
            let mut reader = |offset: u64, buf: &mut [u8]| -> io::Result<()> {
                let at = (data_offset + offset) as usize;
                buf.copy_from_slice(&bytes[at..at + buf.len()]);
                Ok(())
            };
            let fat = FatVolume::open(&mut reader).expect("FAT32");
            let entry = fat
                .find(&mut reader, "LDLINUX.SYS")
                .expect("find")
                .expect("ldlinux.sys");
            assert_eq!(
                fat.read_file(&mut reader, &entry, 1 << 20).expect("read"),
                final_file
            );
            assert_ne!(final_file, file, "the image was patched");
            assert_eq!(
                final_file[ld.sys.len()..],
                file[ld.sys.len()..],
                "the ADV is kept"
            );
        }
    }

    /// The boot sector pointer in the written VBR names ldlinux.sys's first sector.
    fn ld_patched_bss(v6: bool, bytes: &[u8], data_offset: u64) -> Vec<u8> {
        let vbr = &bytes[data_offset as usize..data_offset as usize + 512];
        let mut bss = Ldlinux::embedded(v6).bss.to_vec();
        // Copy the 8 pointer bytes the patch changed, wherever they are.
        for (index, byte) in bss.iter_mut().enumerate().take(0x1fe).skip(0x5a) {
            if *byte != vbr[index] {
                *byte = vbr[index];
            }
        }
        let changed = Ldlinux::embedded(v6)
            .bss
            .iter()
            .zip(&bss)
            .filter(|(a, b)| a != b)
            .count();
        assert!(changed <= 8, "only the sector pointer differs: {changed}");
        bss
    }

    #[test]
    fn grub2_boot_code_goes_before_the_partition() {
        let data_offset = 1024 * 1024u64;
        let disk_bytes = std::cell::RefCell::new(vec![0u8; data_offset as usize]);
        disk_bytes.borrow_mut()[0x1be] = 0x80;
        let mut read = |offset: u64, buf: &mut [u8]| -> Result<(), HelperError> {
            buf.copy_from_slice(&disk_bytes.borrow()[offset as usize..offset as usize + buf.len()]);
            Ok(())
        };
        let mut write = |offset: u64, buf: &[u8]| -> Result<(), HelperError> {
            disk_bytes.borrow_mut()[offset as usize..offset as usize + buf.len()]
                .copy_from_slice(buf);
            Ok(())
        };
        install_grub2(
            &mut BootDisk {
                read: &mut read,
                write: &mut write,
            },
            data_offset,
        )
        .expect("GRUB");
        let bytes = disk_bytes.into_inner();
        assert_eq!(&bytes[..432], MBR_GRUB2);
        assert_eq!(bytes[0x1be], 0x80);
        assert_eq!(&bytes[512..512 + GRUB2_CORE.len()], GRUB2_CORE);
        let mut tiny = |_: u64, _: &[u8]| -> Result<(), HelperError> { Ok(()) };
        let mut nothing = |_: u64, _: &mut [u8]| -> Result<(), HelperError> { Ok(()) };
        assert!(install_grub2(
            &mut BootDisk {
                read: &mut nothing,
                write: &mut tiny
            },
            32 * 1024
        )
        .is_err());
    }

    #[test]
    fn grub_assets_match_the_pinned_upstream_files() {
        let digest =
            |bytes: &[u8]| crate::hex_lower(&<sha2::Sha256 as sha2::Digest>::digest(bytes));
        assert_eq!(
            digest(GRUB2_CORE),
            "5f3ec6f568fc07e36f108463c2de0a8287e9650dd0bdd8b9879cb4faf0f13882"
        );
        assert_eq!(
            digest(MBR_GRUB2),
            "82d8879ed51b42cab56ad071eb3b0d28d60cd83d57f24fe788014a639940e41e"
        );
        assert_eq!(
            linux::grub_version(GRUB2_CORE),
            None,
            "core.img is compressed"
        );
    }
}
