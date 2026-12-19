//! End-to-end checks of the Windows engine on a disposable virtual disk.
//!
//! Run elevated, with a VHD(X) attached and its disk number in
//! `RUFUST_TEST_DISK` (and optionally a second one over 32 GB in
//! `RUFUST_TEST_LARGE_DISK` for the large FAT32 path):
//!
//! ```text
//! cargo test -p rufust-helper windows::vhd_tests -- --ignored --test-threads=1
//! ```
//!
//! Each test refuses any disk that is not file-backed virtual storage, so a
//! wrong number cannot reach real media. `scripts/windows/vhd-tests.ps1`
//! creates, attaches, and removes the disks.

use std::fs::File;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use md5::Md5;
use rufust_core::plan::{
    BadBlockPasses, BootMode, FileSystem, ImageSourceKind, PartitionScheme, VerificationLevel,
    WriteMode,
};
use rufust_core::progress::{CancellationToken, JobId};
use rufust_helper_protocol::{
    FormatSpec, HelperEvent, HelperOperation, HelperRequest, HelperResult, SourceSpec,
    TargetIdentity, PROTOCOL_VERSION,
};
use rufust_image::isofs::fixture::{self, Node};
use rufust_platform::windows::{self as platform, wide};
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
use windows_sys::Win32::System::Ioctl::{FSCTL_GET_RETRIEVAL_POINTERS, STARTING_VCN_INPUT_BUFFER};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::*;
use crate::uefi_validation;

fn target(variable: &str) -> Option<DeviceIdentity> {
    let number: u32 = std::env::var(variable).ok()?.parse().ok()?;
    let identity = discover_devices(true)
        .expect("discovery")
        .into_iter()
        .find(|device| device.minor == number)
        .expect("the disk is attached");
    assert!(
        disposable(&identity),
        "refusing disk {number}: it is neither a file-backed virtual disk nor the \
         removable USB drive whose serial is in RUFUST_TEST_USB_SERIAL"
    );
    Some(identity)
}

/// Virtual disks are always fair game. A physical disk qualifies only as a
/// removable USB drive whose exact serial the caller named, which is how
/// `scripts/windows/usb-tests.ps1` opts one disposable stick in.
fn disposable(identity: &DeviceIdentity) -> bool {
    if identity.transport == "loop" {
        return true;
    }
    let named = std::env::var("RUFUST_TEST_USB_SERIAL").unwrap_or_default();
    identity.transport == "usb"
        && identity.removable
        && !identity.serial.is_empty()
        && identity.serial == named
}

fn request(identity: &DeviceIdentity, operation: HelperOperation) -> HelperRequest {
    let block = platform::to_block_device(identity, &platform::volumes());
    HelperRequest {
        protocol_version: PROTOCOL_VERSION,
        job_id: JobId::new(1),
        target: TargetIdentity {
            node: identity.node.clone(),
            fingerprint: block.fingerprint,
            display_name: identity.display_name(),
            model: identity.model.clone(),
            serial: identity.serial.clone(),
        },
        operation,
        action_name: "test".into(),
    }
}

fn run(identity: &DeviceIdentity, operation: HelperOperation) -> Vec<HelperEvent> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let result = execute(
        request(identity, operation),
        ExecutionOptions::default(),
        Box::new(move |event| sink.lock().expect("events").push(event)),
    );
    let events = events.lock().expect("events").clone();
    if let Err(error) = result {
        panic!("operation failed: {error}\nevents: {events:#?}");
    }
    assert!(events.iter().any(|event| matches!(
        event,
        HelperEvent::Finished {
            result: HelperResult::Success,
            ..
        }
    )));
    events
}

fn format(scheme: PartitionScheme, filesystem: FileSystem, label: &str) -> FormatSpec {
    FormatSpec {
        scheme,
        boot_mode: BootMode::NonBootable,
        filesystem,
        label: label.into(),
        cluster_size: None,
        persistence_bytes: 0,
        quick_format: true,
        bios: rufust_core::plan::BiosBootOptions::default(),
        extended_label: None,
    }
}

