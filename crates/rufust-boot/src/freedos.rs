//! FreeDOS media in upstream Rufus's layout: an MBR disk with upstream's
//! Rufus MBR, one active FAT16 or FAT32 partition with the ms-sys FreeDOS
//! boot record, and the FreeDOS 1.4 files upstream embeds (`res/freedos`),
//! with `AUTOEXEC.BAT` and `CONFIG.SYS` for the user's keyboard and code
//! page.
//!
//! Upstream: `WriteMBR` (format.c, `write_rufus_mbr`), `WritePBR`
//! (`write_fat_16_fd_br`/`write_fat_32_fd_br` plus the drive number), and
//! `ExtractFreeDOS`/`SetDOSLocale` (dos.c, dos_locale.c). Every engine calls
//! [`patch_mbr`], [`install`], and [`verify`] on its own raw access to the
//! disk and the new volume.

use sha2::{Digest, Sha256};

use crate::dos_locale::DosLocale;
use crate::fat::{self, Bpb, DosTimestamp, FatKind, Node, VolumeIo, SECTOR};
use crate::BootError;

/// The default volume label for FreeDOS media.
pub const DEFAULT_LABEL: &str = "FREEDOS";

macro_rules! asset {
    ($path:literal) => {
        include_bytes!(concat!("../assets/", $path))
    };
}

/// Upstream's Rufus MBR (`mbr_rufus.h`, first 440 bytes), the one copy shared
/// with every other media that writes it (`bios::MBR_RUFUS`).
pub use crate::bios::MBR_RUFUS;
const BR_FAT16_0X0: &[u8] = asset!("ms-sys/br_fat16_0x0.bin");
const BR_FAT16FD_0X3E: &[u8] = asset!("ms-sys/br_fat16fd_0x3e.bin");
const BR_FAT32_0X0: &[u8] = asset!("ms-sys/br_fat32_0x0.bin");
const BR_FAT32FD_0X52: &[u8] = asset!("ms-sys/br_fat32fd_0x52.bin");
const BR_FAT32FD_0X3F0: &[u8] = asset!("ms-sys/br_fat32fd_0x3f0.bin");

/// `COMMAND.COM` and `KERNEL.SYS`, written hidden and system to the root.
pub const SYSTEM_FILES: [(&str, &[u8]); 2] = [
    ("COMMAND.COM", asset!("freedos/COMMAND.COM")),
    ("KERNEL.SYS", asset!("freedos/KERNEL.SYS")),
];

/// The display, keyboard, and code page files, written to `\LOCALE`, in
/// upstream's order.
pub const LOCALE_FILES: [(&str, &[u8]); 25] = [
    ("DISPLAY.EXE", asset!("freedos/DISPLAY.EXE")),
    ("KEYB.EXE", asset!("freedos/KEYB.EXE")),
    ("MODE.COM", asset!("freedos/MODE.COM")),
    ("KEYBOARD.SYS", asset!("freedos/KEYBOARD.SYS")),
    ("KEYBRD2.SYS", asset!("freedos/KEYBRD2.SYS")),
    ("KEYBRD3.SYS", asset!("freedos/KEYBRD3.SYS")),
    ("KEYBRD4.SYS", asset!("freedos/KEYBRD4.SYS")),
    ("EGA.CPX", asset!("freedos/EGA.CPX")),
    ("EGA2.CPX", asset!("freedos/EGA2.CPX")),
    ("EGA3.CPX", asset!("freedos/EGA3.CPX")),
    ("EGA4.CPX", asset!("freedos/EGA4.CPX")),
    ("EGA5.CPX", asset!("freedos/EGA5.CPX")),
    ("EGA6.CPX", asset!("freedos/EGA6.CPX")),
    ("EGA7.CPX", asset!("freedos/EGA7.CPX")),
    ("EGA8.CPX", asset!("freedos/EGA8.CPX")),
    ("EGA9.CPX", asset!("freedos/EGA9.CPX")),
    ("EGA10.CPX", asset!("freedos/EGA10.CPX")),
    ("EGA11.CPX", asset!("freedos/EGA11.CPX")),
    ("EGA12.CPX", asset!("freedos/EGA12.CPX")),
    ("EGA13.CPX", asset!("freedos/EGA13.CPX")),
    ("EGA14.CPX", asset!("freedos/EGA14.CPX")),
    ("EGA15.CPX", asset!("freedos/EGA15.CPX")),
    ("EGA16.CPX", asset!("freedos/EGA16.CPX")),
    ("EGA17.CPX", asset!("freedos/EGA17.CPX")),
    ("EGA18.CPX", asset!("freedos/EGA18.CPX")),
];

