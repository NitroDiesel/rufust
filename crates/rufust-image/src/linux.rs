//! How a non-Windows ISO boots, for upstream Rufus's ISO (file copy) mode.
//!
//! A port of the scan half of upstream `iso.c` (`check_iso_props`,
//! `ExtractISO(scan)`, `GetGrubVersion`, `GetGrubFs`,
//! `HasEfiImgBootLoaders`) and `syslinux.c` `GetSyslinuxVersion`: which
//! Syslinux or GRUB the image uses and in which version, where its UEFI
//! loaders are (as files, or only inside a FAT `efi.img`), and markers that
//! upstream treats as "write this ISOHybrid in DD mode only".

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use crate::fat::{FatVolume, ReadAt};
use crate::isofs::{self, IsoEntry, IsoListing};

/// UEFI architecture suffixes, in upstream's `efi_archname` order.
pub const EFI_ARCHES: [&str; 9] = [
    "",
    "ia32",
    "x64",
    "arm",
    "aa64",
    "ia64",
    "riscv64",
    "loongarch64",
    "ebc",
];
/// Syslinux configuration names upstream recognizes; the first three are
/// candidates for the configuration Syslinux loads.
const SYSLINUX_CFG: [&str; 5] = [
    "isolinux.cfg",
    "syslinux.cfg",
    "extlinux.conf",
    "txt.cfg",
    "live.cfg",
];
const ISOLINUX_BIN: [&str; 2] = ["isolinux.bin", "boot.bin"];
/// `menu.c32` and `vesamenu.c32` this small come from Syslinux 3.x or
/// older and do not run under Syslinux 4 (upstream `OLD_C32_THRESHOLD`).
const OLD_C32: [(&str, u64); 2] = [("menu.c32", 53_500), ("vesamenu.c32", 148_000)];
const GRUB_DIRS: [&str; 2] = ["boot/grub/i386-pc", "boot/grub2/i386-pc"];
/// Labels of images whose ISOHybrid must be written in DD mode (upstream
/// `suse_derivative`).
const SUSE_LABELS: [&str; 3] = ["Install-SUSE", "Install-LEAP", "openSUSE-Tumbleweed"];
/// Largest boot file read to detect a version.
const MAX_PROBE_BYTES: u64 = 16 * 1024 * 1024;
/// Largest FAT image extracted for UEFI boot.
pub const MAX_EFI_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
const SECTOR: u64 = 2048;

/// Syslinux, as the image's `isolinux.bin` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Syslinux {
    /// `major << 8 | minor`, as upstream's `sl_version`.
    pub version: u16,
    /// Upstream's `sl_version_ext`, such as `/pre1`, or empty.
    pub ext: String,
    /// The configuration Syslinux will load, with a leading `/`.
    pub config: String,
    /// Whether the image carries `ldlinux.c32` (Syslinux 5 or later).
    pub has_ldlinux_c32: bool,
    /// Pre-4.0 `menu.c32`/`vesamenu.c32` modules found on the image.
    pub old_c32: Vec<String>,
    /// openSUSE's root `syslinux.cfg` does not work and is replaced.
    pub replaces_root_config: bool,
}

impl Syslinux {
    pub fn major(&self) -> u8 {
        (self.version >> 8) as u8
    }

    pub fn minor(&self) -> u8 {
        self.version as u8
    }

    /// `6.04/pre1`-style version for messages.
    pub fn display(&self) -> String {
        format!("{}.{:02}{}", self.major(), self.minor(), self.ext)
    }
}

/// GRUB 2 for BIOS (`/boot/grub/i386-pc`), as upstream detects it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grub2 {
    /// The modules live in `/boot/grub2` instead of `/boot/grub`.
    pub nonstandard: bool,
    /// From `normal.mod`, such as `2.12`.
    pub version: Option<String>,
}

