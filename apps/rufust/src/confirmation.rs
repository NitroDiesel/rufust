//! What the destructive confirmation says about the source, the media to be
//! made, and the partitions that will be lost. Shared with its
//! non-destructive UI fixture.

use rufust_core::plan::{
    BootMode, ImageSource, ImageSourceKind, OperationPlan, PartitionScheme, WriteMode,
};
use rufust_image::format_size;

/// Starts the paragraph that `source_details` writes.
const IMAGE_LINE: &str = "Image: ";

/// The confirmation's paragraphs, and whether each holds the image's path.
pub fn paragraphs(body: &str) -> impl Iterator<Item = (&str, bool)> {
    body.split("\n\n")
        .map(|text| (text, text.starts_with(IMAGE_LINE)))
}

pub fn source_details(source: &ImageSource) -> String {
    let disk_size = source.decompressed_size_bytes.or_else(|| {
        matches!(
            source.kind,
            ImageSourceKind::Raw | ImageSourceKind::IsoHybrid
        )
        .then_some(source.size_bytes)
    });
    format!(
        "{IMAGE_LINE}{}\nFile size: {}\nDisk size: {}",
        source.path.display(),
        format_size(source.size_bytes),
        disk_size
            .map(format_size)
            .unwrap_or_else(|| "Unknown; bounded by target capacity".into())
    )
}

/// The BIOS boot loader a Linux image brings, which replaces Rufust's own MBR
/// choice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinuxLoader {
    Syslinux,
    Grub2,
}

/// How the media will be written, laid out, and booted. `linux_loader` is the
/// image's BIOS loader when it is not a Windows installer.
pub fn media_details(plan: &OperationPlan, linux_loader: Option<LinuxLoader>) -> String {
    if plan.write_mode == WriteMode::DdImage {
        return "Write mode: DD Image (the whole disk image, as it is)\n\
                Partitions and boot code: from the image"
            .into();
    }
    let partition = &plan.partition;
    let scheme = match partition.scheme {
        PartitionScheme::Mbr => "MBR",
        PartitionScheme::Gpt => "GPT",
        PartitionScheme::SuperFloppy => "none (Super Floppy Disk)",
    };
    let mut lines = Vec::new();
    if plan.write_mode == WriteMode::IsoFileCopy {
        lines.push("Write mode: ISO Image (file copy)".to_owned());
    }
    lines.push(format!("Partition scheme: {scheme}"));
    lines.push(format!("File system: {}", partition.filesystem.as_str()));
    let target = match partition.boot_mode {
        BootMode::Bios => Some("BIOS (CSM)"),
        BootMode::Uefi => Some("UEFI (non CSM)"),
        BootMode::Dual => Some("BIOS or UEFI"),
        BootMode::NonBootable => None,
    };
    match target {
        Some(target) => {
            lines.push(format!("Target system: {target}"));
            lines.push(format!("Boot code: {}", boot_code(plan, linux_loader)));
        }
        None => lines.push("Boot code: none; the drive will not be bootable".into()),
    }
    lines.join("\n")
}

fn boot_code(plan: &OperationPlan, linux_loader: Option<LinuxLoader>) -> &'static str {
    if plan.partition.boot_mode == BootMode::Uefi {
        return "none for BIOS; UEFI starts the loader file on the drive";
    }
    match linux_loader {
        Some(LinuxLoader::Syslinux) => "Syslinux MBR and boot record",
        Some(LinuxLoader::Grub2) => "GRUB 2 MBR and core image",
        None if plan.partition.bios.disable_rufus_mbr => "Windows 7 MBR",
        None => "Rufus MBR",
    }
}

/// What is known about the partitions the operation removes. A count that
/// could not be read is said to be unknown, never shown as an empty drive.
pub fn existing_partitions(count: Option<usize>) -> String {
    match count {
        Some(0) => "Existing partitions: none found.".into(),
        Some(1) => "Existing partitions: 1. It will be permanently removed.".into(),
        Some(count) => {
            format!("Existing partitions: {count}. All of them will be permanently removed.")
        }
        None => "Existing partitions: unknown. Rufust could not read the partition table, so \
                 assume the drive holds data."
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_bytes_are_never_presented_as_decoded_capacity() {
        let mut source = ImageSource {
            path: "/images/test.vhdx".into(),
            kind: ImageSourceKind::Vhdx,
            size_bytes: 8 * 1024 * 1024,
            decompressed_size_bytes: Some(16 * 1024 * 1024),
            sha256: None,
        };
        assert_eq!(
            source_details(&source),
            "Image: /images/test.vhdx\nFile size: 8.0 MB\nDisk size: 16.0 MB"
        );
        source.decompressed_size_bytes = None;
        for kind in [
            ImageSourceKind::Vhd,
            ImageSourceKind::Vhdx,
            ImageSourceKind::CompressedRaw,
        ] {
            source.kind = kind;
            assert!(source_details(&source).contains("Disk size: Unknown"));
        }
        for kind in [ImageSourceKind::Raw, ImageSourceKind::IsoHybrid] {
            source.kind = kind;
            assert!(source_details(&source).contains("Disk size: 8.0 MB"));
        }
    }

    #[test]
    fn only_the_paragraph_with_the_path_may_break_anywhere() {
        let source = ImageSource {
            path: "C:/Users/me/image.iso".into(),
            kind: ImageSourceKind::IsoHybrid,
            size_bytes: 1024,
            decompressed_size_bytes: None,
            sha256: None,
        };
        let body = format!("Target\nSerial\n\n{}\n\nEnd", source_details(&source));
        let parts: Vec<_> = paragraphs(&body).collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0], ("Target\nSerial", false));
        assert!(parts[1].0.contains("C:/Users/me/image.iso") && parts[1].1);
        assert_eq!(parts[2], ("End", false));
    }

    #[test]
    fn an_unreadable_partition_table_is_never_an_empty_drive() {
        let unknown = existing_partitions(None);
        assert!(unknown.contains("unknown") && unknown.contains("assume the drive holds data"));
        assert!(!unknown.contains("none"));
        assert!(existing_partitions(Some(0)).contains("none found"));
        assert!(existing_partitions(Some(1)).contains("1. It will"));
        assert!(existing_partitions(Some(5)).contains("5. All of them"));
    }
}