/// File system name and label of the volume at `offset` on `disk`.
fn describe(identity: &DeviceIdentity, offset: u64) -> (String, String, PathBuf) {
    let disk = Disk::open(identity).expect("open disk");
    let volume = disk::wait_for_volume(&disk, offset, &CancellationToken::new()).expect("volume");
    let name = wide(&volume.name);
    let mut label = [0u16; 64];
    let mut filesystem = [0u16; 64];
    // SAFETY: both buffers are writable for their stated lengths.
    let ok = unsafe {
        GetVolumeInformationW(
            name.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    assert_ne!(ok, 0, "volume information: {}", io::Error::last_os_error());
    let text = |buffer: &[u16]| {
        let end = buffer.iter().position(|c| *c == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    };
    (text(&filesystem), text(&label), PathBuf::from(&volume.name))
}

fn read_disk(identity: &DeviceIdentity, offset: u64, length: usize) -> Vec<u8> {
    let disk = Disk::open(identity).expect("open disk");
    let mut buffer = AlignedBuffer::new(length);
    disk.read_at(offset, buffer.as_mut_slice()).expect("read");
    buffer.as_slice().to_vec()
}

fn scratch(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("rufust-vhd-{}", std::process::id()));
    std::fs::create_dir_all(&directory).expect("scratch directory");
    directory.join(name)
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn formats_with_each_windows_provider() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    for (scheme, filesystem, label, expected) in [
        (
            PartitionScheme::Gpt,
            FileSystem::Ntfs,
            "Rufust NTFS",
            "NTFS",
        ),
        (
            PartitionScheme::Mbr,
            FileSystem::Fat32,
            "rufust fat",
            "FAT32",
        ),
        (
            PartitionScheme::Mbr,
            FileSystem::ExFat,
            "Rufust exFAT",
            "exFAT",
        ),
        (PartitionScheme::Gpt, FileSystem::Udf, "RufustUDF", "UDF"),
    ] {
        run(
            &identity,
            HelperOperation::FormatMedia {
                format: format(scheme, filesystem, &filesystem.volume_label(label)),
                bad_blocks: None,
                freedos: None,
            },
        );
        let (name, volume_label, root) = describe(&identity, MIB);
        assert_eq!(name, expected, "{scheme:?} {filesystem:?}");
        assert_eq!(volume_label, filesystem.volume_label(label));
        std::fs::write(root.join("probe.txt"), b"rufust").expect("write to new volume");
        assert_eq!(
            std::fs::read(root.join("probe.txt")).expect("read"),
            b"rufust"
        );
    }
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn writes_and_verifies_raw_and_compressed_images() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    // A sector-unaligned size exercises the padded final write.
    let image = (0..3 * MIB + 100)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let raw = scratch("image.img");
    std::fs::write(&raw, &image).expect("raw fixture");
    let gz = scratch("image.img.gz");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&image).expect("gzip");
    std::fs::write(&gz, encoder.finish().expect("gzip")).expect("gz fixture");

    // Independent raw-block Zstandard frames, without a declared total.
    // A reader stopping at the first frame must fail the image comparison.
    let zst = scratch("image.img.zst");
    let mut frames = Vec::new();
    for chunk in image.chunks(64 * 1024) {
        frames.extend([0x28, 0xb5, 0x2f, 0xfd, 0xa0]);
        frames.extend((chunk.len() as u32).to_le_bytes());
        frames.extend(&(((chunk.len() as u32) << 3) | 1).to_le_bytes()[..3]);
        frames.extend(chunk);
    }
    std::fs::write(&zst, frames).expect("zstd fixture");
    for (path, kind, expanded) in [
        (&zst, ImageSourceKind::CompressedRaw, None),
        (&raw, ImageSourceKind::Raw, None),
        (
            &gz,
            ImageSourceKind::CompressedRaw,
            Some(image.len() as u64),
        ),
    ] {
        let size = std::fs::metadata(path).expect("size").len();
        run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::DdImage,
                source: SourceSpec {
                    path: path.clone(),
                    kind,
                    size_bytes: size,
                    decompressed_size_bytes: expanded,
                    expected_sha256: Some(hex_lower(&Sha256::digest(&image))),
                },
                format: format(PartitionScheme::Mbr, FileSystem::Fat32, ""),
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
        );
        let written = read_disk(&identity, 0, (4 * MIB) as usize);
        assert_eq!(&written[..image.len()], &image[..], "{kind:?}");
        assert!(written[image.len()..image.len().div_ceil(512) * 512]
            .iter()
            .all(|byte| *byte == 0));
    }
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn builds_windows_installer_media() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let iso = scratch("windows.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 50_000),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 5_000_000),
                    Node::File("install.wim", 20_000_000),
                ],
            ),
            Node::Dir(
                "efi",
                vec![Node::Dir(
                    "boot",
                    vec![Node::File("bootx64.efi", 1_500_000)],
                )],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    for (scheme, boot_mode, filesystem) in [
        (PartitionScheme::Mbr, BootMode::Dual, FileSystem::Ntfs),
        (PartitionScheme::Gpt, BootMode::Uefi, FileSystem::Ntfs),
        (PartitionScheme::Mbr, BootMode::Dual, FileSystem::Fat32),
    ] {
        let mut spec = format(scheme, filesystem, "CCCOMA_X64FRE");
        spec.boot_mode = boot_mode;
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
        );
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Progress {
                stage: ProgressStage::Verifying,
                ..
            }
        )));
        let (name, _, root) = describe(&identity, MIB);
        assert_eq!(name, filesystem.as_str());
        let mut install = Vec::new();
        File::open(root.join("sources").join("install.wim"))
            .expect("install.wim")
            .read_to_end(&mut install)
            .expect("read install.wim");
        assert_eq!(install.len(), 20_000_000);
        // The fixture stores files over 64 KiB as zero extents.
        assert!(install.iter().all(|byte| *byte == 0));
        let bootmgr = std::fs::read(root.join("bootmgr")).expect("bootmgr");
        assert_eq!(bootmgr.len(), 50_000);
        assert!(bootmgr
            .iter()
            .enumerate()
            .all(|(i, byte)| *byte == fixture::pattern(i as u64)));

        let mbr = read_disk(&identity, 0, 512);
        let uefi_ntfs = filesystem == FileSystem::Ntfs;
        if scheme == PartitionScheme::Mbr {
            // Upstream's default Rufus MBR (BIOS drive 0x80), an active data
            // partition, and 0xEF.
            assert_eq!(&mbr[..440], rufust_boot::bios::MBR_RUFUS);
            assert_eq!(mbr[446], 0x80);
            assert_eq!(mbr[446 + 16 + 4], if uefi_ntfs { 0xef } else { 0 });
            let boot = read_disk(&identity, MIB, 512);
            assert_eq!(&boot[510..], &[0x55, 0xaa]);
        } else {
            assert_eq!(mbr[446 + 4], 0xee, "protective MBR");
        }
        if uefi_ntfs {
            let span = winmedia::plan_layout(
                identity.size_bytes,
                u64::from(identity.logical_sector_size),
                scheme,
                true,
            )
            .expect("layout")
            .uefi_ntfs
            .expect("UEFI:NTFS");
            let (name, label, root) = describe(&identity, span.offset);
            assert_eq!(name, "FAT");
            assert_eq!(label, winmedia::UEFI_NTFS_LABEL);
            assert!(root.join("EFI").join("Boot").join("bootx64.efi").is_file());
        }
    }
}

/// FAT32 media from an image whose `install.wim` exceeds the (lowered)
/// FAT32 limit: the worker splits it into `.swm` parts, reads them back, and
/// the parts on the volume rebuild the original WIM.
/// Every other file stays under the lowered limit, so only install.wim is split.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn splits_install_wim_for_fat32_media() {
    use winmedia::tests::{assert_parts_rebuild, split_fixture_wim, SMALL_SPLIT};

    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let wim = split_fixture_wim();
    let iso = scratch("windows-split.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 4096),
            Node::Bytes("md5sum.txt", winmedia::tests::wim_list(&wim.bytes)),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 7000),
                    Node::Bytes("install.wim", wim.bytes.clone()),
                ],
            ),
            Node::Dir(
                "efi",
                vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 9000)])],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    let mut spec = format(PartitionScheme::Mbr, FileSystem::Fat32, "CCCOMA_X64F");
    spec.boot_mode = BootMode::Dual;
    // The worker runs the job on this thread, so the lowered limit applies.
    winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(Some(SMALL_SPLIT)));
    let result = std::panic::catch_unwind(|| {
        run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: true,
            },
        )
    });
    winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(None));
    let events = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(events.iter().any(|event| matches!(
        event,
        HelperEvent::Log { line, .. } if line.contains("will be split into sources/install.swm")
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        HelperEvent::Progress {
            stage: ProgressStage::Verifying,
            ..
        }
    )));
    let (name, _, root) = describe(&identity, MIB);
    assert_eq!(name, "FAT32");
    let sources = root.join("sources");
    assert!(!sources.join("install.wim").exists());
    let mut parts = Vec::new();
    for number in 1.. {
        let name = rufust_image::wim_split::part_name("install", number);
        match std::fs::read(sources.join(&name)) {
            Ok(bytes) => parts.push(bytes),
            Err(_) => break,
        }
    }
    assert!(parts.len() >= 4, "{} parts", parts.len());
    winmedia::tests::assert_split_list(&root, &parts);
    assert_parts_rebuild(&parts, &wim);
}

