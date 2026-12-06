//! What upstream Rufus learns from a Windows installer ISO before offering
//! the Windows User Experience options: the Windows version and editions of
//! the install image, its architecture, and the setup language.

use std::fs::File;

use crate::isofs::{self, IsoListing};
use crate::wim;
use crate::wim_split;

const INSTALL_IMAGES: [&str; 3] = [
    "sources/install.wim",
    "sources/install.esd",
    "sources/install.swm",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowsImage {
    /// 7, 8, 10, or 11, as upstream reports it (10.0 with a build above
    /// 20000 is Windows 11); 0 when the version could not be read.
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub arch: Option<WindowsArch>,
    pub editions: Vec<WindowsEdition>,
    /// Languages of the install image, such as `en-US`.
    pub languages: Vec<String>,
    /// The language of Windows Setup, from `sources/boot.wim`.
    pub setup_language: Option<String>,
    /// `bootmgr.efi` is present; upstream requires it for every option.
    pub has_bootmgr_efi: bool,
    /// The ISO ships its own `sources/$OEM$/$$/Panther/unattend.xml`, which
    /// upstream leaves alone instead of offering its options.
    pub has_panther_unattend: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsEdition {
    pub index: u32,
    pub name: String,
    pub display_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsArch {
    X86,
    Amd64,
    Arm,
    Arm64,
}

impl WindowsArch {
    /// The `processorArchitecture` of answer-file components.
    pub const fn unattend_name(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::Amd64 => "amd64",
            Self::Arm => "arm",
            Self::Arm64 => "arm64",
        }
    }

    /// `PROCESSOR_ARCHITECTURE_*` values used by the WIM index.
    fn from_wim(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::X86),
            5 => Some(Self::Arm),
            9 => Some(Self::Amd64),
            12 => Some(Self::Arm64),
            _ => None,
        }
    }
}

impl WindowsImage {
    /// Upstream's `IS_WINDOWS_1X`.
    pub fn is_windows_10_or_later(&self) -> bool {
        self.has_bootmgr_efi && self.major >= 10
    }

    /// Upstream's `IS_WINDOWS_11`.
    pub fn is_windows_11(&self) -> bool {
        self.has_bootmgr_efi && self.major >= 11
    }
}

/// Read the Windows details of an ISO whose listing has an install image.
pub fn inspect(file: &mut File, listing: &IsoListing) -> Option<WindowsImage> {
    let install = INSTALL_IMAGES.iter().find_map(|path| listing.find(path))?;
    let images = read_index(file, install).unwrap_or_default();
    let mut windows = WindowsImage {
        has_bootmgr_efi: listing.has_file("bootmgr.efi"),
        has_panther_unattend: listing.has_file("sources/$OEM$/$$/Panther/unattend.xml"),
        ..WindowsImage::default()
    };
    if let Some(first) = images.first() {
        (windows.major, windows.minor) = marketing_version(first.major, first.minor, first.build);
        windows.build = first.build;
        windows.arch = first.arch.and_then(WindowsArch::from_wim);
        windows.languages = first.languages.clone();
    }
    windows.arch = windows.arch.or_else(|| arch_from_loaders(listing));
    windows.editions = images
        .into_iter()
        .map(|image| WindowsEdition {
            index: image.index,
            name: image.name,
            display_name: image.display_name,
        })
        .collect();
    windows.setup_language = listing
        .find("sources/boot.wim")
        .and_then(|boot| read_index(file, boot).ok())
        .and_then(|images| {
            // Windows Setup is image 2 of official media.
            let setup = images
                .iter()
                .find(|image| image.index == 2)
                .or(images.first())?;
            setup.languages.first().cloned()
        });
    Some(windows)
}

fn read_index(file: &mut File, entry: &isofs::IsoEntry) -> std::io::Result<Vec<wim::WimImage>> {
    let header = isofs::read_range(file, entry, 0, wim::HEADER_BYTES)?;
    let (offset, size) = wim::xml_location(&header)?;
    let bytes = isofs::read_range(file, entry, offset, size)?;
    if bytes.len() != size {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the WIM index is truncated",
        ));
    }
    Ok(wim::images(&wim::decode_xml(&bytes)?))
}

/// A `sources/install.wim` that FAT32 media receives as `install.swm`,
/// `install2.swm`, ... parts.
#[derive(Clone, Debug)]
pub struct InstallSplit {
    pub entry: isofs::IsoEntry,
    pub plan: wim_split::SplitPlan,
}

impl InstallSplit {
    /// Path of part `index` (0-based) on the media, beside the original.
    pub fn part_path(&self, index: usize) -> String {
        let (dir, name) = self
            .entry
            .path
            .rsplit_once('/')
            .unwrap_or(("", &self.entry.path));
        let stem = &name[..name.len() - ".wim".len()];
        let part = wim_split::part_name(stem, index + 1);
        if dir.is_empty() {
            part
        } else {
            format!("{dir}/{part}")
        }
    }
}