/// A FAT image holding UEFI boot files, inside the ISO.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EfiImage {
    /// The image file's path in the ISO, or `None` for the El Torito
    /// UEFI boot image.
    pub path: Option<String>,
    /// Byte offset and length of the FAT volume in the ISO file.
    pub offset: u64,
    pub length: u64,
    /// `EFI/BOOT/BOOT*.EFI` loaders the image holds.
    pub loaders: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinuxBoot {
    pub syslinux: Option<Syslinux>,
    pub grub2: Option<Grub2>,
    /// GRUB for UEFI (`grub*.efi`) and the file systems it can read.
    pub grub_efi_filesystems: Option<Vec<String>>,
    /// A root `grldr` (GRUB4DOS).
    pub grub4dos: bool,
    /// UEFI `boot*.efi` loaders stored as files.
    pub efi_loaders: Vec<String>,
    /// `efi/boot/bootx64.efi` is a broken link (a tiny stub), as on some
    /// Debian-derived images; the El Torito image holds the real one.
    pub broken_bootx64: bool,
    /// Where UEFI loaders can be extracted from when the files are
    /// missing or broken.
    pub efi_image: Option<EfiImage>,
    /// Why upstream writes this image only in DD mode, if it does.
    pub dd_only: Option<String>,
    pub has_4gb_file: bool,
}

impl LinuxBoot {
    /// Whether UEFI firmware can boot the media made from this image.
    pub fn uefi_bootable(&self) -> bool {
        (!self.efi_loaders.is_empty() && !self.broken_bootx64)
            || self
                .efi_image
                .as_ref()
                .is_some_and(|image| !image.loaders.is_empty())
    }