/// A non-hybrid Linux ISO in ISO (file copy) mode: Syslinux 4 for BIOS on
/// FAT32 with config files pointed at the USB label, and UEFI on NTFS with
/// the UEFI:NTFS partition. The MBR run also takes the old-BIOS fixes and the
/// extended label, and keeps the Syslinux MBR although the Rufus MBR is the
/// default for Windows media.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn builds_linux_iso_file_copy_media() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let iso = scratch("live.iso");
    std::fs::write(
        &iso,
        crate::linux_media::fixture::live_image("4.07", "2.12"),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    for (scheme, boot_mode, filesystem, label) in [
        (
            PartitionScheme::Mbr,
            BootMode::Dual,
            FileSystem::Fat32,
            "LIVE MEDIA",
        ),
        (
            PartitionScheme::Gpt,
            BootMode::Uefi,
            FileSystem::Ntfs,
            "Live Media",
        ),
    ] {
        let mut spec = format(scheme, filesystem, label);
        spec.boot_mode = boot_mode;
        let mbr_media = scheme == PartitionScheme::Mbr;
        spec.bios.old_bios_fixes = mbr_media;
        spec.extended_label = mbr_media.then(|| "Live media".to_string());
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
        );
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Progress {
                stage: ProgressStage::Verifying,
                ..
            }
        )));
        let mbr = read_disk(&identity, 0, 512);
        // The old-BIOS layout starts the data partition two tracks in,
        // rounded up to the cluster size, not at 1 MiB.
        let data_offset = if mbr_media {
            u64::from(u32::from_le_bytes(mbr[454..458].try_into().expect("LBA"))) * 512
        } else {
            MIB
        };
        let (name, volume_label, root) = describe(&identity, data_offset);
        assert_eq!(name, filesystem.as_str());
        assert_eq!(volume_label, label);
        let vmlinuz = std::fs::read(root.join("live").join("vmlinuz")).expect("vmlinuz");
        assert_eq!(vmlinuz.len(), 70_000);
        assert!(root.join("efi").join("boot").join("bootx64.efi").is_file());
        let isolinux = std::fs::read_to_string(root.join("isolinux").join("isolinux.cfg"))
            .expect("isolinux.cfg");
        let patched = if filesystem == FileSystem::Fat32 {
            "LIVE\\x20MEDIA"
        } else {
            "Live\\x20Media"
        };
        assert!(isolinux.contains(patched), "{isolinux}");

        if mbr_media {
            // Syslinux: its MBR, an active partition, its boot sector, and
            // a patched ldlinux.sys (verified with the other files).
            assert_eq!(&mbr[..440], crate::syslinux::MBR_SYSLINUX);
            assert_eq!(mbr[446], 0x80);
            let ld = crate::syslinux::Ldlinux::embedded(false);
            let vbr = read_disk(&identity, data_offset, 512);
            assert_eq!(&vbr[3..11], &ld.bss[3..11]);
            assert_eq!(&vbr[0x52..0x5a], b"FAT32   ");
            let written = std::fs::read(root.join("ldlinux.sys")).expect("ldlinux.sys");
            assert_eq!(written.len(), ld.file_bytes().len());
            assert_ne!(written, ld.file_bytes(), "ldlinux.sys was patched");
            let cfg = std::fs::read_to_string(root.join("syslinux.cfg")).expect("syslinux.cfg");
            assert!(cfg.contains("CONFIG /isolinux/isolinux.cfg"), "{cfg}");
            // The old-BIOS fixes: data partition off the 1 MiB mark, and the
            // one-track 0xEA compatibility partition last.
            assert!(data_offset < MIB, "{data_offset}");
            assert_eq!(mbr[446 + 16 + 4], 0xea);
            let autorun = std::fs::read(root.join("autorun.inf")).expect("autorun.inf");
            let units: Vec<u16> = autorun[2..]
                .chunks_exact(2)
                .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                .collect();
            let autorun = String::from_utf16(&units).expect("UTF-16");
            assert!(autorun.contains("label = Live media"), "{autorun}");
            assert!(root.join("autorun.ico").is_file());
        } else {
            assert_eq!(mbr[446 + 4], 0xee, "protective MBR");
            assert!(!root.join("ldlinux.sys").exists());
            let span = winmedia::plan_layout(
                identity.size_bytes,
                u64::from(identity.logical_sector_size),
                scheme,
                true,
            )
            .expect("layout")
            .uefi_ntfs
            .expect("UEFI:NTFS");
            let (name, _, root) = describe(&identity, span.offset);
            assert_eq!(name, "FAT");
            assert!(root.join("EFI").join("Boot").join("bootx64.efi").is_file());
        }
    }
}

/// Windows 11 25H2 media whose `boot.wim` is a wimlib-built fixture with
/// the CA 2023 signed boot files: the option replaces the loaders, adds the
/// missing font, and the result passes read-back verification.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn builds_windows_media_with_ca2023_bootloaders() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let install = rufust_image::wim::fixture(
        r#"<WIM><IMAGE INDEX="1"><NAME>Windows 11 Pro</NAME><DISPLAYNAME>Windows 11 Pro</DISPLAYNAME>
<WINDOWS><ARCH>9</ARCH><VERSION><MAJOR>10</MAJOR><MINOR>0</MINOR><BUILD>26200</BUILD></VERSION></WINDOWS></IMAGE></WIM>"#,
    );
    let iso = scratch("windows-25h2.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 50_000),
            Node::File("bootmgr.efi", 40_000),
            Node::Dir(
                "efi",
                vec![
                    Node::Dir("boot", vec![Node::File("bootx64.efi", 30_000)]),
                    Node::Dir(
                        "microsoft",
                        vec![Node::Dir(
                            "boot",
                            vec![Node::Dir("fonts", vec![Node::File("wgl4_boot.ttf", 500)])],
                        )],
                    ),
                ],
            ),
            Node::Dir(
                "sources",
                vec![
                    Node::Bytes(
                        "boot.wim",
                        rufust_image::wim_read::fixture::BOOT_LZX.to_vec(),
                    ),
                    Node::Bytes("install.wim", install),
                ],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    let signed = rufust_image::wim_read::fixture::setup_files(true);
    let signed = |path: &str| {
        signed
            .iter()
            .find(|(name, _)| *name == path)
            .expect("fixture file")
            .1
            .clone()
    };
    for (scheme, boot_mode, filesystem) in [
        (PartitionScheme::Gpt, BootMode::Uefi, FileSystem::Ntfs),
        (PartitionScheme::Mbr, BootMode::Dual, FileSystem::Fat32),
    ] {
        let mut spec = format(scheme, filesystem, "CCCOMA_X64FRE");
        spec.boot_mode = boot_mode;
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: Some(Box::new(
                    rufust_helper_protocol::WindowsCustomization {
                        use_ca2023_bootloaders: true,
                        ..Default::default()
                    },
                )),
                uefi_media_validation: false,
            },
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                HelperEvent::Log { line, .. } if line.starts_with("Replaced 4 EFI bootloader files")
            )),
            "{events:#?}"
        );
        let (_, _, root) = describe(&identity, MIB);
        for (media, wim) in [
            (
                "efi/boot/bootx64.efi",
                "Windows/Boot/EFI_EX/bootmgfw_EX.efi",
            ),
            ("bootmgr.efi", "Windows/Boot/EFI_EX/bootmgr_EX.efi"),
            (
                "efi/microsoft/boot/fonts/wgl4_boot.ttf",
                "Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf",
            ),
            (
                "efi/microsoft/boot/fonts/segmono_boot.ttf",
                "Windows/Boot/Fonts_EX/segmono_boot_EX.ttf",
            ),
        ] {
            let mut path = root.clone();
            path.extend(media.split('/'));
            assert_eq!(std::fs::read(&path).expect(media), signed(wim), "{media}");
        }
        // The 2011-signed originals are not kept anywhere on the media.
        let mut loader_dir = root.clone();
        loader_dir.extend(["efi", "boot"]);
        assert_eq!(
            std::fs::read_dir(loader_dir).expect("efi/boot").count(),
            1,
            "only bootx64.efi"
        );
    }
}