/// Bytes [`patch_boot_record`] reads and rewrites at the start of the
/// volume: the FAT32 boot record (sectors 0-2) and its backup at sector 6.
pub const BOOT_AREA_BYTES: usize = 0x1200;
/// Where mkfs.fat and Windows put the FAT32 backup boot sector.
const FAT32_BACKUP_SECTOR: u64 = 6;

/// The MBR partition type upstream sets: FAT16 or FAT32 with LBA.
pub const fn partition_type(kind: FatKind) -> u8 {
    match kind {
        FatKind::Fat16 => 0x0e,
        FatKind::Fat32 => 0x0c,
    }
}

/// The first partition's start and length in sectors, from an MBR.
pub fn first_partition(mbr: &[u8]) -> Option<(u32, u32)> {
    if mbr.len() < SECTOR || mbr[0x1fe..0x200] != [0x55, 0xaa] {
        return None;
    }
    let start = u32::from_le_bytes([mbr[0x1c6], mbr[0x1c7], mbr[0x1c8], mbr[0x1c9]]);
    let length = u32::from_le_bytes([mbr[0x1ca], mbr[0x1cb], mbr[0x1cc], mbr[0x1cd]]);
    (start != 0 && length != 0).then_some((start, length))
}

/// Mark the first partition for DOS as `WriteMBR` does for FreeDOS: active
/// (BIOS drive 0x80) with the FAT LBA type for `kind`, keeping the table.
/// The MBR boot code is written separately: the Rufus MBR by [`patch_mbr`],
/// or whichever code the Rufus MBR setting selects.
pub fn mark_partition(sector: &mut [u8], kind: FatKind) -> Result<(), BootError> {
    if first_partition(sector).is_none() {
        return Err(BootError::Invalid(
            "the disk has no MBR partition to boot".into(),
        ));
    }
    sector[0x1be] = 0x80;
    sector[0x1c2] = partition_type(kind);
    sector[0x1fe] = 0x55;
    sector[0x1ff] = 0xaa;
    Ok(())
}

/// Install upstream's Rufus MBR in sector 0, as `WriteMBR` does for
/// FreeDOS: the partition table is kept, the first partition is marked
/// active (BIOS drive 0x80) with the FAT LBA type for `kind`.
pub fn patch_mbr(sector: &mut [u8], kind: FatKind) -> Result<(), BootError> {
    mark_partition(sector, kind)?;
    crate::bios::install_rufus_mbr(sector, false)
}