    /// Whether the image has a BIOS boot loader upstream knows how to install.
    pub fn bios_bootable(&self) -> bool {
        self.syslinux.is_some() || self.grub2.is_some() || self.grub4dos
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn read_entry(file: &mut File, entry: &IsoEntry) -> Option<Vec<u8>> {
    if entry.is_dir || entry.size > MAX_PROBE_BYTES {
        return None;
    }
    isofs::read_range(file, entry, 0, entry.size as usize).ok()
}

/// Inspect a listed non-Windows ISO. `label` is its volume label.
pub fn inspect(file: &mut File, listing: &IsoListing, label: Option<&str>) -> LinuxBoot {
    let mut boot = LinuxBoot::default();
    let mut configs: Vec<String> = Vec::new();
    let mut isolinux: Vec<&IsoEntry> = Vec::new();
    let mut has_ldlinux_c32 = false;
    let mut old_c32 = Vec::new();
    let mut grub_index = None;
    let mut grub_efi: Vec<&IsoEntry> = Vec::new();
    let mut efi_image_path: Option<&IsoEntry> = None;

    for entry in &listing.entries {
        let name = basename(&entry.path);
        let dir = dirname(&entry.path);
        if entry.is_dir {
            for (index, grub) in GRUB_DIRS.iter().enumerate() {
                if entry.path.eq_ignore_ascii_case(grub) && grub_index.is_none() {
                    grub_index = Some(index);
                }
            }
            if entry.path.eq_ignore_ascii_case("proxmox") {
                boot.dd_only = Some("Proxmox images boot only when written in DD mode.".into());
            }
            continue;
        }
        if dir.to_ascii_lowercase().starts_with("casper") && dir.contains("pop-os") {
            boot.dd_only = Some("Pop!_OS images boot only when written in DD mode.".into());
        }
        if entry.size >= 4 * 1024 * 1024 * 1024 {
            boot.has_4gb_file = true;
        }
        for (index, cfg) in SYSLINUX_CFG.iter().enumerate() {
            if index < 3 && name.eq_ignore_ascii_case(cfg) {
                configs.push(format!("/{}", entry.path));
            }
        }
        if ISOLINUX_BIN
            .iter()
            .any(|bin| name.eq_ignore_ascii_case(bin))
        {
            isolinux.push(entry);
        }
        if name.eq_ignore_ascii_case("ldlinux.c32") {
            has_ldlinux_c32 = true;
        }
        for (old, threshold) in OLD_C32 {
            if name.eq_ignore_ascii_case(old) && entry.size <= threshold {
                old_c32.push(format!("/{}", entry.path));
            }
        }
        if dir.is_empty() {
            if name.eq_ignore_ascii_case("grldr") {
                boot.grub4dos = true;
            }
            if name.eq_ignore_ascii_case(".miso") {
                boot.dd_only = Some("Manjaro images boot only when written in DD mode.".into());
            }
        }
        // The first efi*.img anywhere (upstream `efi_img_path`).
        let lower = name.to_ascii_lowercase();
        if efi_image_path.is_none()
            && lower.len() >= 7
            && lower.starts_with("efi")
            && lower.ends_with(".img")
        {
            efi_image_path = Some(entry);
        }
        // UEFI loaders anywhere under /efi/ (Fedora uses /efi/fedora/).
        if dir
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case("efi/"))
            || dir.eq_ignore_ascii_case("efi")
        {
            for arch in EFI_ARCHES {
                if lower == format!("boot{arch}.efi") {
                    boot.efi_loaders.push(entry.path.clone());
                    if arch == "x64" && entry.size < 256 {
                        boot.broken_bootx64 = true;
                    }
                }
                if lower == format!("grub{arch}.efi") {
                    grub_efi.push(entry);
                }
            }
        }
    }

    if let Some(label) = label {
        if SUSE_LABELS.iter().any(|prefix| label.starts_with(prefix)) {
            boot.dd_only =
                Some("openSUSE installation images boot only when written in DD mode.".into());
        }
    }

    // Syslinux: the shortest configuration path wins, as upstream.
    if !configs.is_empty() {
        let mut chosen: Option<String> = None;
        let mut replaces_root_config = false;
        for config in &configs {
            if config.eq_ignore_ascii_case("/boot/i386/loader/isolinux.cfg")
                || config.eq_ignore_ascii_case("/boot/x86_64/loader/isolinux.cfg")
            {
                chosen = Some(config.clone());
                replaces_root_config = true;
                break;
            }
            if chosen
                .as_ref()
                .is_none_or(|current| current.len() >= config.len())
            {
                chosen = Some(config.clone());
            }
        }
        let config = chosen.unwrap_or_default();
        let config_dir = config
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
            .to_owned();
        let mut version: Option<(u16, String, String)> = None;
        for entry in &isolinux {
            let Some(bytes) = read_entry(file, entry) else {
                continue;
            };
            let Some((found, ext)) = syslinux_version(&bytes) else {
                continue;
            };
            match &version {
                None => version = Some((found, ext, entry.path.clone())),
                Some((current, current_ext, _)) if *current != found || *current_ext != ext => {
                    // Prefer the isolinux.bin beside the configuration.
                    let prefix = config_dir.trim_start_matches('/');
                    if entry.path.len() >= prefix.len()
                        && entry.path[..prefix.len()].eq_ignore_ascii_case(prefix)
                    {
                        version = Some((found, ext, entry.path.clone()));
                    }
                }
                Some(_) => {}
            }
        }
        let (version, ext) = match version {
            Some((version, ext, _)) => (version, ext),
            // Upstream forces the embedded version it would use.
            None if has_ldlinux_c32 => (0x0604, "/pre1".to_owned()),
            None => (0x0407, String::new()),
        };
        boot.syslinux = Some(Syslinux {
            version,
            ext,
            config,
            has_ldlinux_c32,
            old_c32,
            replaces_root_config,
        });
    }

    if let Some(index) = grub_index {
        let module = format!("{}/normal.mod", GRUB_DIRS[index]);
        let version = listing
            .find(&module)
            .and_then(|entry| read_entry(file, entry))
            .and_then(|bytes| grub_version(&bytes));
        boot.grub2 = Some(Grub2 {
            nonstandard: index > 0,
            version,
        });
    }

    if !grub_efi.is_empty() {
        let mut filesystems = Vec::new();
        for entry in grub_efi {
            if let Some(bytes) = read_entry(file, entry) {
                for fs in grub_filesystems(&bytes) {
                    if !filesystems.contains(&fs) {
                        filesystems.push(fs);
                    }
                }
            }
        }
        if !filesystems.iter().any(|fs| fs == "fat") {
            boot.dd_only.get_or_insert_with(|| {
                "Its UEFI GRUB cannot read FAT, so it boots only when written in DD mode.".into()
            });
        }
        boot.grub_efi_filesystems = Some(filesystems);
    }

    // UEFI loaders inside a FAT image, when the files are missing or broken.
    if boot.efi_loaders.is_empty() || boot.broken_bootx64 {
        let candidate = if boot.broken_bootx64 {
            el_torito_efi(file)
                .ok()
                .flatten()
                .map(|(offset, length)| (None, offset, length))
        } else {
            efi_image_path
                .and_then(|entry| {
                    contiguous(entry).map(|offset| (Some(entry.path.clone()), offset, entry.size))
                })
                .or_else(|| {
                    el_torito_efi(file)
                        .ok()
                        .flatten()
                        .map(|(offset, length)| (None, offset, length))
                })
        };
        if let Some((path, offset, length)) = candidate {
            if let Ok(Some((offset, length, loaders))) = efi_image_loaders(file, offset, length) {
                if !loaders.is_empty() {
                    boot.efi_image = Some(EfiImage {
                        path,
                        offset,
                        length,
                        loaders,
                    });
                }
            }
        }
    }
    boot
}

/// The start of a file stored as one extent, as `efi.img` always is.
fn contiguous(entry: &IsoEntry) -> Option<u64> {
    match entry.extents.as_slice() {
        [single] if single.len >= entry.size => single.offset,
        _ => None,
    }
}

/// A reader over `[offset, offset + length)` of the ISO file.
pub fn image_reader(
    file: &mut File,
    offset: u64,
    length: u64,
) -> impl FnMut(u64, &mut [u8]) -> io::Result<()> + '_ {
    move |at, buf| {
        if at
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > length)
        {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past the FAT image",
            ));
        }
        file.seek(SeekFrom::Start(offset + at))?;
        file.read_exact(buf)
    }
}

