//! Upstream Rufus's "Use 'Windows CA 2023' signed bootloaders" option.
//!
//! Windows 11 25H2 media still boots through loaders signed with the
//! Microsoft Windows Production PCA 2011, which PCs that have revoked that
//! certificate refuse. The Setup image of `sources/boot.wim` also carries
//! the same loaders signed with the 'Windows UEFI CA 2023' certificate in
//! `Windows\Boot\EFI_EX` and `Windows\Boot\Fonts_EX`. Upstream's
//! `ApplyWindowsCustomization` (`src/wue.c`) extracts both folders from
//! image 2 (image 1 of unofficial media) and then, on the media:
//!
//! 1. copies every file of `Fonts_EX` over `efi\microsoft\boot\fonts`,
//!    with `_EX` removed from the name (adding the ones that are missing);
//! 2. copies `EFI_EX\bootmgfw_EX.efi` over the first of
//!    `efi\boot\boot{ia32,x64,arm,aa64,ia64,riscv64,loongarch64,ebc}.efi`
//!    that exists;
//! 3. copies `EFI_EX\bootmgr_EX.efi` over `\bootmgr.efi`, when it exists
//!    (26H2 has none).
//!
//! The option is offered for Windows 11 media of build 26200 or later.
//! This module reads and plans; the helper writes. [`Replacement`] lists
//! every file the option changes, for later runtime media validation.

use std::fs::File;
use std::io;

use crate::isofs::IsoListing;
use crate::wim_read::{Image, IsoFileReader, Wim};

/// Upstream offers the option from this build (25H2) on.
pub const MIN_BUILD: u32 = 26200;
pub const BOOT_WIM: &str = "sources/boot.wim";
const EFI_EX: &str = "Windows/Boot/EFI_EX";
const FONTS_EX: &str = "Windows/Boot/Fonts_EX";
const BOOTMGFW_EX: &str = "bootmgfw_EX.efi";
const BOOTMGR_EX: &str = "bootmgr_EX.efi";
const FONTS_DIR: &str = "efi/microsoft/boot/fonts";
/// Upstream's `efi_archname` without its empty first entry, in its order.
const EFI_ARCH_NAMES: [&str; 8] = [
    "ia32",
    "x64",
    "arm",
    "aa64",
    "ia64",
    "riscv64",
    "loongarch64",
    "ebc",
];
const MIB: u64 = 1024 * 1024;
/// The real files are at most a few megabytes each, 17 MiB in all.
const MAX_FILE_BYTES: u64 = 64 * MIB;
const MAX_TOTAL_BYTES: u64 = 256 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Font,
    BootLoader,
    BootManager,
}

/// One file the option writes to the media.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replacement {
    pub role: Role,
    /// The file in the WIM image, such as `Windows/Boot/EFI_EX/bootmgfw_EX.efi`.
    pub source: String,
    /// Where it goes on the media, `/`-separated and in the case the image
    /// uses for the file or its folder.
    pub destination: String,
    /// The 2023-signed contents, or why the file cannot be written; upstream
    /// logs a warning for those and carries on.
    pub contents: Result<Vec<u8>, String>,
}

impl Replacement {
    /// Upstream's warning when the copy fails.
    pub fn warning(&self, reason: &str) -> String {
        match self.role {
            Role::Font => format!("WARNING: Could not copy '{}': {reason}", self.destination),
            Role::BootLoader | Role::BootManager => format!(
                "WARNING: Could not replace '{}': {reason}",
                self.destination
                    .rsplit('/')
                    .next()
                    .unwrap_or(&self.destination)
            ),
        }
    }
}

/// What the option will do for one image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bootloaders {
    /// The `boot.wim` image the files come from.
    pub image_index: u32,
    /// Lines upstream logs when it opens `boot.wim`.
    pub notes: Vec<String>,
    /// The files to write, or why they could not be extracted, in which
    /// case upstream ignores the option.
    pub files: Result<Vec<Replacement>, String>,
}

/// Upstream's log lines after `count` files were replaced.
pub fn replaced_log(count: usize) -> Vec<String> {
    vec![
        format!(
            "Replaced {count} EFI bootloader files with 'Windows UEFI CA 2023' compatible versions."
        ),
        "Note that to boot this media, you must have a system where the 'Windows UEFI CA 2023'"
            .into(),
        "Secure Boot certificate has been installed.".into(),
        "If needed, this can be accomplished using Mosby [https://github.com/pbatard/Mosby],"
            .into(),
        "which can be found, ready to use, in the UEFI Shell ISO images downloaded by Rufus."
            .into(),
    ]
}

/// Upstream's line when the folders cannot be extracted.
pub const IGNORED_LOG: &str = "Could not extract 2023 signed UEFI bootloaders - Ignoring option";

/// Open `sources/boot.wim` of the image and extract the 2023-signed files.
/// An error means `boot.wim` itself cannot be read, which upstream treats
/// as a failure of the whole customization; a failure to extract the files
/// is reported in [`Bootloaders::files`] instead.
pub fn extract(file: &mut File, listing: &IsoListing) -> io::Result<Bootloaders> {
    let entry = listing
        .find(BOOT_WIM)
        .filter(|entry| !entry.is_dir)
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the image has no sources/boot.wim")
        })?;
    let size = entry.size;
    let mut wim = Wim::open(IsoFileReader { file, entry }, size)?;
    Ok(extract_from(&mut wim, listing))
}