/// The CA 2023 option together with runtime UEFI media validation (Rufus
/// 4.16 fixed the list not covering the replaced files): the 2023-signed
/// loader is what `bootx64_original.efi` holds and what the list sums, and
/// `bootmgr.efi` and the replaced font are listed with their new bytes.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn lists_the_ca2023_files_in_the_validation_list() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let install = rufust_image::wim::fixture(
        r#"<WIM><IMAGE INDEX="1"><NAME>Windows 11 Pro</NAME><DISPLAYNAME>Windows 11 Pro</DISPLAYNAME>
<WINDOWS><ARCH>9</ARCH><VERSION><MAJOR>10</MAJOR><MINOR>0</MINOR><BUILD>26200</BUILD></VERSION></WINDOWS></IMAGE></WIM>"#,
    );
    let iso = scratch("windows-25h2-validated.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 50_000),
            Node::File("bootmgr.efi", 40_000),
            Node::Dir(
                "efi",
                vec![
                    Node::Dir("boot", vec![Node::File("bootx64.efi", 30_000)]),
                    Node::Dir(
                        "microsoft",
                        vec![Node::Dir(
                            "boot",
                            vec![Node::Dir("fonts", vec![Node::File("wgl4_boot.ttf", 500)])],
                        )],
                    ),
                ],
            ),
            Node::Dir(
                "sources",
                vec![
                    Node::Bytes(
                        "boot.wim",
                        rufust_image::wim_read::fixture::BOOT_LZX.to_vec(),
                    ),
                    Node::Bytes("install.wim", install),
                ],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    let signed = rufust_image::wim_read::fixture::setup_files(true);
    let md5_of = |path: &str| {
        let bytes = &signed
            .iter()
            .find(|(name, _)| *name == path)
            .expect("fixture file")
            .1;
        hex_lower(&Md5::digest(bytes))
    };
    let mut spec = format(PartitionScheme::Gpt, FileSystem::Ntfs, "CCCOMA_X64FRE");
    spec.boot_mode = BootMode::Uefi;
    run(
        &identity,
        HelperOperation::WriteMedia {
            write_mode: WriteMode::IsoFileCopy,
            source: SourceSpec {
                path: iso.clone(),
                kind: ImageSourceKind::Iso,
                size_bytes: size,
                decompressed_size_bytes: None,
                expected_sha256: None,
            },
            format: spec,
            verification: VerificationLevel::FullReadback,
            bad_blocks: None,
            install_bootloader: None,
            windows_customization: Some(Box::new(rufust_helper_protocol::WindowsCustomization {
                use_ca2023_bootloaders: true,
                ..Default::default()
            })),
            uefi_media_validation: true,
        },
    );
    let (_, _, root) = describe(&identity, MIB);
    let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
    let mut listed = Vec::new();
    for line in text.lines().skip(1) {
        let (sum, name) = line.split_once("  ./").expect("md5sum line");
        let bytes = std::fs::read(root.join(name)).expect("listed file");
        assert_eq!(sum, hex_lower(&Md5::digest(&bytes)), "{name}");
        listed.push((name.to_owned(), sum.to_owned()));
    }
    let sum_of = |name: &str| {
        listed
            .iter()
            .find(|(listed, _)| listed == name)
            .map(|(_, sum)| sum.clone())
            .unwrap_or_else(|| panic!("{name} is not listed: {listed:?}"))
    };
    assert_eq!(
        sum_of("efi/boot/bootx64_original.efi"),
        md5_of("Windows/Boot/EFI_EX/bootmgfw_EX.efi")
    );
    assert_eq!(
        sum_of("bootmgr.efi"),
        md5_of("Windows/Boot/EFI_EX/bootmgr_EX.efi")
    );
    assert_eq!(
        sum_of("efi/microsoft/boot/fonts/wgl4_boot.ttf"),
        md5_of("Windows/Boot/Fonts_EX/wgl4_boot_EX.ttf")
    );
    // The validator took the loader's name, and the new font is not the
    // image's to list.
    assert_eq!(
        std::fs::read(root.join("efi").join("boot").join("bootx64.efi")).expect("validator"),
        uefi_validation::LOADERS[1].1
    );
    assert!(!listed
        .iter()
        .any(|(name, _)| name.ends_with("segmono_boot.ttf")));
}

/// How many runs of clusters NTFS gave `path`: 0 for a file small enough to
/// live in its MFT record, 1 for the contiguous layout the AMI NTFS driver
/// needs (<https://github.com/pbatard/AmiNtfsBug>), more when fragmented.
fn ntfs_runs(path: &std::path::Path) -> u32 {
    use std::os::windows::io::AsRawHandle;
    const ERROR_HANDLE_EOF: i32 = 38;
    const ERROR_MORE_DATA: i32 = 234;

    let file = File::open(path).expect("open file");
    let input = STARTING_VCN_INPUT_BUFFER { StartingVcn: 0 };
    // RETRIEVAL_POINTERS_BUFFER holds 8-byte fields; 8 KiB of u64s hold 500
    // runs, far more than a healthy file needs.
    let mut output = vec![0u64; 1024];
    let mut returned = 0u32;
    // SAFETY: the input and output buffers are valid for the lengths given,
    // and the handle stays open for the call.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle().cast(),
            FSCTL_GET_RETRIEVAL_POINTERS,
            (&raw const input).cast(),
            size_of::<STARTING_VCN_INPUT_BUFFER>() as u32,
            output.as_mut_ptr().cast(),
            (output.len() * 8) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        match io::Error::last_os_error().raw_os_error() {
            Some(ERROR_HANDLE_EOF) => return 0,
            Some(ERROR_MORE_DATA) => return u32::MAX,
            _ => panic!(
                "retrieval pointers of {}: {}",
                path.display(),
                io::Error::last_os_error()
            ),
        }
    }
    // The first field is the 32-bit extent count.
    (output[0] & 0xffff_ffff) as u32
}