/// Open the FAT volume of an EFI image, skipping an MBR as upstream does,
/// and list its `EFI/BOOT/BOOT*.EFI` loaders. Returns the volume's own
/// offset and length within the ISO.
pub fn efi_image_loaders(
    file: &mut File,
    offset: u64,
    length: u64,
) -> io::Result<Option<(u64, u64, Vec<String>)>> {
    if !(512..=MAX_EFI_IMAGE_BYTES).contains(&length) {
        return Ok(None);
    }
    let mut first = [0u8; 512];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut first)?;
    let (offset, length) = if first[0x1fe] == 0x55
        && first[0x1ff] == 0xaa
        && first[0x1be] == 0x80
        && matches!(first[0x1c2], 0x01 | 0x04 | 0x06 | 0x0b | 0x0c | 0x0e | 0xef)
    {
        let lba = u64::from(u32::from_le_bytes([
            first[0x1c6],
            first[0x1c7],
            first[0x1c8],
            first[0x1c9],
        ]));
        let skip = lba * 512;
        if skip >= length {
            return Ok(None);
        }
        (offset + skip, length - skip)
    } else {
        (offset, length)
    };
    let mut read = image_reader(file, offset, length);
    let read: &mut ReadAt<'_> = &mut read;
    let Ok(volume) = FatVolume::open(read) else {
        return Ok(None);
    };
    // The El Torito entry often understates its size; trust the FAT.
    let length = volume.size_bytes().min(length);
    let Ok(Some(dir)) = volume.find(read, "EFI/BOOT") else {
        return Ok(Some((offset, length, Vec::new())));
    };
    if !dir.is_dir {
        return Ok(Some((offset, length, Vec::new())));
    }
    let mut loaders = Vec::new();
    for entry in volume.read_dir(read, dir.cluster)? {
        let lower = entry.name.to_ascii_lowercase();
        if !entry.is_dir
            && EFI_ARCHES
                .iter()
                .skip(1)
                .any(|arch| lower == format!("boot{arch}.efi"))
        {
            loaders.push(format!("EFI/BOOT/{}", entry.name));
        }
    }
    Ok(Some((offset, length, loaders)))
}