/// [`extract`] for an open WIM.
pub fn extract_from<R: crate::wim_read::ReadAt>(
    wim: &mut Wim<R>,
    listing: &IsoListing,
) -> Bootloaders {
    let mut notes = Vec::new();
    // Setup is image 2 of official media; some unofficial ISOs have only one.
    let image_index = if wim.image_count() >= 2 {
        2
    } else {
        notes.extend([
            "WARNING: This image appears to be an UNOFFICIAL Windows ISO!".to_owned(),
            "Rufus recommends that you only use OFFICIAL retail Microsoft Windows images, such as"
                .into(),
            "the ones that can be downloaded through the download facility of this application."
                .into(),
        ]);
        1
    };
    let files = read_files(wim, image_index, listing).map_err(|error| error.to_string());
    Bootloaders {
        image_index,
        notes,
        files,
    }
}

fn read_files<R: crate::wim_read::ReadAt>(
    wim: &mut Wim<R>,
    index: u32,
    listing: &IsoListing,
) -> io::Result<Vec<Replacement>> {
    let image = wim.image(index)?;
    let folder = |image: &Image, path: &str| {
        image
            .lookup(path)?
            .filter(|entry| entry.is_dir())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("boot.wim image {index} has no {path}"),
                )
            })
    };
    let efi_ex = folder(&image, EFI_EX)?;
    let fonts_ex = folder(&image, FONTS_EX)?;

    let mut fonts = image.children(&fonts_ex)?;
    fonts.retain(|font| font.is_file());
    fonts.sort_by_key(|font| font.name.to_lowercase());
    let loaders = image.children(&efi_ex)?;
    let loader = |name: &str| {
        loaders
            .iter()
            .find(|entry| entry.is_file() && entry.name.eq_ignore_ascii_case(name))
            .cloned()
    };

    let mut total = 0u64;
    let mut read = |wim: &mut Wim<R>, entry: &crate::wim_read::Dentry| -> io::Result<Vec<u8>> {
        let bytes = wim.read_file(entry, MAX_FILE_BYTES)?;
        total += bytes.len() as u64;
        if total > MAX_TOTAL_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the 2023 signed files are implausibly large",
            ));
        }
        Ok(bytes)
    };

    let mut files = Vec::new();
    for font in &fonts {
        let source = format!("{FONTS_EX}/{}", font.name);
        let contents = read(wim, font)?;
        let (destination, contents) = match font_destination(listing, &font.name) {
            Ok(destination) => (destination, Ok(contents)),
            Err(reason) => (format!("{FONTS_DIR}/{}", font.name), Err(reason)),
        };
        files.push(Replacement {
            role: Role::Font,
            source,
            destination,
            contents,
        });
    }
    if let Some(destination) = EFI_ARCH_NAMES
        .iter()
        .find_map(|arch| {
            listing
                .find(&format!("efi/boot/boot{arch}.efi"))
                .filter(|e| !e.is_dir)
        })
        .map(|entry| entry.path.clone())
    {
        let contents = match loader(BOOTMGFW_EX) {
            Some(entry) => Ok(read(wim, &entry)?),
            None => Err(format!("boot.wim has no {EFI_EX}/{BOOTMGFW_EX}")),
        };
        files.push(Replacement {
            role: Role::BootLoader,
            source: format!("{EFI_EX}/{BOOTMGFW_EX}"),
            destination,
            contents,
        });
    }
    if let Some(entry) = loader(BOOTMGR_EX) {
        files.push(Replacement {
            role: Role::BootManager,
            source: format!("{EFI_EX}/{BOOTMGR_EX}"),
            destination: listing
                .find("bootmgr.efi")
                .map_or_else(|| "bootmgr.efi".to_owned(), |entry| entry.path.clone()),
            contents: Ok(read(wim, &entry)?),
        });
    }
    Ok(files)
}