/// `install.wim` in a `sources` directory, as upstream's `ExtractISO` looks
/// for it (`###/sources/install.wim`).
fn is_install_wim(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower == "sources/install.wim" || lower.ends_with("/sources/install.wim")
}

/// Upstream's FAT32 rule (`ExtractISO` in `src/iso.c`): FAT32 media holds
/// the image when no file exceeds `limits.max_file`, or when the only one
/// that does is `sources/install.wim` (`has_4GB_file == 0x11`), which is
/// then split. Returns that split, or why FAT32 cannot hold the image.
pub fn fat32_split(
    file: &mut File,
    listing: &IsoListing,
    limits: wim_split::SplitLimits,
) -> Result<Option<InstallSplit>, String> {
    let oversize: Vec<&isofs::IsoEntry> = listing
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && entry.size > limits.max_file)
        .collect();
    let first = match oversize[..] {
        [] => return Ok(None),
        [only] if is_install_wim(&only.path) => only,
        _ => {
            let path = oversize
                .iter()
                .find(|entry| !is_install_wim(&entry.path))
                .unwrap_or(&oversize[0])
                .path
                .as_str();
            return Err(format!(
                "{path} is larger than 4 GB, which FAT32 cannot store. Choose NTFS."
            ));
        }
    };
    let mut reader = wim_split::IsoFileReader { file, entry: first };
    match wim_split::plan(&mut reader, first.size, limits) {
        Ok(plan) => Ok(Some(InstallSplit {
            entry: first.clone(),
            plan,
        })),
        Err(error) => Err(format!(
            "{} is larger than 4 GB and cannot be split for FAT32 because {error}. Choose NTFS.",
            first.path
        )),
    }
}

/// Upstream's `PopulateWindowsVersionFromXml` adjustments.
fn marketing_version(major: u32, minor: u32, build: u32) -> (u32, u32) {
    match (major, minor) {
        (0..=5, _) | (6, 0) => (0, 0),
        (6, 1) => (7, 0),
        (6, 2) => (8, 0),
        (6, 3) => (8, 1),
        (6, 4) => (10, 0),
        (10, _) if build > 20000 => (11, minor),
        other => other,
    }
}