/// Every file under `directory`, as `/`-separated paths from `root`.
/// Windows' own folders at the root (locked even to administrators) are
/// not part of the media and are skipped.
fn files_under(root: &std::path::Path, directory: &std::path::Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(directory).expect("list directory") {
        let entry = entry.expect("entry");
        let path = entry.path();
        if directory == root
            && ["System Volume Information", "$RECYCLE.BIN"]
                .iter()
                .any(|name| entry.file_name().eq_ignore_ascii_case(name))
        {
            continue;
        }
        if entry.file_type().expect("type").is_dir() {
            files_under(root, &path, found);
        } else {
            let relative = path.strip_prefix(root).expect("under root");
            found.push(
                relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
        }
    }
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn builds_windows_media_with_runtime_uefi_validation() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let iso = scratch("validated.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 50_000),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 5_000_000),
                    Node::File("install.wim", 20_000_000),
                    Node::File("setup.exe", 40_000),
                ],
            ),
            Node::Dir(
                "efi",
                vec![Node::Dir(
                    "boot",
                    vec![
                        Node::File("bootx64.efi", 1_500_000),
                        Node::File("bootia32.efi", 900_000),
                    ],
                )],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    for (scheme, boot_mode, filesystem) in [
        (PartitionScheme::Gpt, BootMode::Uefi, FileSystem::Ntfs),
        (PartitionScheme::Mbr, BootMode::Dual, FileSystem::Fat32),
    ] {
        let mut spec = format(scheme, filesystem, "CCCOMA_X64FRE");
        spec.boot_mode = boot_mode;
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: true,
            },
        );
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Log { line, .. } if line.contains("Created md5sum.txt")
        )));
        let (name, _, root) = describe(&identity, MIB);
        assert_eq!(name, filesystem.as_str());

        // The validators stand where the loaders were, the loaders beside them.
        for (arch, validator) in uefi_validation::LOADERS {
            if *arch != "x64" && *arch != "ia32" {
                continue;
            }
            let file = format!("boot{arch}.efi");
            assert_eq!(
                std::fs::read(root.join("efi").join("boot").join(&file)).expect("validator"),
                *validator,
                "{file}"
            );
            let moved = root
                .join("efi")
                .join("boot")
                .join(format!("boot{arch}_original.efi"));
            assert!(moved.is_file(), "{}", moved.display());
        }
        assert_eq!(
            std::fs::metadata(root.join("efi").join("boot").join("bootx64_original.efi"))
                .expect("original")
                .len(),
            1_500_000
        );

        // md5sum.txt lists every image file (the loaders under their new
        // names) with the sum of the file now on the volume, and totals them.
        let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let mut lines = text.lines();
        let header = lines.next().expect("header");
        let mut listed = Vec::new();
        let mut total = 0u64;
        for line in lines {
            let (sum, name) = line.split_once("  ./").expect("md5sum line");
            let bytes = std::fs::read(root.join(name)).expect("listed file exists");
            assert_eq!(
                sum,
                hex_lower(&Md5::digest(&bytes)),
                "{name} differs from its sum"
            );
            total += bytes.len() as u64;
            listed.push(name.to_owned());
        }
        assert_eq!(header, format!("# md5sum_totalbytes = 0x{total:x}"));
        listed.sort();
        assert_eq!(
            listed,
            [
                "bootmgr",
                "efi/boot/bootia32_original.efi",
                "efi/boot/bootx64_original.efi",
                "sources/boot.wim",
                "sources/install.wim",
                "sources/setup.exe",
            ]
        );
        // What is on the volume is those files, the validators, and the list.
        let mut on_volume = Vec::new();
        files_under(&root, &root, &mut on_volume);
        on_volume.sort();
        let mut expected: Vec<String> = listed.clone();
        expected.extend([
            "efi/boot/bootia32.efi".into(),
            "efi/boot/bootx64.efi".into(),
            "md5sum.txt".into(),
        ]);
        expected.sort();
        assert_eq!(on_volume, expected);

        // The AMI NTFS workaround: each file got its final length first, so
        // NTFS laid it out in one run of clusters.
        if filesystem == FileSystem::Ntfs {
            for name in &on_volume {
                let runs = ntfs_runs(&root.join(name));
                assert!(runs <= 1, "{name} is in {runs} runs");
            }
        }
    }
}

fn winmedia_mbr() -> Vec<u8> {
    let mut sector = vec![0u8; 512];
    winmedia::patch_mbr(&mut sector).expect("patch");
    sector
}

#[test]
#[ignore = "needs an elevated shell and a VHD over 32 GB in RUFUST_TEST_LARGE_DISK"]
fn formats_large_fat32_itself() {
    let Some(identity) = target("RUFUST_TEST_LARGE_DISK") else {
        return;
    };
    assert!(identity.size_bytes > LARGE_FAT32 + GIB);
    run(
        &identity,
        HelperOperation::FormatMedia {
            format: format(PartitionScheme::Mbr, FileSystem::Fat32, "big fat"),
            bad_blocks: None,
            freedos: None,
        },
    );
    let (name, label, root) = describe(&identity, MIB);
    assert_eq!(name, "FAT32");
    assert_eq!(label, "BIG FAT");
    std::fs::write(root.join("probe.txt"), b"rufust").expect("write");
    assert_eq!(
        std::fs::read(root.join("probe.txt")).expect("read"),
        b"rufust"
    );
}

#[test]
#[ignore = "needs an elevated shell, RUFUST_TEST_DISK, and RUFUST_TEST_VHD_SOURCE"]
fn writes_a_virtual_disk_image() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let Some(source) = std::env::var_os("RUFUST_TEST_VHD_SOURCE").map(PathBuf::from) else {
        return;
    };
    let report = rufust_image::analyze(&source).expect("analyze");
    assert!(matches!(
        report.kind,
        ImageSourceKind::Vhd | ImageSourceKind::Vhdx
    ));
    let expanded = source::virtual_size(&source, report.kind).expect("virtual size");
    run(
        &identity,
        HelperOperation::WriteMedia {
            write_mode: WriteMode::DdImage,
            source: SourceSpec {
                path: source.clone(),
                kind: report.kind,
                size_bytes: report.size_bytes,
                decompressed_size_bytes: Some(expanded),
                expected_sha256: None,
            },
            format: format(PartitionScheme::Mbr, FileSystem::Fat32, ""),
            verification: VerificationLevel::FullReadback,
            bad_blocks: None,
            install_bootloader: None,
            windows_customization: None,
            uefi_media_validation: false,
        },
    );
}

