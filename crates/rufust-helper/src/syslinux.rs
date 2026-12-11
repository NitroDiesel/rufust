//! Syslinux installation onto a FAT volume, ported from upstream Rufus
//! `syslinux.c` `InstallSyslinux` and Syslinux's `libinstaller`
//! (`syslxmod.c` `syslinux_patch`, `setadv.c`, `fs.c`), GPL-2.0-or-later.
//!
//! `ldlinux.sys` is written as an ordinary file; once the file system is
//! unmounted, its sectors are read from the FAT, the image is patched with
//! that sector list and the configuration directory, and the patched image
//! and the boot sector code from `ldlinux.bss` are written in place.

use crate::HelperError;

/// Syslinux 4.07 (`syslinux-4.07/core/ldlinux.*`), used for every image
/// with Syslinux 4 or older, as upstream does.
const LDLINUX_V4_SYS: &[u8] = include_bytes!("../assets/syslinux/ldlinux_v4.sys");
const LDLINUX_V4_BSS: &[u8] = include_bytes!("../assets/syslinux/ldlinux_v4.bss");
/// Syslinux 6.04-pre1 (`syslinux-6.04-pre1/bios/core/ldlinux.*`).
const LDLINUX_V6_SYS: &[u8] = include_bytes!("../assets/syslinux/ldlinux_v6.sys");
const LDLINUX_V6_BSS: &[u8] = include_bytes!("../assets/syslinux/ldlinux_v6.bss");
/// MBR boot code from Syslinux 6.02 `mbr.bin` (upstream ms-sys `mbr_syslinux.h`).
pub(crate) const MBR_SYSLINUX: &[u8] = include_bytes!("../assets/ms-sys/mbr_syslinux_0x0.bin");

/// The embedded versions as upstream's `GetSyslinuxVersion` reads them.
#[cfg(test)]
pub(crate) const EMBEDDED_V4: (u16, &str) = (0x0407, "/2013-07-25");
pub(crate) const EMBEDDED_V6: (u16, &str) = (0x0604, "/pre1");

pub(crate) const SECTOR: usize = 512;
const ADV_SIZE: usize = 512;
const ADV_MAGIC1: u32 = 0x5a2d_2fa5;
const ADV_MAGIC2: u32 = 0xa304_1767;
const ADV_MAGIC3: u32 = 0xdd28_bf64;
const LDLINUX_MAGIC: u32 = 0x3eb2_02fe;
/// `struct patch_area`.
const PATCH_AREA_LEN: usize = 24;
/// `struct syslinux_extent`: a 64-bit LBA and a 16-bit length, packed.
const EXTENT_LEN: usize = 10;
/// FAT boot sector bytes Syslinux replaces: the jump and OEM name, and the
/// code after the FAT32 extended BPB up to the signature (`FAT_bsHead`,
/// `FAT_bsCode`).
const BS_HEAD: std::ops::Range<usize> = 0..0x0b;
const BS_CODE: std::ops::Range<usize> = 0x5a..0x1fe;

/// One Syslinux release's boot image and boot sector.
#[derive(Clone)]
pub(crate) struct Ldlinux {
    pub(crate) sys: Vec<u8>,
    pub(crate) bss: [u8; SECTOR],
}

impl Ldlinux {
    pub(crate) fn embedded(v6: bool) -> Self {
        let (sys, bss) = if v6 {
            (LDLINUX_V6_SYS, LDLINUX_V6_BSS)
        } else {
            (LDLINUX_V4_SYS, LDLINUX_V4_BSS)
        };
        let mut sector = [0u8; SECTOR];
        sector.copy_from_slice(&bss[..SECTOR]);
        Self {
            sys: sys.to_vec(),
            bss: sector,
        }
    }

    /// The contents of `ldlinux.sys` as first written: the image followed
    /// by an empty Auxiliary Data Vector, twice.
    pub(crate) fn file_bytes(&self) -> Vec<u8> {
        let mut bytes = self.sys.clone();
        bytes.extend_from_slice(&empty_adv());
        bytes
    }

    /// Sectors Syslinux loads: the image plus two for the ADV.
    pub(crate) fn sectors_needed(&self) -> usize {
        self.sys.len().div_ceil(SECTOR) + 2
    }
}