/// Where a `Fonts_EX` file goes: `_EX` removed from its name, in the
/// media's fonts folder. Names that are not plain file names are refused.
fn font_destination(listing: &IsoListing, name: &str) -> Result<String, String> {
    let target = name.replace("_EX", "");
    if target.is_empty()
        || target == "."
        || target == ".."
        || target.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
    {
        return Err(format!("'{name}' is not a valid file name"));
    }
    let wanted = format!("{FONTS_DIR}/{target}");
    if let Some(existing) = listing.find(&wanted).filter(|entry| !entry.is_dir) {
        return Ok(existing.path.clone());
    }
    Ok(match listing.find(FONTS_DIR).filter(|entry| entry.is_dir) {
        Some(folder) => format!("{}/{target}", folder.path),
        None => wanted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isofs::IsoEntry;
    use crate::wim_read::fixture;

    fn listing(paths: &[&str]) -> IsoListing {
        IsoListing {
            entries: paths
                .iter()
                .map(|path| IsoEntry {
                    path: path.trim_end_matches('/').to_owned(),
                    size: 1,
                    is_dir: path.ends_with('/'),
                    extents: Vec::new(),
                })
                .collect(),
            udf: true,
        }
    }

    fn media() -> IsoListing {
        listing(&[
            "bootmgr.efi",
            "EFI/",
            "EFI/Boot/",
            "EFI/Boot/bootx64.efi",
            "EFI/Microsoft/",
            "EFI/Microsoft/Boot/",
            "EFI/Microsoft/Boot/Fonts/",
            "EFI/Microsoft/Boot/Fonts/wgl4_boot.ttf",
        ])
    }

    fn open(bytes: &[u8]) -> Wim<Vec<u8>> {
        Wim::open(bytes.to_vec(), bytes.len() as u64).expect("open")
    }

    fn content(path: &str, files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        files
            .iter()
            .find(|(name, _)| *name == path)
            .expect("fixture file")
            .1
            .clone()
    }

    #[test]
    fn plans_upstream_replacements_from_image_2() {
        let setup = fixture::setup_files(true);
        for bytes in [fixture::BOOT_LZX, fixture::BOOT_XPRESS] {
            let plan = extract_from(&mut open(bytes), &media());
            assert_eq!(plan.image_index, 2);
            assert!(plan.notes.is_empty());
            let files = plan.files.expect("files");
            let summary: Vec<_> = files
                .iter()
                .map(|file| (file.role, file.destination.as_str()))
                .collect();
            assert_eq!(
                summary,
                [
                    (Role::Font, "EFI/Microsoft/Boot/Fonts/segmono_boot.ttf"),
                    (Role::Font, "EFI/Microsoft/Boot/Fonts/wgl4_boot.ttf"),
                    (Role::BootLoader, "EFI/Boot/bootx64.efi"),
                    (Role::BootManager, "bootmgr.efi"),
                ]
            );
            for file in &files {
                assert_eq!(
                    file.contents.as_ref().expect("contents"),
                    &content(&file.source, &setup),
                    "{}",
                    file.source
                );
            }
        }
    }

    #[test]
    fn unofficial_single_image_media_use_image_1_and_may_lack_bootmgr() {
        // Only an arm64 loader on the media, no fonts folder.
        let media = listing(&["bootmgr.efi", "efi/", "efi/boot/", "efi/boot/bootaa64.efi"]);
        let plan = extract_from(&mut open(fixture::BOOT_SINGLE), &media);
        assert_eq!(plan.image_index, 1);
        assert!(plan.notes[0].contains("UNOFFICIAL"));
        let files = plan.files.expect("files");
        let summary: Vec<_> = files
            .iter()
            .map(|file| (file.role, file.destination.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                (Role::Font, "efi/microsoft/boot/fonts/segmono_boot.ttf"),
                (Role::Font, "efi/microsoft/boot/fonts/wgl4_boot.ttf"),
                (Role::BootLoader, "efi/boot/bootaa64.efi"),
            ]
        );
    }

    #[test]
    fn missing_folders_ignore_the_option() {
        // Image 1 of the two-image WIM is Windows PE, without EFI_EX.
        let mut wim = open(fixture::BOOT_LZX);
        let error = read_files(&mut wim, 1, &media()).expect_err("no EFI_EX");
        assert!(error.to_string().contains("EFI_EX"), "{error}");
        assert_eq!(
            IGNORED_LOG,
            "Could not extract 2023 signed UEFI bootloaders - Ignoring option"
        );
    }

    #[test]
    fn media_without_a_uefi_loader_only_get_fonts_and_bootmgr() {
        let plan = extract_from(&mut open(fixture::BOOT_LZX), &listing(&["bootmgr.efi"]));
        let roles: Vec<_> = plan.files.expect("files").iter().map(|f| f.role).collect();
        assert_eq!(roles, [Role::Font, Role::Font, Role::BootManager]);
    }

    #[test]
    fn font_names_must_be_plain_file_names() {
        let media = media();
        assert_eq!(
            font_destination(&media, "wgl4_boot_EX.ttf").as_deref(),
            Ok("EFI/Microsoft/Boot/Fonts/wgl4_boot.ttf")
        );
        assert_eq!(
            font_destination(&media, "new_EX.ttf").as_deref(),
            Ok("EFI/Microsoft/Boot/Fonts/new.ttf")
        );
        for bad in ["_EX", "..", "a\\b_EX.ttf", "c:d.ttf", "x\u{1}.ttf"] {
            assert!(font_destination(&media, bad).is_err(), "{bad}");
        }
        let replacement = Replacement {
            role: Role::BootLoader,
            source: String::new(),
            destination: "EFI/Boot/bootx64.efi".into(),
            contents: Ok(Vec::new()),
        };
        assert_eq!(
            replacement.warning("denied"),
            "WARNING: Could not replace 'bootx64.efi': denied"
        );
        assert_eq!(
            replaced_log(4)[0],
            "Replaced 4 EFI bootloader files with 'Windows UEFI CA 2023' compatible versions."
        );
    }
}
