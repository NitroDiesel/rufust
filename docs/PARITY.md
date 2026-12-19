# Upstream Rufus feature parity

Goal: every upstream Rufus feature exists in Rufust, implemented safely
on Linux. This tracker lists each upstream feature, its status here, and the
planned order. Upstream reference: `src/rufus.rc`, `src/rufus.c`,
`src/format.c`, `src/iso.c`, and `res/loc/rufus.loc` of
[pbatard/rufus](https://github.com/pbatard/rufus).

Status: **done** works end to end; **partial** works with a stated gap;
**planned** is not yet implemented. [`CAPABILITIES.md`](CAPABILITIES.md)
remains the authority on what a release enables.

## Drive properties

| Upstream feature | Status | Notes |
|---|---|---|
| Device list with hot-plug refresh | done | sysfs + mountinfo; system disks rejected. |
| List USB hard drives (advanced) | done | Expert option. |
| Boot selection: Disk or ISO image | partial | Raw, ISOHybrid, compressed, VHD/VHDX, and Windows ISOs done (0.1.6). Linux and other ISOs in ISO (file copy) mode: UEFI loaders (as files or from `efi.img`/El Torito), Syslinux 4.07 or 6.04-pre1 and GRUB 2.16 for BIOS, label patching of boot configs; upstream downloads other Syslinux/GRUB versions, Rufust refuses BIOS for those with the reason and still writes them for UEFI. GRUB4DOS, ReactOS, KolibriOS, and Syslinux on NTFS are not installed yet. |
| ISOHybrid: "Write in ISO Image mode (Recommended)" or "DD Image mode" | done | Asked on Start, as upstream, unless the image is DD-only (Manjaro, Pop!_OS, Proxmox, openSUSE installers, UEFI GRUB without FAT); ISO mode is shown disabled with its reason when the options cannot build it. |
| Boot selection: Non bootable | done | Format only. |
| Boot selection: FreeDOS | done | Upstream's layout on Linux (udisks2 and the native helper) and Windows: MBR with the Rufus MBR, one active FAT16 ("FAT") or FAT32 partition for BIOS, the ms-sys FreeDOS boot record, upstream's FreeDOS 1.4 files, and `AUTOEXEC.BAT`/`CONFIG.SYS` for the keyboard and code page chosen from the system locale as `dos_locale.c` does. Label defaults to `FREEDOS`. A QEMU/SeaBIOS boot test is a follow-up. |
| Boot selection: Syslinux, ReactOS, GRUB, GRUB4DOS, UEFI:NTFS (cheat mode) | planned | UEFI:NTFS payload is bundled (0.1.6); the cheat-mode entries follow bootloader installation. |
| Image option: Standard Windows installation | done | 0.1.6. |
| Image option: Windows To Go | planned | Needs wimlib apply, BCD, and offline registry. |
| Persistent partition size (Linux live) | planned | Slider exists; capability stays blocked. |
| Partition scheme MBR / GPT / super floppy | done | Super Floppy Disk is offered for non-bootable formats only, as upstream (0.1.7). |
| Target system BIOS / UEFI / BIOS or UEFI | partial | Honored for Windows media (0.1.6): UEFI:NTFS for UEFI, Windows 7 MBR and boot record for BIOS. Follows the scheme like upstream. |
| Add fixes for old BIOSes (extra partition, alignment) | done | Upstream `CreatePartition` arithmetic for Windows installer media, Linux (and other) ISOs in ISO file-copy mode, and FreeDOS on MBR with a BIOS target (Linux udisks2 and native helper, Windows): the data partition two tracks in, rounded up to the cluster size the file system will have, and a one-track type 0xEA partition at the end (not added when UEFI:NTFS is). Enabled only where upstream enables it: bootable media a BIOS boots from MBR, not DD-only images. GRUB's `core.img` (43 KB) still fits before the moved partition. |
| Use Rufus MBR (Alt-A toggle) with BIOS ID | done | As in 4.16 (it has no control or ID choice in its window): the Rufus MBR is the default boot code for Windows installer media and FreeDOS (the fallback of `WriteMBR`; Syslinux and GRUB media keep their own MBR, as upstream), and the Windows 7 MBR is written only when the Rufus MBR is disabled with Alt-A, saved as `disable_rufus_mbr` (upstream `SETTING_DISABLE_RUFUS_MBR`) and logged as "Use Rufus MBR enabled/disabled". The first partition's boot flag is 0x80: upstream's 0x81 (`needs_masquerading`) is for WinPE 1.x images, which Rufust does not build. |
| Runtime UEFI media validation (uefi-md5sum) | done | An Expert option (off by default, remembered across sessions, in the Advanced section after "Add fixes for old BIOSes", as upstream) for Windows installer media and Linux (and other) ISOs in file-copy mode. It writes `md5sum.txt` from the MD5 of the bytes copied (upstream's format and order) and puts the bundled uefi-md5sum loaders in front of `efi/boot/boot<arch>.efi`, the originals kept as `boot<arch>_original.efi`. Files the customization and the CA 2023 option replace are listed with their final bytes and names (Rufus 4.16). Deviations: split `install.swm` parts are listed (upstream lists none), and the list is finalized for images that ship `MD5SUMS` instead of `md5sum.txt`. Not yet boot-tested on firmware. |
| UEFI bootloader revocation / DBX checks | planned | Needs signed DBX data. |
| Download ISO (Fido) | planned | Needs HTTPS + signature policy from SAFETY.md. |
| ISO volume name proposed as label | done | 0.1.5. |

## Format options

| Upstream feature | Status | Notes |
|---|---|---|
| Volume label | done | Converted per filesystem like `ToValidLabel` (0.1.5). |
| File system FAT, FAT32, exFAT, NTFS, UDF, ext2/3/4 | done | ReFS has no Linux formatter. |
| Cluster size | done | |
| Quick format / slow format | done | |
| Check device for bad blocks | done | Upstream's list of passes beside the box (enabled with it): 1 pass (0x55, the default), 2 passes (0x55, 0xAA), and 4 passes for SLC, MLC, or TLC NAND with upstream's patterns. Each pass writes a pattern over the whole device and reads it back; progress and the log name the pass. The first pass stamps every 512 KiB block with its number to catch fake capacity, and the test stops at 256 bad blocks, as upstream. The pass choice is not remembered, as upstream. The pkexec fallback uses the same built-in test for DD writes. Format jobs through pkexec use `badblocks` once per pattern without the stamps. |
| Create extended label and icon files (autorun.inf) | done | On by default, as upstream, and off for ext2/3/4 and disk-image writes. Writes `autorun.inf` (UTF-16LE, with the label as typed instead of the file system's shortened one) and `autorun.ico` (the Rufus icon set) after a plain format, Windows media, or Linux ISO file-copy media, and keeps an `autorun.inf` the image already has. A volume that cannot take the files only logs, as upstream. |

## Windows media

| Upstream feature | Status | Notes |
|---|---|---|
| Windows installer from ISO (NTFS/exFAT + UEFI:NTFS, or FAT32) | done | 0.1.6, with BIOS boot records on MBR. |
| Split install.wim > 4 GB on FAT32 | done | Pure-Rust port of upstream's `WimSplitFile` (wimlib `wimlib_split`, 4094 MiB parts) into `install.swm`, `install2.swm`, ...; resources are copied as stored. Each part counts its whole file, blob table included, against the part size, so no part exceeds 4 GiB. Solid (ESD/LZMS), pipable, and already-split WIMs stay blocked, as in wimlib. Parts are read back like every copied file. |
| Windows User Experience dialog: bypass TPM/Secure Boot/RAM, no online account, local account, regional options, no data collection, no BitLocker, QoL improvements, SkuSiPolicy.p7b, S-Mode | done | 1.0.0. Shown on Start for Windows 10/11 media with upstream's options per build; choices persist. The answer file is `autounattend.xml` at the media root with upstream's `RunSynchronous` bypass (upstream's own fallback), since Rufust does not rewrite `boot.wim`. Includes upstream's empty `appraiserres.dll` and signed Setup wrapper for in-place upgrades. S-Mode appears while Advanced is open, like upstream's expert mode. |
| Silent erase-and-install option | done | 1.0.0, with the edition choice, the three acknowledgements, and the ` (SILENT)` label. |
| Create copied files at their final length (AMI NTFS UEFI driver workaround, Rufus 4.16) | done | Rufust reserves space up front to reduce NTFS fragmentation for the AMI UEFI NTFS driver. Windows sets the end of file. Linux uses `fallocate` where supported and skips FAT and exFAT to avoid zero-filling before the copy. |
| Windows CA 2023 signed bootloaders | done | Unreleased. Offered for Windows 11 build 26200+ like upstream. A pure-Rust WIM reader (LZX, XPRESS; LZMS/solid refused) extracts `EFI_EX`/`Fonts_EX` from `boot.wim` image 2 and replaces the fonts, `efi/boot/boot*.efi`, and `bootmgr.efi` with upstream's log lines. The replaced files are listed by `rufust_image::ca2023` and are what runtime UEFI media validation puts in `md5sum.txt`. |
| Windows To Go | planned | |
| VHD/VHDX/FFU write | partial | VHD/VHDX done; FFU blocked. |

## Other tools

| Upstream feature | Status | Notes |
|---|---|---|
| MD5/SHA-1/SHA-256/SHA-512 checksums | done | |
| Log window | done | Save button (native save dialog) and the opt-in persistent log (Ctrl+P, appended to `rufust.log` beside the settings). Upstream rewrites `rufus.log` on every exit; Rufust writes nothing unless asked, per SAFETY.md. Upstream's Clear button is not ported. |
| About dialog | done | |
| Light/dark theme | done | Linux addition. A manual choice is remembered (system, light, or dark; upstream's `DarkMode`, which only Ctrl+Alt+D sets). |
| Drive capture to VHD/VHDX/ISO/FFU | planned | Needs a user-opened output descriptor. |
| Language selection (i18n) | planned | `rufust-i18n` groundwork only. |
| Update check | planned | Native packages update through the distribution. |
| Settings persistence and expert/cheat-mode shortcuts | partial | Remembered: display units, Windows User Experience choices (never the silent install), runtime UEFI media validation, the open Advanced section, expert mode, the persistent log, and a manual theme. Upstream does not remember quick format, the label, the cluster size, the file system, USB-hard-disk listing, or the last image folder (Windows and the portal remember the folder), so Rufust does not either. Bound chords: Ctrl+L, Ctrl+P, Alt+F, Ctrl+Alt+E, Ctrl+Alt+D, each logging "<feature> enabled/disabled". The other Alt/Ctrl chords stay unbound until their feature exists: Rufus MBR (Alt+A), fake-drive detection (Alt+B), dual UEFI/BIOS mode (Alt+E), extra hashes (Alt+H), ISO/DD mode (Alt+I), Joliet and Rock Ridge (Alt+J/K), large FAT32 (Alt+L), boot marker (Alt+M), file indexing (Alt+Q), timestamps (Alt+T), VDS (Alt+V), zeroing (Alt+Z), non-USB removable drives (Ctrl+Alt+F), and the rest. |
| Drag-and-drop image selection | done | The first dropped file is selected like Select. Works on Windows and X11; winit has no Wayland drag-and-drop, so a native Wayland window needs Select. |

## Linux additions

- Plug-and-play: every write goes through udisks2, so the AppImage needs
  nothing installed (0.1.6). The native helper is the fallback.
- Selectable size and speed units for progress, with time left (0.1.8); binary KiB/MiB/GiB and decimal KB/MB/GB sizes (1.0.1).

## Order

1. ~~Windows installer media with UEFI:NTFS and BIOS boot records~~ (0.1.6)
   and ~~FAT32 with split WIM~~.
2. ~~Windows User Experience options through `autounattend.xml`~~ (1.0.0);
   ~~the Windows CA 2023 bootloader option~~ (unreleased).
3. ~~Plug-and-play AppImage through udisks2~~ (0.1.6).
4. ~~Non-hybrid Linux ISO file-copy with Syslinux/GRUB~~ (first slice: UEFI, Syslinux 4/6 on FAT32, GRUB 2.16, with the old-BIOS fixes and the extended label); remaining: Syslinux on NTFS, GRUB4DOS, ReactOS/KolibriOS, Rock Ridge names, boot tests; then persistence.
5. ~~FreeDOS, bad-block passes, extended label/icon, old-BIOS fixes, Rufus MBR~~
   (the old-BIOS fixes for Windows, FreeDOS and Linux file-copy media; the
   Rufus MBR for Windows and FreeDOS media, since Syslinux and GRUB media
   keep their own MBR as upstream `WriteMBR` does).
6. Drive capture, Windows To Go, ISO download, revocation checks, i18n.

Each step ships as its own reviewed PR and release with tests, and updates
this file and `CAPABILITIES.md`.