/// The El Torito boot image for UEFI (platform 0xEF): its byte offset, and
/// a length that covers the FAT volume (read from its boot sector, since the
/// catalog's sector count is often 0 or 1).
pub fn el_torito_efi(file: &mut File) -> io::Result<Option<(u64, u64)>> {
    let iso_size = file.metadata()?.len();
    let mut descriptor = [0u8; 0x4b];
    let mut catalog_lba = None;
    for sector in 17..48u64 {
        file.seek(SeekFrom::Start(sector * SECTOR))?;
        if file.read_exact(&mut descriptor).is_err() || &descriptor[1..6] != b"CD001" {
            break;
        }
        if descriptor[0] == 0 && descriptor[7..30].starts_with(b"EL TORITO SPECIFICATION") {
            catalog_lba = Some(u32::from_le_bytes([
                descriptor[0x47],
                descriptor[0x48],
                descriptor[0x49],
                descriptor[0x4a],
            ]));
            break;
        }
        if descriptor[0] == 255 {
            break;
        }
    }
    let Some(lba) = catalog_lba else {
        return Ok(None);
    };
    let mut catalog = [0u8; SECTOR as usize];
    file.seek(SeekFrom::Start(u64::from(lba) * SECTOR))?;
    if file.read_exact(&mut catalog).is_err()
        || catalog[0] != 1
        || catalog[0x1e..0x20] != [0x55, 0xaa]
    {
        return Ok(None);
    }
    let image_at = |entry: &[u8]| {
        u64::from(u32::from_le_bytes([
            entry[8], entry[9], entry[10], entry[11],
        ]))
    };
    let mut found = None;
    if catalog[1] == 0xef && catalog[0x20] == 0x88 {
        found = Some(image_at(&catalog[0x20..0x40]));
    }
    let mut at = 0x40;
    while found.is_none() && at + 32 <= catalog.len() {
        let header = &catalog[at..at + 32];
        if header[0] != 0x90 && header[0] != 0x91 {
            break;
        }
        let platform = header[1];
        let count = usize::from(u16::from_le_bytes([header[2], header[3]]));
        at += 32;
        for _ in 0..count {
            if at + 32 > catalog.len() {
                break;
            }
            let entry = &catalog[at..at + 32];
            if platform == 0xef && entry[0] == 0x88 && found.is_none() {
                found = Some(image_at(entry));
            }
            at += 32;
        }
        if header[0] == 0x91 {
            break;
        }
    }
    let Some(start) = found.map(|lba| lba * SECTOR) else {
        return Ok(None);
    };
    if start + 512 > iso_size {
        return Ok(None);
    }
    Ok(Some((start, (iso_size - start).min(MAX_EFI_IMAGE_BYTES))))
}