fn put(area: &mut [u8], at: usize, bytes: &[u8]) {
    area[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The boot code finds its partition through the BPB "hidden sectors"
/// field, which mkfs leaves at 0 when the kernel reports no geometry (loop
/// devices and some card readers). Windows formats with 63/255 geometry.
fn set_bpb_location(sector: &mut [u8], partition_start: u32) {
    sector[0x1c..0x20].copy_from_slice(&partition_start.to_le_bytes());
    if sector[0x18..0x1c] == [0, 0, 0, 0] {
        sector[0x18..0x1a].copy_from_slice(&63u16.to_le_bytes());
        sector[0x1a..0x1c].copy_from_slice(&255u16.to_le_bytes());
    }
}

/// Install the FreeDOS boot record in the first [`BOOT_AREA_BYTES`] of the
/// new volume, keeping its BIOS Parameter Block (label included, as
/// upstream's `bKeepLabel`), and return the file system type and how many
/// bytes of `area` changed. The volume starts at sector `partition_start`.
pub fn patch_boot_record(
    area: &mut [u8],
    partition_start: u32,
) -> Result<(FatKind, usize), BootError> {
    if area.len() < BOOT_AREA_BYTES {
        return Err(BootError::Invalid("boot area buffer is too short".into()));
    }
    let bpb = Bpb::parse(&area[..SECTOR])?;
    match bpb.kind {
        FatKind::Fat16 => {
            if &area[0x36..0x3e] != b"FAT16   " {
                return Err(BootError::Invalid(
                    "the new volume does not have a FAT16 boot sector".into(),
                ));
            }
            put(area, 0, BR_FAT16_0X0);
            put(area, 0x3e, BR_FAT16FD_0X3E);
            // Physical drive number: the first hard disk.
            area[0x24] = 0x80;
            set_bpb_location(area, partition_start);
            Ok((FatKind::Fat16, SECTOR))
        }
        FatKind::Fat32 => {
            // The boot code spans sectors 0 to 2 and rewrites the FSInfo
            // signatures in sector 1, keeping its cluster counters.
            if bpb.reserved_sectors < 3 || bpb.fsinfo_sector != 1 {
                return Err(BootError::Invalid(
                    "the FAT32 volume has no room for the FreeDOS boot record".into(),
                ));
            }
            let backup = bpb.backup_boot_sector == FAT32_BACKUP_SECTOR
                && bpb.reserved_sectors >= FAT32_BACKUP_SECTOR + 3;
            let mut copies = vec![0usize];
            if backup {
                copies.push(FAT32_BACKUP_SECTOR as usize * SECTOR);
            }
            for base in copies {
                if &area[base + 0x52..base + 0x5a] != b"FAT32   " {
                    return Err(BootError::Invalid(
                        "the new volume does not have a FAT32 boot sector".into(),
                    ));
                }
                put(area, base, BR_FAT32_0X0);
                put(area, base + 0x52, BR_FAT32FD_0X52);
                put(area, base + 0x3f0, BR_FAT32FD_0X3F0);
                area[base + 0x40] = 0x80;
                set_bpb_location(&mut area[base..], partition_start);
            }
            Ok((
                FatKind::Fat32,
                if backup { BOOT_AREA_BYTES } else { 3 * SECTOR },
            ))
        }
    }
}

/// Every file of the media, in upstream's order, with its path.
fn file_list(locale: &DosLocale) -> Vec<(Vec<&'static str>, Vec<u8>, u8)> {
    let system = fat::ATTR_ARCHIVE | fat::ATTR_HIDDEN | fat::ATTR_SYSTEM;
    let mut files = Vec::new();
    for (name, data) in SYSTEM_FILES {
        files.push((vec![name], data.to_vec(), system));
    }
    for (name, data) in LOCALE_FILES {
        files.push((vec!["LOCALE", name], data.to_vec(), fat::ATTR_ARCHIVE));
    }
    if let Some(config) = locale.config_sys() {
        files.push((vec!["CONFIG.SYS"], config, fat::ATTR_ARCHIVE));
    }
    files.push((
        vec!["AUTOEXEC.BAT"],
        locale.autoexec_bat(),
        fat::ATTR_ARCHIVE,
    ));
    files
}

/// What [`install`] wrote, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub kind: FatKind,
    pub files: usize,
    pub bytes: u64,
}

/// Write the FreeDOS boot record and files to a new FAT16 or FAT32 volume
/// that starts at sector `partition_start` of its disk. `volume` addresses
/// the volume itself.
pub fn install(
    volume: &mut dyn VolumeIo,
    partition_start: u32,
    locale: &DosLocale,
    stamp: DosTimestamp,
) -> Result<Installed, BootError> {
    let mut area = vec![0u8; BOOT_AREA_BYTES];
    volume.read_at(0, &mut area)?;
    let (kind, changed) = patch_boot_record(&mut area, partition_start)?;
    volume.write_at(0, &area[..changed])?;

    let files = file_list(locale);
    let mut locale_dir = Vec::new();
    let mut root = Vec::new();
    for (path, data, attributes) in &files {
        let node = Node::File {
            name: path[path.len() - 1],
            data,
            attributes: *attributes,
        };
        if path.len() == 2 {
            locale_dir.push(node);
        } else {
            root.push(node);
        }
    }
    // Upstream creates LOCALE before writing any file.
    root.insert(
        0,
        Node::Dir {
            name: "LOCALE",
            children: locale_dir,
        },
    );
    fat::write_tree(volume, &root, stamp)?;
    Ok(Installed {
        kind,
        files: files.len(),
        bytes: files.iter().map(|(_, data, _)| data.len() as u64).sum(),
    })
}

/// Read the boot record and every file back through the FAT and compare
/// them with what [`install`] writes.
pub fn verify(volume: &mut dyn VolumeIo, locale: &DosLocale) -> Result<(), BootError> {
    let mut area = vec![0u8; BOOT_AREA_BYTES];
    volume.read_at(0, &mut area)?;
    let bpb = Bpb::parse(&area[..SECTOR])?;
    let matches = |at: usize, expected: &[u8]| area[at..at + expected.len()] == *expected;
    let boot_code = match bpb.kind {
        FatKind::Fat16 => matches(0, BR_FAT16_0X0) && matches(0x3e, BR_FAT16FD_0X3E),
        FatKind::Fat32 => {
            matches(0, BR_FAT32_0X0)
                && matches(0x52, BR_FAT32FD_0X52)
                && matches(0x3f0, BR_FAT32FD_0X3F0)
        }
    };
    if !boot_code {
        return Err(BootError::Invalid(
            "the FreeDOS boot record did not read back".into(),
        ));
    }
    for (path, data, _) in file_list(locale) {
        let found = fat::read_file(volume, &path)?;
        if Sha256::digest(&found.data) != Sha256::digest(&data) {
            return Err(BootError::Invalid(format!(
                "{} did not read back correctly",
                path.join("\\")
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fat::tests::{formatted, read_with_fatfs};

    fn hex(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        bytes.iter().fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// Digests of the files in upstream Rufus `res/freedos` (FreeDOS 1.4),
    /// recorded in `assets/freedos/PROVENANCE.md`.
    #[test]
    fn bundled_files_match_the_pinned_upstream_files() {
        let provenance = include_str!("../assets/freedos/PROVENANCE.md");
        for (name, data) in SYSTEM_FILES.iter().chain(LOCALE_FILES.iter()) {
            let digest = hex(&Sha256::digest(data));
            assert!(
                provenance.contains(&format!("| `{name}` | `{digest}` |")),
                "{name} differs from PROVENANCE.md ({digest})"
            );
        }
        let boot = include_str!("../assets/ms-sys/PROVENANCE.md");
        for (name, data) in [
            ("mbr_rufus_0x0.bin", MBR_RUFUS),
            ("br_fat16_0x0.bin", BR_FAT16_0X0),
            ("br_fat16fd_0x3e.bin", BR_FAT16FD_0X3E),
            ("br_fat32_0x0.bin", BR_FAT32_0X0),
            ("br_fat32fd_0x52.bin", BR_FAT32FD_0X52),
            ("br_fat32fd_0x3f0.bin", BR_FAT32FD_0X3F0),
        ] {
            let digest = hex(&Sha256::digest(data));
            assert!(
                boot.contains(&format!("| `{name}` | `{digest}` |")),
                "{name} differs from PROVENANCE.md ({digest})"
            );
        }
        // Upstream's kernel has FORCELBA set (byte 0x0D).
        assert_eq!(SYSTEM_FILES[1].1[0x0d], 0x01);
        assert_eq!(MBR_RUFUS.len(), 440);
        assert_eq!(0x3e + BR_FAT16FD_0X3E.len(), 0x200);
    }

    #[test]
    fn mbr_gets_rufus_boot_code_an_active_lba_partition_and_keeps_the_table() {
        let mut sector = vec![0u8; SECTOR];
        assert!(patch_mbr(&mut sector, FatKind::Fat32).is_err());
        sector[0x1b8..0x1bc].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sector[0x1c2] = 0x83;
        sector[0x1c6..0x1ca].copy_from_slice(&2048u32.to_le_bytes());
        sector[0x1ca..0x1ce].copy_from_slice(&100_000u32.to_le_bytes());
        sector[0x1fe] = 0x55;
        sector[0x1ff] = 0xaa;
        patch_mbr(&mut sector, FatKind::Fat32).expect("patch");
        assert_eq!(&sector[..440], MBR_RUFUS);
        assert_eq!(&sector[0x1b8..0x1bc], &0x1234_5678u32.to_le_bytes());
        assert_eq!(sector[0x1be], 0x80);
        assert_eq!(sector[0x1c2], 0x0c);
        assert_eq!(first_partition(&sector), Some((2048, 100_000)));
        patch_mbr(&mut sector, FatKind::Fat16).expect("patch");
        assert_eq!(sector[0x1c2], 0x0e);
        assert_eq!(&sector[0x1fe..], &[0x55, 0xaa]);
    }

    /// Everything outside the code ranges, the drive number, and the
    /// location fields is left as mkfs wrote it.
    fn assert_bpb_kept(before: &[u8], after: &[u8], code: &[(usize, usize)], fields: &[usize]) {
        for at in 0..before.len() {
            let in_code = code
                .iter()
                .any(|(start, len)| (*start..start + len).contains(&at));
            let location = (0x18..0x20).contains(&at);
            if !in_code && !location && !fields.contains(&at) {
                assert_eq!(before[at], after[at], "byte {at:#x} changed");
            }
        }
    }

    #[test]
    fn fat16_boot_record_keeps_the_bpb_and_holds_the_freedos_loader() {
        let image = formatted(131_072, fatfs::FatType::Fat16, b"FREEDOS    ");
        let mut area = image[..BOOT_AREA_BYTES].to_vec();
        let (kind, changed) = patch_boot_record(&mut area, 2048).expect("FAT16 boot record");
        assert_eq!((kind, changed), (FatKind::Fat16, SECTOR));
        assert_eq!(&area[..11], BR_FAT16_0X0);
        assert_eq!(&area[0x3e..0x200], BR_FAT16FD_0X3E);
        assert_eq!(&area[0x1fe..0x200], &[0x55, 0xaa]);
        assert_eq!(area[0x24], 0x80);
        assert_eq!(&area[0x1c..0x20], &2048u32.to_le_bytes());
        // The label and the rest of the BPB (0x0b..0x3e) are kept.
        assert_eq!(&area[0x2b..0x36], b"FREEDOS    ");
        assert_bpb_kept(
            &image[..SECTOR],
            &area[..SECTOR],
            &[(0, 11), (0x3e, 450)],
            &[0x24],
        );
        assert!(area[0x1e0..0x1fe]
            .windows(11)
            .any(|name| name == b"KERNEL  SYS"));
    }

    #[test]
    fn fat32_boot_record_and_its_backup_keep_the_bpb_and_fsinfo_counters() {
        // mkfs.fat and Windows reserve 32 sectors; fatfs reserves 8, which
        // leaves no room for the boot code's copy at the backup sector.
        let mut mkfs_like = formatted(163_840, fatfs::FatType::Fat32, b"FREEDOS    ");
        for base in [0, 6 * SECTOR] {
            mkfs_like[base + 0x0e..base + 0x10].copy_from_slice(&32u16.to_le_bytes());
        }
        let fatfs_layout = formatted(163_840, fatfs::FatType::Fat32, b"FREEDOS    ");
        for (image, changed_bytes, copies) in [
            (&mkfs_like, BOOT_AREA_BYTES, vec![0, 6 * SECTOR]),
            (&fatfs_layout, 3 * SECTOR, vec![0]),
        ] {
            let mut area = image[..BOOT_AREA_BYTES].to_vec();
            let (kind, changed) = patch_boot_record(&mut area, 2048).expect("FAT32 boot record");
            assert_eq!((kind, changed), (FatKind::Fat32, changed_bytes));
            assert_eq!(&area[changed..], &image[changed..BOOT_AREA_BYTES]);
            check_fat32_copies(image, &area, &copies);
        }
    }

    fn check_fat32_copies(image: &[u8], area: &[u8], copies: &[usize]) {
        for &base in copies {
            let sectors = &area[base..base + 3 * SECTOR];
            let original = &image[base..base + 3 * SECTOR];
            assert_eq!(&sectors[..11], BR_FAT32_0X0);
            assert_eq!(&sectors[0x52..0x3e8], BR_FAT32FD_0X52);
            assert_eq!(&sectors[0x3f0..0x600], BR_FAT32FD_0X3F0);
            assert_eq!(&sectors[0x1fe..0x200], &[0x55, 0xaa]);
            assert_eq!(sectors[0x40], 0x80);
            assert_eq!(&sectors[0x1c..0x20], &2048u32.to_le_bytes());
            assert_eq!(&sectors[0x47..0x52], b"FREEDOS    ");
            // FSInfo free count and next free (0x3e8..0x3f0) are kept.
            assert_eq!(&sectors[0x3e8..0x3f0], &original[0x3e8..0x3f0]);
            assert_eq!(&sectors[0x200..0x204], b"RRaA");
            assert_bpb_kept(
                original,
                sectors,
                &[
                    (0, 11),
                    (0x52, BR_FAT32FD_0X52.len()),
                    (0x3f0, BR_FAT32FD_0X3F0.len()),
                ],
                &[0x40],
            );
        }
        assert!(area[0x52..0x200]
            .windows(11)
            .any(|name| name == b"KERNEL  SYS"));
        // Sectors between the copies are untouched.
        assert_eq!(
            &area[3 * SECTOR..6 * SECTOR],
            &image[3 * SECTOR..6 * SECTOR]
        );
    }

    #[test]
    fn fat12_and_foreign_volumes_are_refused() {
        let mut area =
            formatted(8192, fatfs::FatType::Fat12, b"SMALL      ")[..BOOT_AREA_BYTES].to_vec();
        assert!(patch_boot_record(&mut area, 2048).is_err());
        let mut area = vec![0u8; BOOT_AREA_BYTES];
        assert!(patch_boot_record(&mut area, 2048).is_err());
    }

    fn installs(fat_type: fatfs::FatType, sectors: u64, locale: DosLocale) {
        let mut image = formatted(sectors, fat_type, b"FREEDOS    ");
        let installed = install(
            &mut image,
            2048,
            &locale,
            DosTimestamp::from_unix(1_764_806_400),
        )
        .expect("install FreeDOS");
        assert_eq!(
            installed.files,
            2 + 25 + usize::from(locale.config_sys().is_some()) + 1
        );
        verify(&mut image, &locale).expect("verify FreeDOS");
        assert_eq!(read_with_fatfs(&mut image, "KERNEL.SYS"), SYSTEM_FILES[1].1);
        assert_eq!(
            read_with_fatfs(&mut image, "COMMAND.COM"),
            SYSTEM_FILES[0].1
        );
        assert_eq!(
            read_with_fatfs(&mut image, "LOCALE/EGA18.CPX"),
            LOCALE_FILES[24].1
        );
        assert_eq!(
            read_with_fatfs(&mut image, "AUTOEXEC.BAT"),
            locale.autoexec_bat()
        );
        if let Some(config) = locale.config_sys() {
            assert_eq!(read_with_fatfs(&mut image, "CONFIG.SYS"), config);
        }
        // A changed byte is caught.
        let kernel_at = image
            .windows(64)
            .position(|window| window == &SYSTEM_FILES[1].1[..64])
            .expect("kernel on the volume");
        image[kernel_at + 10] ^= 0xff;
        assert!(verify(&mut image, &locale).is_err());
    }

    #[test]
    fn fat16_media_holds_every_file_and_verifies() {
        installs(
            fatfs::FatType::Fat16,
            131_072,
            DosLocale::new("gr", 858).expect("locale"),
        );
    }

    #[test]
    fn fat32_media_holds_every_file_and_verifies() {
        installs(fatfs::FatType::Fat32, 163_840, DosLocale::US);
    }
}