/// FreeDOS media on FAT16 and FAT32, read back through Windows' own FAT
/// driver: the files, their attributes, the boot record, and the Rufus MBR.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn freedos_media_boots_from_its_own_files() {
    use std::os::windows::fs::MetadataExt;

    use rufust_boot::dos_locale::DosLocale;
    use rufust_boot::freedos::{LOCALE_FILES, MBR_RUFUS, SYSTEM_FILES};
    use rufust_helper_protocol::FreeDosOptions;

    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let locale = DosLocale::new("gr", 858).expect("locale");
    for (filesystem, expected, mbr_type) in [
        (FileSystem::Fat, "FAT", 0x0e),
        (FileSystem::Fat32, "FAT32", 0x0c),
    ] {
        run(
            &identity,
            HelperOperation::FormatMedia {
                format: FormatSpec {
                    boot_mode: BootMode::Bios,
                    ..format(PartitionScheme::Mbr, filesystem, "FREEDOS")
                },
                bad_blocks: None,
                freedos: Some(FreeDosOptions::from_locale(&locale)),
            },
        );
        let (name, label, root) = describe(&identity, MIB);
        assert_eq!(name, expected);
        assert_eq!(label, "FREEDOS");
        for (file, data) in SYSTEM_FILES {
            let path = root.join(file);
            assert_eq!(std::fs::read(&path).expect("system file"), data, "{file}");
            let attributes = std::fs::metadata(&path)
                .expect("metadata")
                .file_attributes();
            // FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
            assert_eq!(attributes & 0x6, 0x6, "{file} attributes");
        }
        for (file, data) in LOCALE_FILES {
            assert_eq!(
                std::fs::read(root.join("LOCALE").join(file)).expect("locale file"),
                data,
                "{file}"
            );
        }
        assert_eq!(
            std::fs::read(root.join("AUTOEXEC.BAT")).expect("AUTOEXEC.BAT"),
            locale.autoexec_bat()
        );
        assert_eq!(
            Some(std::fs::read(root.join("CONFIG.SYS")).expect("CONFIG.SYS")),
            locale.config_sys()
        );

        let mbr = read_disk(&identity, 0, 512);
        assert_eq!(&mbr[..MBR_RUFUS.len()], MBR_RUFUS);
        assert_eq!(mbr[0x1be], 0x80, "active partition");
        assert_eq!(mbr[0x1c2], mbr_type);
        assert_eq!(&mbr[0x1fe..], &[0x55, 0xaa]);
        let boot = read_disk(&identity, MIB, 512);
        assert!(boot.windows(11).any(|name| name == b"KERNEL  SYS"));
        assert_eq!(&boot[0x1c..0x20], &((MIB / 512) as u32).to_le_bytes());
    }
}

/// A label that no file system stores whole: more than 11 characters,
/// accents, and CJK.
const EXTENDED_LABEL: &str = "Rufust – étiquette 日本語, long";

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn writes_the_extended_label_files_only_on_request() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    for (scheme, filesystem) in [
        (PartitionScheme::Gpt, FileSystem::Ntfs),
        (PartitionScheme::Mbr, FileSystem::Fat32),
        (PartitionScheme::Mbr, FileSystem::ExFat),
        (PartitionScheme::Gpt, FileSystem::Udf),
    ] {
        for wanted in [true, false] {
            let stored = filesystem.volume_label("Rufust label");
            let mut spec = format(scheme, filesystem, &stored);
            spec.extended_label = wanted.then(|| EXTENDED_LABEL.to_owned());
            let events = run(
                &identity,
                HelperOperation::FormatMedia {
                    format: spec,
                    bad_blocks: None,
                    freedos: None,
                },
            );
            let (_, label, root) = describe(&identity, MIB);
            // The file system keeps its own, shortened label either way.
            assert_eq!(label, stored);
            let inf = std::fs::read(root.join("autorun.inf"));
            let ico = std::fs::read(root.join("autorun.ico"));
            let logged = events.iter().any(|event| {
                matches!(event, HelperEvent::Log { line, .. }
                    if line == "Created autorun.inf and autorun.ico")
            });
            if wanted {
                // The label as typed, in UTF-16LE, and the Rufus icon set.
                assert_eq!(
                    inf.expect("autorun.inf"),
                    crate::autorun::inf(EXTENDED_LABEL),
                    "{scheme:?} {filesystem:?}"
                );
                assert_eq!(ico.expect("autorun.ico"), crate::autorun::icon());
                assert!(logged);
            } else {
                assert!(inf.is_err() && ico.is_err(), "{scheme:?} {filesystem:?}");
                assert!(!logged);
            }
        }
    }
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn windows_media_keeps_an_images_autorun_inf_and_adds_one_otherwise() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let iso = |name: &str, autorun: bool| {
        let mut files = vec![
            Node::File("bootmgr", 50_000),
            Node::Dir("sources", vec![Node::File("install.wim", 2_000_000)]),
            Node::Dir(
                "efi",
                vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 100_000)])],
            ),
        ];
        if autorun {
            files.push(Node::File("autorun.inf", 120));
        }
        let path = scratch(name);
        std::fs::write(&path, fixture::udf(files)).expect("ISO fixture");
        path
    };
    for own_autorun in [true, false] {
        let path = iso(&format!("autorun-{own_autorun}.iso"), own_autorun);
        let size = std::fs::metadata(&path).expect("size").len();
        let mut spec = format(PartitionScheme::Gpt, FileSystem::Ntfs, "CCCOMA_X64FRE");
        spec.boot_mode = BootMode::Uefi;
        spec.extended_label = Some(EXTENDED_LABEL.into());
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path,
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
        );
        let (_, _, root) = describe(&identity, MIB);
        let inf = std::fs::read(root.join("autorun.inf")).expect("autorun.inf");
        let logged = |wanted: &str| {
            events.iter().any(
                |event| matches!(event, HelperEvent::Log { line, .. } if line.starts_with(wanted)),
            )
        };
        if own_autorun {
            // The image's own file stays, and no icon is added for it.
            assert_eq!(inf, (0..120).map(fixture::pattern).collect::<Vec<_>>());
            assert!(!root.join("autorun.ico").exists());
            assert!(logged("autorun.inf already exists - keeping it"));
        } else {
            assert_eq!(inf, crate::autorun::inf(EXTENDED_LABEL));
            assert_eq!(
                std::fs::read(root.join("autorun.ico")).expect("autorun.ico"),
                crate::autorun::icon()
            );
            assert!(logged("Created autorun.inf and autorun.ico"));
        }
        // Verification read the added files back with the copied ones.
        assert!(events.iter().any(|event| matches!(
            event,
            HelperEvent::Progress {
                stage: ProgressStage::Verifying,
                ..
            }
        )));
    }
}