fn arch_from_loaders(listing: &IsoListing) -> Option<WindowsArch> {
    [
        ("efi/boot/bootaa64.efi", WindowsArch::Arm64),
        ("efi/boot/bootarm.efi", WindowsArch::Arm),
        ("efi/boot/bootx64.efi", WindowsArch::Amd64),
        ("efi/boot/bootia32.efi", WindowsArch::X86),
    ]
    .into_iter()
    .find(|(path, _)| listing.has_file(path))
    .map(|(_, arch)| arch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_follow_upstream_naming() {
        assert_eq!(marketing_version(10, 0, 19045), (10, 0));
        assert_eq!(marketing_version(10, 0, 22631), (11, 0));
        assert_eq!(marketing_version(6, 1, 7601), (7, 0));
        assert_eq!(marketing_version(6, 3, 9600), (8, 1));
        assert_eq!(marketing_version(6, 0, 6002), (0, 0));
        assert_eq!(marketing_version(5, 1, 2600), (0, 0));
    }

    #[test]
    fn reads_version_editions_and_setup_language_from_the_image() {
        use crate::isofs::fixture::{udf, Node};
        let install = crate::wim::fixture(
            r#"<WIM><IMAGE INDEX="1"><NAME>Windows 11 Home</NAME><DISPLAYNAME>Windows 11 Home</DISPLAYNAME>
<WINDOWS><ARCH>9</ARCH><VERSION><MAJOR>10</MAJOR><MINOR>0</MINOR><BUILD>26100</BUILD></VERSION></WINDOWS></IMAGE>
<IMAGE INDEX="2"><NAME>Windows 11 Pro</NAME><DISPLAYNAME>Windows 11 Pro</DISPLAYNAME>
<WINDOWS><ARCH>9</ARCH><VERSION><MAJOR>10</MAJOR><MINOR>0</MINOR><BUILD>26100</BUILD></VERSION></WINDOWS></IMAGE></WIM>"#,
        );
        let boot = crate::wim::fixture(
            r#"<WIM><IMAGE INDEX="1"><WINDOWS><LANGUAGES><LANGUAGE>en-US</LANGUAGE></LANGUAGES></WINDOWS></IMAGE>
<IMAGE INDEX="2"><WINDOWS><LANGUAGES><LANGUAGE>fr-FR</LANGUAGE></LANGUAGES></WINDOWS></IMAGE></WIM>"#,
        );
        let image = udf(vec![
            Node::File("bootmgr.efi", 1000),
            Node::Dir(
                "sources",
                vec![
                    Node::Bytes("install.wim", install),
                    Node::Bytes("boot.wim", boot),
                ],
            ),
        ]);
        let path = std::env::temp_dir().join(format!("rufust-windows-{}.iso", std::process::id()));
        std::fs::write(&path, image).expect("write fixture");
        let mut file = File::open(&path).expect("open fixture");
        let listing = isofs::list(&mut file).expect("list").expect("listing");
        let windows = inspect(&mut file, &listing).expect("Windows image");
        std::fs::remove_file(&path).expect("remove fixture");
        assert_eq!((windows.major, windows.build), (11, 26100));
        assert_eq!(windows.arch, Some(WindowsArch::Amd64));
        assert!(windows.is_windows_11());
        assert!(!windows.has_panther_unattend);
        assert_eq!(windows.setup_language.as_deref(), Some("fr-FR"));
        let names: Vec<_> = windows
            .editions
            .iter()
            .map(|e| (e.index, e.display_name.as_str()))
            .collect();
        assert_eq!(names, [(1, "Windows 11 Home"), (2, "Windows 11 Pro")]);
    }

    fn split_fixture(
        name: &str,
        extra: Vec<crate::isofs::fixture::Node>,
        solid: bool,
    ) -> Result<Option<InstallSplit>, String> {
        use crate::isofs::fixture::{udf, Node};
        use crate::wim_split::fixture::{resource_bytes, wim, Resource};
        let mut install = wim(
            vec![resource_bytes(0, 3000)],
            (1..8)
                .map(|n| Resource {
                    bytes: resource_bytes(n, 2500),
                    compressed: true,
                })
                .collect(),
            r#"<WIM><IMAGE INDEX="1"><NAME>Pro</NAME></IMAGE></WIM>"#,
            false,
            1,
        )
        .bytes;
        if solid {
            install[12..16].copy_from_slice(&0xe00u32.to_le_bytes());
        }
        let mut sources = vec![Node::Bytes("INSTALL.WIM", install)];
        sources.extend(extra);
        let image = udf(vec![
            Node::File("bootmgr", 1000),
            Node::Dir("x64", vec![Node::Dir("sources", sources)]),
        ]);
        let path =
            std::env::temp_dir().join(format!("rufust-split-{name}-{}.iso", std::process::id()));
        std::fs::write(&path, image).expect("write fixture");
        let mut file = File::open(&path).expect("open fixture");
        let listing = isofs::list(&mut file).expect("list").expect("listing");
        let limits = wim_split::SplitLimits {
            part_size: 8000,
            max_file: 8000,
        };
        let result = fat32_split(&mut file, &listing, limits);
        drop(file);
        std::fs::remove_file(&path).expect("remove fixture");
        result
    }

    #[test]
    fn fat32_splits_only_a_lone_oversize_install_wim() {
        let split = split_fixture("plain", vec![], false)
            .expect("splittable")
            .expect("split needed");
        assert!(split.plan.part_count() >= 3);
        assert_eq!(split.part_path(0), "x64/sources/INSTALL.swm");
        assert_eq!(split.part_path(1), "x64/sources/INSTALL2.swm");

        let error = split_fixture("solid", vec![], true).expect_err("solid WIM");
        assert!(
            error.contains("solid") && error.contains("Choose NTFS"),
            "{error}"
        );

        use crate::isofs::fixture::Node;
        let error = split_fixture("other", vec![Node::File("big.bin", 9000)], false)
            .expect_err("another oversize file");
        assert!(
            error.starts_with("x64/sources/big.bin is larger"),
            "{error}"
        );
    }

    #[test]
    fn small_files_need_no_split() {
        use crate::isofs::fixture::{udf, Node};
        let path = std::env::temp_dir().join(format!("rufust-nosplit-{}.iso", std::process::id()));
        std::fs::write(&path, udf(vec![Node::File("bootmgr", 1000)])).expect("write");
        let mut file = File::open(&path).expect("open");
        let listing = isofs::list(&mut file).expect("list").expect("listing");
        let split = fat32_split(&mut file, &listing, wim_split::SplitLimits::FAT32);
        drop(file);
        std::fs::remove_file(&path).expect("remove");
        assert!(matches!(split, Ok(None)));
    }

    /// Run with `RUFUST_WINDOWS_ISO=/path/to.iso cargo test -- --ignored`.
    #[test]
    #[ignore = "needs a real Windows ISO"]
    fn reads_a_real_windows_iso() {
        let path = std::env::var("RUFUST_WINDOWS_ISO").expect("RUFUST_WINDOWS_ISO");
        let mut file = File::open(path).expect("open ISO");
        let listing = isofs::list(&mut file).expect("read ISO").expect("listing");
        let windows = inspect(&mut file, &listing).expect("Windows ISO");
        eprintln!("{windows:#?}");
        assert!(windows.major >= 10 && windows.build > 0);
        assert!(!windows.editions.is_empty());
        assert!(windows.setup_language.is_some());
    }
}