fn get16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn get32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn set16(b: &mut [u8], at: usize, value: u16) {
    b[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn set32(b: &mut [u8], at: usize, value: u32) {
    b[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn set64(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// `syslinux_reset_adv`: an empty ADV with valid checksums, and its copy.
pub(crate) fn empty_adv() -> [u8; 2 * ADV_SIZE] {
    let mut adv = [0u8; 2 * ADV_SIZE];
    set32(&mut adv, 0, ADV_MAGIC1);
    let mut checksum = ADV_MAGIC2;
    for at in (8..ADV_SIZE - 4).step_by(4) {
        checksum = checksum.wrapping_sub(get32(&adv, at));
    }
    set32(&mut adv, 4, checksum);
    set32(&mut adv, ADV_SIZE - 4, ADV_MAGIC3);
    let (first, second) = adv.split_at_mut(ADV_SIZE);
    second.copy_from_slice(first);
    adv
}

fn bad(message: &str) -> HelperError {
    HelperError::Operation(format!("could not install Syslinux: {message}"))
}

/// `generate_extents`: runs of consecutive sectors that stay within one
/// 64 KiB segment, as the boot loader reads them.
fn extents(sectors: &[u64]) -> Vec<(u64, u16)> {
    let mut out = Vec::new();
    let mut address: u32 = 0x8000;
    let mut base = address;
    let mut lba = 0u64;
    let mut len = 0u32;
    for &sector in sectors {
        if len > 0 {
            let bytes = (len + 1) * SECTOR as u32;
            if sector == lba + u64::from(len)
                && bytes < 65_536
                && (address ^ (base + bytes - 1)) & 0xffff_0000 == 0
            {
                len += 1;
                address += SECTOR as u32;
                continue;
            }
            out.push((lba, len as u16));
        }
        base = address;
        lba = sector;
        len = 1;
        address += SECTOR as u32;
    }
    if len > 0 {
        out.push((lba, len as u16));
    }
    out
}

/// `syslinux_patch`: record where `ldlinux.sys` lives (`sectors`, the
/// file's first [`Ldlinux::sectors_needed`] volume sectors) and the
/// configuration directory, then fix the image's checksum.
pub(crate) fn patch(ld: &mut Ldlinux, sectors: &[u64], subdir: &str) -> Result<(), HelperError> {
    let needed = ld.sectors_needed();
    if sectors.len() < needed {
        return Err(bad("ldlinux.sys is shorter than its contents"));
    }
    let sys = &mut ld.sys;
    let words = (sys.len() - PATCH_AREA_LEN) / 4;
    let patch_area = (0..=words)
        .map(|index| index * 4)
        .find(|&at| get32(sys, at) == LDLINUX_MAGIC)
        .ok_or_else(|| bad("the patch area of ldlinux.sys is missing"))?;
    let epa = usize::from(get16(sys, patch_area + 22));
    if epa + 20 > sys.len() {
        return Err(bad("the extended patch area is out of range"));
    }
    let field = |sys: &[u8], index: usize| usize::from(get16(sys, epa + index * 2));
    let (adv_ptrs, dir_at, dir_len) = (field(sys, 0), field(sys, 1), field(sys, 2));
    let (extents_at, extent_slots) = (field(sys, 5), field(sys, 6));
    let (sect1_lo, sect1_hi) = (field(sys, 7), field(sys, 8));

    // The boot sector loads the first sector itself.
    if sect1_lo + 4 > SECTOR || sect1_hi + 4 > SECTOR {
        return Err(bad("the boot sector pointer is out of range"));
    }
    set32(&mut ld.bss, sect1_lo, sectors[0] as u32);
    set32(&mut ld.bss, sect1_hi, (sectors[0] >> 32) as u32);
    let rest = &sectors[1..needed];

    set16(sys, patch_area + 8, (needed - 2) as u16);
    set16(sys, patch_area + 10, 2);
    let dwords = sys.len() / 4;
    set32(sys, patch_area + 12, dwords as u32);

    // The sectors after the first, without the two ADV sectors.
    let runs = extents(&rest[..rest.len() - 2]);
    if runs.len() > extent_slots || extents_at + extent_slots * EXTENT_LEN > sys.len() {
        return Err(bad("ldlinux.sys is too fragmented"));
    }
    sys[extents_at..extents_at + extent_slots * EXTENT_LEN].fill(0);
    for (index, (lba, len)) in runs.into_iter().enumerate() {
        let at = extents_at + index * EXTENT_LEN;
        set64(sys, at, lba);
        set16(sys, at + 8, len);
    }
    if adv_ptrs + 16 > sys.len() {
        return Err(bad("the ADV pointers are out of range"));
    }
    set64(sys, adv_ptrs, rest[rest.len() - 2]);
    set64(sys, adv_ptrs + 8, rest[rest.len() - 1]);

    let mut directory = subdir.as_bytes().to_vec();
    directory.push(0);
    if directory.len() > dir_len || dir_at + directory.len() > sys.len() {
        return Err(bad("the configuration directory path is too long"));
    }
    sys[dir_at..dir_at + directory.len()].copy_from_slice(&directory);

    set32(sys, patch_area + 16, 0);
    let mut checksum = LDLINUX_MAGIC;
    for index in 0..dwords {
        checksum = checksum.wrapping_sub(get32(sys, index * 4));
    }
    set32(sys, patch_area + 16, checksum);
    Ok(())
}

/// The FAT checks of `syslinux_check_bootsect` for the volume Syslinux is
/// installed on: 512-byte sectors and a consistent FAT12/16/32 layout.
pub(crate) fn check_boot_sector(vbr: &[u8]) -> Result<(), HelperError> {
    let volume = rufust_image::fat::FatVolume::parse(vbr)
        .map_err(|error| bad(&format!("the new volume is not FAT ({error})")))?;
    if volume.bytes_per_sector != SECTOR as u32 {
        return Err(bad("Syslinux needs 512-byte sectors"));
    }
    let fat32 = volume.kind == rufust_image::fat::FatKind::Fat32;
    let (signature, name) = if fat32 { (0x42, 0x52) } else { (0x26, 0x36) };
    if vbr[signature] == 0x29 {
        let expected: &[u8] = match volume.kind {
            rufust_image::fat::FatKind::Fat12 => b"FAT12   ",
            rufust_image::fat::FatKind::Fat16 => b"FAT16   ",
            rufust_image::fat::FatKind::Fat32 => b"FAT32   ",
        };
        let stated = &vbr[name..name + 8];
        if stated != expected && (fat32 || stated != b"FAT     ") {
            return Err(bad("the FAT type does not match its cluster count"));
        }
    } else if fat32 {
        return Err(bad("missing FAT32 signature"));
    }
    Ok(())
}

/// `syslinux_make_bootsect`: Syslinux's boot code over the volume's boot
/// sector, keeping its BIOS Parameter Block. `partition_start` is the
/// volume's first disk sector, which the boot code adds to every read.
pub(crate) fn make_boot_sector(vbr: &mut [u8], bss: &[u8; SECTOR], partition_start: u32) {
    vbr[BS_HEAD].copy_from_slice(&bss[BS_HEAD]);
    vbr[BS_CODE].copy_from_slice(&bss[BS_CODE]);
    // mkfs leaves "hidden sectors" at 0 when the kernel reports no
    // geometry (loop and some card readers); Windows formats with 63/255.
    vbr[0x1c..0x20].copy_from_slice(&partition_start.to_le_bytes());
    if vbr[0x18..0x1c] == [0, 0, 0, 0] {
        vbr[0x18..0x1a].copy_from_slice(&63u16.to_le_bytes());
        vbr[0x1a..0x1c].copy_from_slice(&255u16.to_le_bytes());
    }
    vbr[0x1fe] = 0x55;
    vbr[0x1ff] = 0xaa;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_image::linux::syslinux_version;

    #[test]
    fn embedded_versions_match_the_bundled_files() {
        for (v6, (version, ext)) in [(false, EMBEDDED_V4), (true, EMBEDDED_V6)] {
            let ld = Ldlinux::embedded(v6);
            assert_eq!(
                syslinux_version(&ld.sys),
                Some((version, ext.to_owned())),
                "v6={v6}"
            );
            assert_eq!(&ld.bss[0x1fe..], &[0x55, 0xaa]);
        }
        let digest =
            |bytes: &[u8]| crate::hex_lower(&<sha2::Sha256 as sha2::Digest>::digest(bytes));
        assert_eq!(
            digest(LDLINUX_V4_SYS),
            "d5b6310740a596ba4367719a3dff4b3442f6da81cbeafbb0bf3fab026d8bc910"
        );
        assert_eq!(
            digest(LDLINUX_V4_BSS),
            "8dc6ec58b4f1df391db68d9e2165ccd47d84f4ba64675f87b677077aae5b53fa"
        );
        assert_eq!(
            digest(LDLINUX_V6_SYS),
            "73b62767a16200b9af193a7d5c94e9c294c6dbb6d5b17c15038c9f3173c9a7bc"
        );
        assert_eq!(
            digest(LDLINUX_V6_BSS),
            "cc40ba0349782cb4c9021e54dcc0a4540c3a8b96088b3a5648671926ef44d2f0"
        );
        assert_eq!(
            digest(MBR_SYSLINUX),
            "4746f74bc9b9d3d579c41988a4a29bb7ac932ad1c70470ea779ea161eb799b64"
        );
        assert_eq!(MBR_SYSLINUX.len(), 440);
    }

    #[test]
    fn the_adv_is_valid_and_duplicated() {
        let adv = empty_adv();
        assert_eq!(get32(&adv, 0), ADV_MAGIC1);
        assert_eq!(get32(&adv, ADV_SIZE - 4), ADV_MAGIC3);
        let sum = (4..ADV_SIZE - 4)
            .step_by(4)
            .fold(0u32, |sum, at| sum.wrapping_add(get32(&adv, at)));
        assert_eq!(sum, ADV_MAGIC2);
        assert_eq!(adv[..ADV_SIZE], adv[ADV_SIZE..]);
    }

    #[test]
    fn extents_split_at_gaps_and_64k_boundaries() {
        assert_eq!(extents(&[10, 11, 12, 20, 21]), vec![(10, 3), (20, 2)]);
        // A run stays under 64 KiB.
        let long: Vec<u64> = (100..300).collect();
        let runs = extents(&long);
        assert_eq!(runs[0], (100, 127));
        assert_eq!(runs[1], (227, 73));
        assert_eq!(
            runs.iter().map(|(_, len)| u64::from(*len)).sum::<u64>(),
            200
        );
        assert!(runs.iter().all(|(_, len)| *len <= 127));
    }

    #[test]
    fn patching_records_the_sectors_and_keeps_the_checksum_valid() {
        for v6 in [false, true] {
            let mut ld = Ldlinux::embedded(v6);
            let needed = ld.sectors_needed();
            let sectors: Vec<u64> = (1000..1000 + needed as u64).collect();
            patch(&mut ld, &sectors, "/isolinux").expect("patch");
            let sys = &ld.sys;
            let words = sys.len() / 4;
            let at = (0..words)
                .map(|i| i * 4)
                .find(|&at| get32(sys, at) == LDLINUX_MAGIC)
                .expect("magic");
            let sum = (0..words).fold(0u32, |sum, i| sum.wrapping_add(get32(sys, i * 4)));
            assert_eq!(sum, LDLINUX_MAGIC, "v6={v6}");
            assert_eq!(usize::from(get16(sys, at + 8)), needed - 2);
            let epa = usize::from(get16(sys, at + 22));
            let sect1 = usize::from(get16(sys, epa + 14));
            assert_eq!(get32(&ld.bss, sect1), 1000);
            let adv = usize::from(get16(sys, epa));
            assert_eq!(
                u64::from_le_bytes(sys[adv..adv + 8].try_into().expect("8 bytes")),
                1000 + needed as u64 - 2
            );
            let dir = usize::from(get16(sys, epa + 2));
            assert_eq!(&sys[dir..dir + 10], b"/isolinux\0");
            let first = usize::from(get16(sys, epa + 10));
            assert_eq!(
                u64::from_le_bytes(sys[first..first + 8].try_into().expect("8 bytes")),
                1001
            );
        }
        let mut ld = Ldlinux::embedded(true);
        assert!(patch(&mut ld, &[1, 2, 3], "/").is_err());
        let sectors: Vec<u64> = (0..ld.sectors_needed() as u64).collect();
        assert!(patch(&mut ld, &sectors, &"/x".repeat(400)).is_err());
    }

    #[test]
    fn the_boot_sector_keeps_the_bpb() {
        let ld = Ldlinux::embedded(true);
        let mut vbr = [0xbbu8; SECTOR];
        make_boot_sector(&mut vbr, &ld.bss, 2048);
        assert_eq!(&vbr[..0x0b], &ld.bss[..0x0b]);
        assert!(vbr[0x0b..0x18].iter().all(|b| *b == 0xbb));
        assert_eq!(&vbr[0x1c..0x20], &2048u32.to_le_bytes());
        assert!(vbr[0x20..0x5a].iter().all(|b| *b == 0xbb));
        assert_eq!(&vbr[0x5a..0x1fe], &ld.bss[0x5a..0x1fe]);
    }
}