#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn runs_a_two_pass_bad_block_test_before_formatting() {
    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let mut spec = format(PartitionScheme::Gpt, FileSystem::Ntfs, "TWO PASSES");
    spec.extended_label = Some(EXTENDED_LABEL.into());
    let events = run(
        &identity,
        HelperOperation::FormatMedia {
            format: spec,
            bad_blocks: Some(BadBlockPasses::Two),
            freedos: None,
        },
    );
    let logged: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            HelperEvent::Log { line, .. } if line.starts_with("Bad-block test") => {
                Some(line.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        logged,
        [
            "Bad-block test: 2 passes",
            "Bad-block test: pass 1 of 2, pattern 0x55",
            "Bad-block test: pass 2 of 2, pattern 0xAA",
            "Bad-block test passed.",
        ]
    );
    // Progress ran across both passes and ended at the total: two passes
    // each write and read the whole device.
    let progress: Vec<(u64, u64, &str)> = events
        .iter()
        .filter_map(|event| match event {
            HelperEvent::Progress {
                stage: ProgressStage::TestingMedia,
                unit: rufust_core::progress::ProgressUnit::Bytes,
                completed,
                total: Some(total),
                detail: Some(detail),
                ..
            } => Some((*completed, *total, detail.as_str())),
            _ => None,
        })
        .collect();
    assert!(progress
        .iter()
        .any(|(_, _, detail)| detail.contains("pass 2 of 2")));
    let (done, total, _) = *progress.last().expect("progress");
    assert_eq!(done, total);
    assert_eq!(total, identity.size_bytes * 4);
    // The device is then formatted as asked, with the label files.
    let (name, label, root) = describe(&identity, MIB);
    assert_eq!((name.as_str(), label.as_str()), ("NTFS", "TWO PASSES"));
    assert_eq!(
        std::fs::read(root.join("autorun.inf")).expect("autorun.inf"),
        crate::autorun::inf(EXTENDED_LABEL)
    );
}

/// One MBR entry as it sits in sector 0.
struct Entry {
    flag: u8,
    kind: u8,
    first: u32,
    sectors: u32,
}

fn entries(mbr: &[u8]) -> Vec<Entry> {
    (0..4)
        .map(|index| {
            let at = 446 + 16 * index;
            let word = |offset: usize| {
                u32::from_le_bytes([
                    mbr[at + offset],
                    mbr[at + offset + 1],
                    mbr[at + offset + 2],
                    mbr[at + offset + 3],
                ])
            };
            Entry {
                flag: mbr[at],
                kind: mbr[at + 4],
                first: word(8),
                sectors: word(12),
            }
        })
        .filter(|entry| entry.kind != 0)
        .collect()
}

/// "Add fixes for old BIOSes" and the Rufus MBR default, read back from the
/// disk: the partition starts, the extra partition, the boot code (Rufus MBR
/// unless disabled, then Windows 7), and the boot flag that is BIOS drive 0x80.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn builds_old_bios_and_rufus_mbr_media() {
    use rufust_boot::bios::{self, Geometry};
    use rufust_core::plan::BiosBootOptions;

    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let iso = scratch("windows-bios.iso");
    std::fs::write(
        &iso,
        fixture::udf(vec![
            Node::File("bootmgr", 50_000),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 5_000_000),
                    Node::File("install.wim", 20_000_000),
                ],
            ),
            Node::Dir(
                "efi",
                vec![Node::Dir(
                    "boot",
                    vec![Node::File("bootx64.efi", 1_500_000)],
                )],
            ),
        ]),
    )
    .expect("ISO fixture");
    let size = std::fs::metadata(&iso).expect("size").len();
    let sector = u64::from(identity.logical_sector_size);
    let tracks = platform::sectors_per_track(&identity.sysfs_path).expect("geometry");
    let geometry = Geometry::new(identity.logical_sector_size, tracks);

    // (file system, old-BIOS fixes, Rufus MBR disabled).
    let cases = [
        (FileSystem::Fat32, true, false),
        (FileSystem::Ntfs, true, false),
        (FileSystem::Fat32, false, false),
        (FileSystem::Fat32, true, true),
        (FileSystem::Ntfs, false, true),
    ];
    for (filesystem, old_bios_fixes, disable_rufus_mbr) in cases {
        let what =
            format!("{filesystem:?} fixes={old_bios_fixes} rufus disabled={disable_rufus_mbr}");
        let mut spec = format(PartitionScheme::Mbr, filesystem, "CCCOMA_X64FRE");
        spec.boot_mode = BootMode::Dual;
        spec.bios = BiosBootOptions {
            old_bios_fixes,
            disable_rufus_mbr,
        };
        let events = run(
            &identity,
            HelperOperation::WriteMedia {
                write_mode: WriteMode::IsoFileCopy,
                source: SourceSpec {
                    path: iso.clone(),
                    kind: ImageSourceKind::Iso,
                    size_bytes: size,
                    decompressed_size_bytes: None,
                    expected_sha256: None,
                },
                format: spec,
                verification: VerificationLevel::FullReadback,
                bad_blocks: None,
                install_bootloader: None,
                windows_customization: None,
                uefi_media_validation: false,
            },
        );
        assert!(
            events.iter().any(|event| matches!(
                event,
                HelperEvent::Progress {
                    stage: ProgressStage::Verifying,
                    ..
                }
            )),
            "{what}"
        );

        let mbr = read_disk(&identity, 0, 512);
        assert_eq!(&mbr[510..], &[0x55, 0xaa], "{what}");
        let found = entries(&mbr);
        let uefi_ntfs = filesystem == FileSystem::Ntfs;
        assert_eq!(
            found.len(),
            2 - usize::from(!uefi_ntfs && !old_bios_fixes),
            "{what}"
        );

        // The data partition: one MiB in, or two tracks in with the fixes.
        // upstream aligns to the cluster size the file system will have; NTFS
        // refuses a partition that starts elsewhere (FCC_ALIGNMENT_VIOLATION).
        let cluster = bios::effective_cluster_size(
            filesystem,
            None,
            identity.size_bytes,
            identity.logical_sector_size,
        );
        let expected =
            bios::old_bios_layout(identity.size_bytes, geometry, Some(cluster), uefi_ntfs)
                .expect("expected layout");
        let data_start = if old_bios_fixes {
            expected.main.offset
        } else {
            MIB
        };
        assert_eq!(u64::from(found[0].first) * sector, data_start, "{what}");
        if old_bios_fixes {
            assert_eq!(
                data_start,
                geometry.bytes_per_track().div_ceil(u64::from(cluster)) * u64::from(cluster) * 2,
                "{what}"
            );
            assert_eq!(
                data_start % u64::from(cluster),
                0,
                "{what}: cluster-aligned"
            );
            assert_eq!(
                u64::from(found[0].sectors) * sector,
                expected.main.size,
                "{what}"
            );
            let extra = expected
                .uefi_ntfs
                .or(expected.compat)
                .expect("extra partition");
            assert_eq!(u64::from(found[1].first) * sector, extra.offset, "{what}");
            assert_eq!(u64::from(found[1].sectors) * sector, extra.size, "{what}");
            // Upstream's type for each: 0xEF with UEFI:NTFS, else 0xEA.
            assert_eq!(found[1].kind, if uefi_ntfs { 0xef } else { 0xea }, "{what}");
            assert_eq!(found[1].flag, 0, "{what}");
        } else if uefi_ntfs {
            assert_eq!(found[1].kind, 0xef, "{what}");
        }
        // Windows' formatter may switch FAT32 between its LBA and CHS types.
        let kinds: &[u8] = if uefi_ntfs { &[0x07] } else { &[0x0b, 0x0c] };
        assert!(
            kinds.contains(&found[0].kind),
            "{what}: type {:#04x}",
            found[0].kind
        );

        // The boot code: upstream's default Rufus MBR, or Windows 7's once it is
        // disabled. Either way the first partition is BIOS drive 0x80.
        if disable_rufus_mbr {
            assert_eq!(&mbr[..440], &winmedia_mbr()[..440], "{what}");
        } else {
            assert_eq!(&mbr[..440], bios::MBR_RUFUS, "{what}");
        }
        assert_eq!(found[0].flag, 0x80, "{what}");
        let boot = read_disk(&identity, u64::from(found[0].first) * sector, 512);
        assert_eq!(&boot[510..], &[0x55, 0xaa], "{what}");
        if filesystem == FileSystem::Ntfs {
            // Our boot record patch writes where the partition starts.
            let hidden = u32::from_le_bytes([boot[0x1c], boot[0x1d], boot[0x1e], boot[0x1f]]);
            assert_eq!(hidden, found[0].first, "{what}: NTFS hidden sectors");
        }

        let (name, _, root) = describe(&identity, data_start);
        assert_eq!(name, filesystem.as_str(), "{what}");
        let bootmgr = std::fs::read(root.join("bootmgr")).expect("bootmgr");
        assert_eq!(bootmgr.len(), 50_000, "{what}");
        if uefi_ntfs {
            let (name, label, _) = describe(&identity, u64::from(found[1].first) * sector);
            assert_eq!(
                (name.as_str(), label.as_str()),
                ("FAT", winmedia::UEFI_NTFS_LABEL)
            );
        }
    }
}