/// Upstream `GetSyslinuxVersion`: the `ISOLINUX x.yz` or `SYSLINUX x.yz`
/// string of a Syslinux binary, as `(major << 8 | minor, extra)`.
pub fn syslinux_version(buf: &[u8]) -> Option<(u16, String)> {
    const LINUX: &[u8] = b"LINUX ";
    if buf.len() < 256 {
        return None;
    }
    let mut i = 64;
    while i < buf.len() - 64 {
        if &buf[i..i + LINUX.len()] != LINUX
            || !(&buf[i - 3..i] == b"ISO" || &buf[i - 3..i] == b"SYS")
        {
            i += 1;
            continue;
        }
        let start = i + LINUX.len();
        // The rest of the string, up to its NUL.
        let end = buf[start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(buf.len(), |n| start + n);
        let text = &buf[start..end];
        let (major, rest) = parse_number(text);
        let version = match (major, rest.first()) {
            (Some(major), Some(_)) if major < 256 => {
                let (minor, _) = parse_number(&rest[1..]);
                minor
                    .filter(|minor| *minor < 256)
                    .map(|minor| ((major << 8) + minor) as u16)
            }
            _ => None,
        };
        let Some(version) = version.filter(|v| *v != 0) else {
            i += 1;
            continue;
        };
        // `p` is the text after "x.yz".
        let major_len = text.iter().take_while(|b| b.is_ascii_digit()).count();
        let minor_len = text[major_len + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let after = &text[major_len + 1 + minor_len..];
        let mut extra: Vec<u8> = Vec::with_capacity(after.len() + 1);
        extra.push(b'/');
        extra.extend_from_slice(after.get(1..).unwrap_or(&[]));
        // Remove a duplicated "x.yz-" prefix, as in "6.04 6.04-pre1".
        let mut j = 0;
        while j < text.len() && j + 1 < extra.len() && text[j] == extra[1 + j] && text[j] != b' ' {
            j += 1;
        }
        if extra.get(j + 1) == Some(&b'-') {
            j += 1;
        }
        if j >= 4 {
            extra = extra.split_off(j);
            extra[0] = b'/';
        }
        while extra.len() > 1 && matches!(extra.last(), Some(b' ' | b'*')) {
            extra.pop();
        }
        for byte in extra.iter_mut().skip(1) {
            if b"<>:|*?\\/".contains(byte) {
                *byte = b'_';
            }
        }
        let extra = if extra.len() <= 1 {
            String::new()
        } else {
            String::from_utf8_lossy(&extra).into_owned()
        };
        return Some((version, extra));
    }
    None
}

fn parse_number(text: &[u8]) -> (Option<u32>, &[u8]) {
    let digits = text.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 6 {
        return (None, text);
    }
    let value = std::str::from_utf8(&text[..digits])
        .ok()
        .and_then(|s| s.parse().ok());
    (value, &text[digits..])
}

/// Upstream `GetGrubVersion`: the version after `GRUB  version ` (or
/// Fedora's single-space spelling) in a GRUB module or EFI binary.
pub fn grub_version(buf: &[u8]) -> Option<String> {
    // The printf format in the binary, followed by the version string.
    const MARKERS: [&[u8]; 2] = [b"GRUB  version %s", b"GRUB version %s"];
    let mut found = None;
    for i in 0..buf.len().saturating_sub(32) {
        for marker in MARKERS {
            if buf[i..].starts_with(marker) {
                let mut start = i + marker.len() + 1;
                // CentOS adds a newline before the NUL.
                if buf.get(start) == Some(&0) {
                    start += 1;
                }
                let end = buf[start..]
                    .iter()
                    .position(|&b| b == 0)
                    .map_or(buf.len(), |n| start + n);
                let version: String = String::from_utf8_lossy(&buf[start..end.min(start + 64)])
                    .trim()
                    .to_owned();
                found = Some(version);
            }
        }
    }
    found.filter(|version| !version.is_empty() && !version.starts_with('0'))
}

/// Upstream `GetGrubFs`: file systems a GRUB EFI binary embeds, from its
/// `fshelp\0<name>` strings.
pub fn grub_filesystems(buf: &[u8]) -> Vec<String> {
    const MARKER: &[u8] = b"fshelp\0";
    let mut out = Vec::new();
    let mut i = 0;
    while i + MARKER.len() < buf.len() {
        if buf[i..].starts_with(MARKER) {
            let start = i + MARKER.len();
            let end = buf[start..]
                .iter()
                .position(|&b| b == 0)
                .map_or(buf.len(), |n| start + n);
            if end > start && end - start < 12 {
                let name = String::from_utf8_lossy(&buf[start..end]).to_ascii_lowercase();
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            i = start;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat::{fixture as fat_fixture, FatKind};
    use crate::isofs::fixture::{udf, Node};

    fn with_version(text: &str) -> Vec<u8> {
        let mut bytes = vec![0u8; 512];
        bytes[100..100 + text.len()].copy_from_slice(text.as_bytes());
        bytes
    }

    #[test]
    fn syslinux_versions_parse_like_upstream() {
        assert_eq!(
            syslinux_version(&with_version("ISOLINUX 6.04 6.04-pre1  ")),
            Some((0x0604, "/pre1".into()))
        );
        assert_eq!(
            syslinux_version(&with_version("ISOLINUX 4.07  ")),
            Some((0x0407, String::new()))
        );
        assert_eq!(
            syslinux_version(&with_version("ISOLINUX 6.03 2014-10-06*")),
            Some((0x0603, "/2014-10-06".into()))
        );
        assert_eq!(
            syslinux_version(&with_version("ISOLINUX 3.86 Debian-2010-04-16 ")),
            Some((0x0356, "/Debian-2010-04-16".into()))
        );
        assert_eq!(syslinux_version(&with_version("XXLINUX 6.04 ")), None);
        assert_eq!(syslinux_version(&[0u8; 100]), None);
    }

    #[test]
    fn grub_versions_and_filesystems_are_read_from_binaries() {
        let mut module = vec![0u8; 256];
        module[40..61].copy_from_slice(b"GRUB  version %s\x002.12");
        assert_eq!(grub_version(&module).as_deref(), Some("2.12"));
        let mut fedora = vec![0u8; 256];
        fedora[40..60].copy_from_slice(b"GRUB version %s\x002.06");
        assert_eq!(grub_version(&fedora).as_deref(), Some("2.06"));
        let mut centos = vec![0u8; 256];
        centos[40..63].copy_from_slice(b"GRUB  version %s\n\x002.02~");
        assert_eq!(grub_version(&centos).as_deref(), Some("2.02~"));
        assert_eq!(grub_version(&[0u8; 256]), None);
        let mut efi = vec![0u8; 256];
        efi[10..21].copy_from_slice(b"fshelp\0fat\0");
        efi[60..75].copy_from_slice(b"fshelp\0iso9660\0");
        assert_eq!(
            grub_filesystems(&efi),
            vec!["fat".to_owned(), "iso9660".to_owned()]
        );
    }

    fn listed(name: &str, bytes: &[u8]) -> (File, IsoListing, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("rufust-linux-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("write fixture");
        let mut file = File::open(&path).expect("open fixture");
        let listing = isofs::list(&mut file).expect("list").expect("listing");
        (file, listing, path)
    }

    #[test]
    fn syslinux_and_grub_images_are_recognized() {
        let isolinux = with_version("ISOLINUX 6.03 2014-10-06 ");
        let mut normal = vec![0u8; 300];
        normal[50..71].copy_from_slice(b"GRUB  version %s\x002.12");
        let (mut file, listing, path) = listed(
            "syslinux",
            &udf(vec![
                Node::Dir(
                    "isolinux",
                    vec![
                        Node::Bytes("isolinux.bin", isolinux),
                        Node::Bytes("isolinux.cfg", b"default live\n".to_vec()),
                        Node::File("ldlinux.c32", 1000),
                        Node::File("vesamenu.c32", 1000),
                    ],
                ),
                Node::Dir(
                    "boot",
                    vec![Node::Dir(
                        "grub",
                        vec![Node::Dir(
                            "i386-pc",
                            vec![Node::Bytes("normal.mod", normal)],
                        )],
                    )],
                ),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4000)])],
                ),
            ]),
        );
        let boot = inspect(&mut file, &listing, Some("DEBIAN"));
        std::fs::remove_file(path).expect("remove fixture");
        let syslinux = boot.syslinux.clone().expect("syslinux");
        assert_eq!(syslinux.version, 0x0603);
        assert_eq!(syslinux.config, "/isolinux/isolinux.cfg");
        assert!(syslinux.has_ldlinux_c32);
        assert_eq!(syslinux.old_c32, vec!["/isolinux/vesamenu.c32".to_owned()]);
        assert_eq!(
            boot.grub2,
            Some(Grub2 {
                nonstandard: false,
                version: Some("2.12".into())
            })
        );
        assert_eq!(boot.efi_loaders, vec!["efi/boot/bootx64.efi".to_owned()]);
        assert!(boot.uefi_bootable() && boot.bios_bootable());
        assert!(boot.efi_image.is_none());
        assert!(boot.dd_only.is_none());
    }

    #[test]
    fn efi_loaders_only_in_a_fat_image_are_found() {
        let fat = fat_fixture::image(
            FatKind::Fat12,
            b"EFIBOOT    ",
            &[("EFI/BOOT/BOOTX64.EFI", &[1u8; 700])],
        );
        let (mut file, listing, path) = listed(
            "efiimg",
            &udf(vec![Node::Dir(
                "boot",
                vec![Node::Dir("grub", vec![Node::Bytes("efi.img", fat)])],
            )]),
        );
        let boot = inspect(&mut file, &listing, None);
        std::fs::remove_file(path).expect("remove fixture");
        let image = boot.efi_image.as_ref().expect("EFI image");
        assert_eq!(image.path.as_deref(), Some("boot/grub/efi.img"));
        assert_eq!(image.loaders, vec!["EFI/BOOT/BOOTX64.EFI".to_owned()]);
        assert!(boot.efi_loaders.is_empty());
        assert!(boot.uefi_bootable());
        assert!(!boot.bios_bootable());
    }

    #[test]
    fn dd_only_markers_follow_upstream() {
        let (mut file, listing, path) = listed("manjaro", &udf(vec![Node::File(".miso", 1)]));
        let boot = inspect(&mut file, &listing, None);
        assert!(boot.dd_only.is_some());
        let boot = inspect(
            &mut file,
            &IsoListing::default(),
            Some("openSUSE-Tumbleweed-DVD"),
        );
        assert!(boot.dd_only.is_some());
        std::fs::remove_file(path).expect("remove fixture");

        let mut grub = vec![0u8; 300];
        grub[10..26].copy_from_slice(b"fshelp\0iso9660\0\0");
        let (mut file, listing, path) = listed(
            "grub-efi",
            &udf(vec![Node::Dir(
                "EFI",
                vec![Node::Dir(
                    "BOOT",
                    vec![
                        Node::File("BOOTx64.EFI", 3000),
                        Node::Bytes("grubx64.efi", grub),
                    ],
                )],
            )]),
        );
        let boot = inspect(&mut file, &listing, None);
        std::fs::remove_file(path).expect("remove fixture");
        assert_eq!(boot.grub_efi_filesystems, Some(vec!["iso9660".to_owned()]));
        assert!(boot.dd_only.is_some());
    }
}