/// FreeDOS media with upstream's "Add fixes for old BIOSes" and the Rufus MBR
/// setting: `CreatePartition` and `WriteMBR` treat it like any bootable MBR
/// media, so the layout, the extra 0xEA partition, and the boot code follow
/// the same choices, and the files still read back through Windows.
#[test]
#[ignore = "needs an elevated shell and an attached VHD in RUFUST_TEST_DISK"]
fn freedos_media_takes_the_old_bios_fixes_and_the_mbr_setting() {
    use rufust_boot::bios::{self, Geometry};
    use rufust_boot::dos_locale::DosLocale;
    use rufust_boot::freedos::SYSTEM_FILES;
    use rufust_core::plan::BiosBootOptions;
    use rufust_helper_protocol::FreeDosOptions;

    let Some(identity) = target("RUFUST_TEST_DISK") else {
        return;
    };
    let sector = u64::from(identity.logical_sector_size);
    let tracks = platform::sectors_per_track(&identity.sysfs_path).expect("geometry");
    let geometry = Geometry::new(identity.logical_sector_size, tracks);
    let locale = DosLocale::new("gr", 858).expect("locale");
    // (file system, old-BIOS fixes, Rufus MBR disabled)
    for (filesystem, old_bios_fixes, disable_rufus_mbr) in [
        (FileSystem::Fat32, true, false),
        (FileSystem::Fat, true, true),
        (FileSystem::Fat32, false, true),
    ] {
        let what =
            format!("{filesystem:?} fixes={old_bios_fixes} rufus disabled={disable_rufus_mbr}");
        run(
            &identity,
            HelperOperation::FormatMedia {
                format: FormatSpec {
                    boot_mode: BootMode::Bios,
                    bios: BiosBootOptions {
                        old_bios_fixes,
                        disable_rufus_mbr,
                    },
                    ..format(PartitionScheme::Mbr, filesystem, "FREEDOS")
                },
                bad_blocks: None,
                freedos: Some(FreeDosOptions::from_locale(&locale)),
            },
        );
        let mbr = read_disk(&identity, 0, 512);
        let found = entries(&mbr);
        assert_eq!(found.len(), 1 + usize::from(old_bios_fixes), "{what}");
        let data_start = if old_bios_fixes {
            let cluster = bios::effective_cluster_size(
                filesystem,
                None,
                identity.size_bytes,
                identity.logical_sector_size,
            );
            let layout = bios::old_bios_layout_for(
                identity.size_bytes,
                geometry,
                Some(cluster),
                false,
                2 * MIB,
            )
            .expect("layout");
            assert_eq!(layout.main.offset % u64::from(cluster), 0, "{what}");
            let compat = layout.compat.expect("BIOS Compatibility partition");
            assert_eq!(u64::from(found[1].first) * sector, compat.offset, "{what}");
            assert_eq!(found[1].kind, 0xea, "{what}");
            assert_eq!(found[1].flag, 0, "{what}");
            assert_eq!(
                u64::from(found[0].sectors) * sector,
                layout.main.size,
                "{what}"
            );
            layout.main.offset
        } else {
            MIB
        };
        assert_eq!(u64::from(found[0].first) * sector, data_start, "{what}");
        // Active, FAT LBA, and the boot code the setting selects.
        assert_eq!(found[0].flag, 0x80, "{what}");
        let lba = if filesystem == FileSystem::Fat32 {
            0x0c
        } else {
            0x0e
        };
        assert_eq!(found[0].kind, lba, "{what}");
        if disable_rufus_mbr {
            assert_eq!(&mbr[..440], &winmedia_mbr()[..440], "{what}");
        } else {
            assert_eq!(&mbr[..440], bios::MBR_RUFUS, "{what}");
        }
        let (name, _, root) = describe(&identity, data_start);
        assert_eq!(
            name,
            if filesystem == FileSystem::Fat32 {
                "FAT32"
            } else {
                "FAT"
            }
        );
        for (file, data) in SYSTEM_FILES {
            assert_eq!(
                std::fs::read(root.join(file)).expect("system file"),
                data,
                "{what}: {file}"
            );
        }
        let boot = read_disk(&identity, data_start, 512);
        assert!(
            boot.windows(11).any(|name| name == b"KERNEL  SYS"),
            "{what}"
        );
    }
}
