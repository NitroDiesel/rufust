# Capability and compatibility matrix

Rufust preserves upstream concepts where each platform has a safe implementation. The tables first describe Linux; the [Windows](#windows) section lists what differs there. It does not claim that a visible option works until it can be completed end to end. **Available** means enabled in this release; **blocked** means the input is recognized but Start remains disabled with a reason; **planned** means no complete product flow exists yet.

## Available in 1.0

| Capability | Linux implementation | Notes |
|---|---|---|
| Removable-device discovery | Linux sysfs and `/proc/self/mountinfo` | Automatic hotplug refresh plus a manual fallback; root, boot, home, read-only, held and unstable targets are rejected. USB HDDs and fixed disks are explicit expert opt-ins. |
| Authorized destructive operations | The system udisks2 daemon, driven as the desktop user; the short-lived `/usr/libexec/rufust-helper` through `pkexec` where udisks2 is not running | Nothing of ours runs as root on the udisks2 path. udisks2 applies its own polkit policy: partitioning, formatting, and mounting a removable drive need no password on an active local session; opening the raw device (image writes, bad-block tests, BIOS boot code) asks once. Target identity is resolved again immediately before writing. |
| Workbench and confirmation | Shared Linux and Windows desktop | The footer stays visible on shorter displays. Tab stays in open dialogs. Use arrows and Enter to select a device. If it disappears, choose again. Confirmation shows the write mode, boot code and partition count, or says the count is unavailable. Cancel has initial focus. |
| Image checksums | Cancellable background job | The Checksums dialog shows the selected file and selectable digests with Copy all. Changing the source discards stale results. These digests cover the source file, including any compression. |
| File-copy capacity | Before partitioning | The estimate rounds files, directories and split parts to allocation units and includes filesystem overhead. |
| Raw image write | Bounded streaming copy to an exclusively locked target | Supports `.img`, `.raw`, and other raw disk images. Source size, target identity and target capacity are rechecked. |
| ISOHybrid disk-image write | Same raw writer | Hybrid ISO media is written byte-for-byte. |
| Windows installer media | In-process UDF/ISO 9660 extraction onto udisks2-created partitions | Upstream layout: NTFS or exFAT plus a 1 MiB UEFI:NTFS partition (GPT basic data named `UEFI:NTFS` with the no-drive-letter attribute, or MBR type 0xEF), or a single FAT32 partition, where a `sources/install.wim` over 4 GB is split into `install.swm`, `install2.swm`, ... parts as upstream does (4094 MiB parts, resources copied as stored, never recompressed). MBR "BIOS or UEFI" adds the Windows 7 MBR, an active partition, and the ms-sys NTFS/FAT32 boot record. Every copied file and split part is hashed and read back. Needs udisks2. |
| Linux and other ISOs in ISO (file copy) mode | In-process ISO 9660/Joliet/UDF extraction onto udisks2-created partitions | Upstream layout: one FAT32 partition, or NTFS/exFAT plus UEFI:NTFS for UEFI. UEFI uses the image's `boot*.efi` loaders, or the files of its `efi*.img` or El Torito UEFI image when it has none or a broken one. BIOS (MBR) installs Syslinux 4.07 for any Syslinux 4 image or 6.04-pre1 for that exact version (`ldlinux.sys`, boot record, Syslinux MBR, and a root `syslinux.cfg` that loads the image's configuration) on FAT32, or GRUB 2.16 (`boot.img` and `core.img`) for images with that version. Boot configurations naming the ISO label are patched to the USB label (`fix_config`), with the Red Hat 8+ `inst.repo` fix. The "Add fixes for old BIOSes" layout and the extended label files apply as for Windows media; Syslinux and GRUB media keep their own MBR, never the Rufus MBR, as upstream `WriteMBR`. Every file, including the patched `ldlinux.sys`, is read back. ISOHybrid images ask on Start for ISO or DD mode. Needs udisks2. |
| Old-BIOS fixes and the Rufus MBR | Layout and MBR code shared in `rufust-boot`; the udisks2 engine and the native helper write the partition table through the raw device | "Add fixes for old BIOSes" is an Expert option, enabled as upstream enables it: Windows installer media, Linux (and other) ISOs in ISO file-copy mode, and FreeDOS on the MBR scheme with a BIOS target system. It starts the data partition two tracks in (63 sectors per track), rounded up to the cluster size the file system will use (4 KB for NTFS and, on small drives, FAT32), and adds a one-track type 0xEA partition at the end of the disk, or keeps UEFI:NTFS there, as upstream's `CreatePartition`. udisks2 and parted align the partitions they create to 1 MiB, so with the fixes the table is written to sector 0 directly (udisks2: the same authorization as the BIOS boot code, then udev's re-read is awaited; helper: the root helper rereads it). Windows installer media and FreeDOS get upstream's Rufus MBR by default (Syslinux and GRUB media keep their own) (boot flag 0x80), as Rufus 4.16 does; Alt+A turns it off, which saves `disable_rufus_mbr` and writes the Windows 7 MBR instead. |
| Windows User Experience options | Generated answer file written with the Windows media | Upstream's dialog on Start for Windows 10/11 ISOs: bypass TPM/Secure Boot/RAM, no online account, local account, this computer's regional options, no data collection, silent erase-and-install, no BitLocker, QoL improvements, SkuSiPolicy.p7b, and S-Mode (Advanced open or expert mode on). `autounattend.xml` goes to the media root, or `sources/$OEM$/$$/Panther/unattend.xml` without Setup-pass options. The bypass also empties `sources/appraiserres.dll` and, for build 26000+, adds upstream's signed Setup wrapper. Added files are read back like the rest. |
| Windows CA 2023 signed bootloaders | Pure-Rust read-only WIM reader (LZX and XPRESS) on `sources/boot.wim` | Upstream's Windows User Experience option for Windows 11 build 26200+ media. The files of `Windows/Boot/EFI_EX` and `Fonts_EX` are read from Setup image 2 (image 1 of unofficial media, with upstream's warning) before the target is touched, each checked against its SHA-1. Then, as upstream: every `Fonts_EX` file goes to `efi/microsoft/boot/fonts` without `_EX`, `bootmgfw_EX.efi` replaces the first existing `efi/boot/boot{ia32,x64,arm,aa64,…}.efi`, and `bootmgr_EX.efi` replaces `bootmgr.efi` when the image has it. Missing folders ignore the option with upstream's log line; a `boot.wim` Rufust cannot read (LZMS/solid, split, malformed) stops before writing. Replaced files are read back like the rest; `boot.wim` itself is left unchanged. |
| Runtime UEFI media validation | Expert option for ISO file-copy media (Windows and Linux images); applied by the shared file-copy code | Off by default and remembered across sessions. While copying, every file is MD5-hashed from the bytes written; `md5sum.txt` (with upstream's `# md5sum_totalbytes` header and `<md5>  ./<path>` lines, in upstream's depth-first order) goes to the media root, each `efi/boot/boot<arch>.efi` becomes `boot<arch>_original.efi`, and the bundled uefi-md5sum loader (ia32, x64, arm, aa64, riscv64, loongarch64) takes its place. At boot the loader checks the listed files and starts the original. For an existing `md5sum.txt`, Rufust renames loader entries, replaces a split WIM entry with hashes of its parts and refreshes rewritten files. It logs missing files and mismatches, retaining those entries for boot-time checks. It comments out malformed lines and removes self-references and references to a replaced `ldlinux.sys`. A list with no usable entries or over 100,000 lines skips validation with a warning. Installation errors trigger rollback of loaders and list. Files Rufust adds or replaces after the copy are listed with their final bytes and final names: the empty `appraiserres.dll` and the Setup wrapper (with `setup.dll` last), the Windows CA 2023 loaders (as `boot<arch>_original.efi`) and `bootmgr.efi`, boot configurations patched for the USB label, and the `install.swm` parts of a split `install.wim` (upstream lists none). Files only Rufust makes (answer file, `syslinux.cfg`, `ldlinux.sys`, autorun files, the CA 2023 fonts) are not listed. Offered only where the image has a UEFI loader (also from a Linux image's FAT boot image) and the target boots UEFI: not for BIOS-only Windows media, DD-mode images, or format-only. |
| Files created at their final length | `fallocate(2)` on the mounted volume | Rufust reserves space before writing on NTFS to help keep each file in one run. The AMI UEFI NTFS driver misreads fragmented files (<https://github.com/pbatard/AmiNtfsBug>), which made runtime validation report healthy files as corrupt. A file system without `fallocate` (the call fails) is copied as before and, on NTFS, the log says how many files were skipped; `ftruncate` is not used because it can leave a sparse file. Linux skips preallocation on FAT and exFAT to avoid zero-filling files ahead of the cancellable copy. |
| FreeDOS boot media | Upstream's layout and files, written in process | Boot selection "FreeDOS": MBR, BIOS (CSM), FAT ("FAT16") or FAT32, label `FREEDOS` by default. udisks2 or parted partitions and mkfs.fat formats; the FreeDOS boot record, `KERNEL.SYS`, `COMMAND.COM`, the `LOCALE` keyboard/display/code-page files, and `AUTOEXEC.BAT`/`CONFIG.SYS` are then written through the locked raw device (nothing is mounted by the helper), followed by the Rufus MBR, and every file is read back through the FAT. The keyboard and code page come from the configured XKB layout and session locale, mapped as upstream maps Windows' keyboard layout and OEM code page. Needs dosfstools and a drive with 512-byte sectors. |
| Compressed raw images | Fixed-path gzip, bzip2, xz/lzma, zstd and bsdtar providers | Decompressed output is capacity-bounded. Decoder failure or size mismatch is fatal. ZIP requires one unencrypted regular file (stored or deflated), with a matching expanded length and CRC. XZ/LZMA decompression has a 256 MiB memory budget. |
| VHD/VHDX conversion | Read-only `qemu-nbd` + `nbdcopy` stream of a protected source copy | Requires `qemu-nbd`, `nbdinfo`, and `nbdcopy`. Container bytes are never copied as a disk image. Parent-dependent, 4Kn, journal-replay, and ambiguous-CHS images stay rejected. |
| Write verification | SHA-256 of the bytes streamed, followed by target readback | Success is reported only after hash match, `fsync`, and block cache flush. |
| Cancellation | Separate helper process termination with UI event polling | Cancellation leaves an explicit warning that the target may be incomplete. |
| MBR/GPT/super-floppy formatting | udisks2 (`parted` on the helper path) | Super-floppy correctly formats the whole device. |
| FAT/FAT32, exFAT, NTFS, UDF, ext2/3/4 | Distribution formatter tools, run by udisks2 or the helper | Only installed providers appear. Cluster sizes and FAT16 need udisks2 2.10 or newer (`mkfs-args`). Slow format zeroes the device first. |
| Bad-block overwrite test | Upstream's passes: 1 (0x55), 2 (0x55, 0xAA), or 4 for SLC, MLC, or TLC NAND, each written over the whole device and read back | Separate destructive confirmation, which names the passes. Built in for udisks2 and native DD writes, with block numbers stamped in the first pass to catch fake capacity and a stop at 256 bad blocks; for format jobs the native helper runs e2fsprogs `badblocks` once per pattern (no stamps). Progress and the log name each pass, and cancelling stops at the next chunk. A device that passes has its first and last MiB zeroed again before partitioning. |
| Extended label and icon files | `autorun.inf` and `autorun.ico` on the new volume, written through a mount of it | Unavailable for FreeDOS. The label as typed (UTF-16LE) and the Rufus icon set, for plain formats, Windows media, and Linux ISO file-copy media on FAT, FAT32, exFAT, NTFS, and UDF; an image's own `autorun.inf` is kept. The udisks2 path mounts as the user; the helper mounts privately as root (`nosuid,nodev,noexec`) just long enough to write them. Failing to write them is logged, not fatal, as upstream. |
| MD5, SHA-1, SHA-256, SHA-512 | RustCrypto | Runs off the UI thread. MD5/SHA-1 are comparison hashes, never trust decisions. |
| Light and dark presentation | Device Workbench Slint UI | The 560-pixel-wide dialog fits its height to the available screen space between 400 and 720 logical pixels. Focused controls scroll into view. Device identity is shown in the device list and the destructive confirmation, with a continuous write-progress track. |
| Image drag-and-drop | Files dropped on the window, delivered by winit's X11 (XDND) drop events | The first dropped file is selected exactly as Select would: same inspection, same boot-selection rules. It is ignored during an operation, an image inspection, or any dialog, and a folder or a second file is skipped with a log line. A window running natively on Wayland receives no drops, because winit has no Wayland drag-and-drop; use Select there. |
| Log window: Save and persistent log | The portal's save dialog; `rufust.log` beside `settings.conf` | Save writes the log as shown through the native save dialog, as upstream's Log dialog. Nothing is written to disk on its own. Ctrl+P turns on the opt-in persistent log, which appends each session's log (timestamped, at most 1 MiB before it rotates to `rufust.log.old`) when the window closes. The log holds the plan, device identity, stage changes, warnings and errors; it never holds passwords, tokens, or device contents. |
| Remembered settings | `$XDG_CONFIG_HOME/rufust/settings.conf` | Display units, Windows User Experience choices (never the silent install), the open Advanced section, expert mode, the persistent log, and a manual theme (system, light, or dark; `RUFUST_THEME` overrides it). Like upstream, the format options, the verification and bad-block checks, and the USB-hard-disk and fixed-disk listing are not remembered, so each session starts from the safe defaults. |
| Rufus key chords | Window key events | Ctrl+L Log, Ctrl+P persistent log, Alt+F list USB hard drives, Ctrl+Alt+E expert mode (S Mode in the Windows dialog without opening Advanced), Ctrl+Alt+D switch the theme. Each toggle logs upstream's "<feature> enabled/disabled" line. They are blocked behind any dialog, and all but the log and theme chords wait for an operation to end. Chords for features Rufust lacks stay unbound. |
| Arch, Debian and Fedora integration | PKGBUILD, complete Debian metadata, RPM spec, desktop/AppStream/polkit metadata | Release URLs and checksums are finalized by release automation. |
| Portable x86_64 desktop | AppImage built against glibc 2.28 with FUSE extraction fallback | Plug and play: inspection, checksums, writing, formatting, and Windows media work with nothing installed beyond the host's udisks2. |

## Recognized but blocked

| Capability | Why it is blocked |
|---|---|
| BIOS boot of Linux ISOs that use another Syslinux 5+ or GRUB version | Upstream downloads the matching `ldlinux.sys` or `core.img` from rufus.ie; Rufust does not download, so Start names the version and asks for UEFI (non CSM). Syslinux on NTFS, GRUB4DOS, ReactOS, and KolibriOS loaders are not installed yet. |
| Windows media on FAT32 with a file over 4 GB that cannot be split | Only a lone `sources/install.wim` is split, as upstream does. A solid-compressed (ESD/LZMS) WIM, a pipable or already-split WIM, an `install.esd`, or any other file over 4 GB keeps FAT32 blocked; Start names the file and the reason and asks for NTFS. |
| Windows media through the native helper alone | Windows media is built through udisks2 only. The old-BIOS fixes belong to bootable media, so the native helper accepts them for FreeDOS and refuses them for disk-image writes and plain formats. |
| Windows To Go | A WIM/ESD cannot be raw-copied. A real implementation needs partition, wimlib apply, BCD and offline-registry work. |
| Parent-dependent, 4Kn, journal-replay, or CHS-mismatched VHD/VHDX | The conversion path refuses these instead of repairing the source or copying container bytes. See [virtual disk work](VIRTUAL_DISKS.md). |
| FFU apply/capture | No maintained, independently verifiable Linux servicing provider has been selected. |
| ReFS creation | Linux has no safe production ReFS formatter. |
| MS-DOS | Proprietary Microsoft system files are never bundled or fetched. |
| Linux persistence | Partition layout and distro-specific `persistence.conf`/casper behavior need image fixtures and boot tests. |
| Syslinux, GRUB2, GRUB4DOS and ReactOS as boot selections (cheat mode) | They are installed for ISO images only; the stand-alone boot selections are not offered. |
| Secure Boot revocation checks | Verified payload, SBAT/SVN/DBX parsing and signed update data are not packaged. |
| Drive capture | Root must write through a user-opened file descriptor; arbitrary root-owned output paths are intentionally rejected. |

## Windows

Windows 10 and 11 (x64) run the same interface, planner, protocol, and
Windows-media code; the platform layer is described in
[Windows](WINDOWS.md). Unless the table says otherwise, a capability above is
available on Windows with the same checks, and every Linux block below still
applies.

**Boot compatibility depends on the image.** In [1.3.1 testing](WINDOWS.md#usb-and-boot-tests-for-131),
Alpine Linux 3.25.1 virt x86_64 in UEFI ISO mode reached login on FAT32.
On NTFS, UEFI:NTFS started GRUB, but GRUB reported an unknown file system
on the data partition. A successful file verification alone cannot establish
that the image's bootloader can read the selected file system.

| Capability | Windows implementation | Notes |
|---|---|---|
| Removable-device discovery | Disk interface enumeration and storage IOCTLs, without elevation | The disk holding Windows, the system partition, page files, mounted volumes, and spanned volumes are marked; virtual disks are never listed. Hot-plug polling of disks and volumes. |
| Authorized destructive operations | An elevated copy of `rufust.exe`, approved through UAC per operation and driven over private named pipes | The window never runs as administrator. Pipe clients must be the started worker. Target identity (interface path, disk number, size, sector size, serial, model) is resolved again before writing. |
| Exclusive access | Every target volume is locked and dismounted before raw I/O | A volume in use is retried, then force-dismounted; a volume that still cannot be locked stops the operation. |
| MBR/GPT/super-floppy formatting | `IOCTL_DISK_CREATE_DISK` / `SET_DRIVE_LAYOUT_EX` | Super floppy needs removable media, where Windows mounts a whole-disk volume. |
| FAT, FAT32, exFAT, NTFS, UDF | Windows' `fmifs.dll` `FormatEx`; FAT32 over 32 GB by a built-in formatter after upstream's `FormatLargeFAT32` | ext2/3/4 and ReFS are not offered on Windows. |
| Compressed raw images | In-process gzip, bzip2, xz, lzma, zstd, and single-file zip decoders | Capacity-bounded; decoding errors and size mismatches are fatal. Zstandard reads all frames and checks embedded checksums. XZ and LZMA decoding have a 256 MiB budget. ZIP requires one unencrypted regular file (stored or deflated) with matching size and CRC. |
| VHD/VHDX writing | Attached read-only through `virtdisk.dll` | Standalone images with 512-byte sectors; differencing disks are refused. The preview reads the capacity without elevation. |
| FreeDOS boot media | Same layout, files, and read-back | Windows formats FAT16/FAT32 (`FormatEx`, or the built-in large FAT32 formatter); the boot record and files go through the locked, dismounted volume, and the keyboard and code page come from Windows' keyboard layout and OEM code page as upstream reads them. |
| Runtime UEFI media validation | Same files, written through the mounted volume | As above. Files are created at their final length with `SetEndOfFile` (Windows' own `File::set_len`), as upstream does, including the CA 2023 files, which upstream's own comment worries CopyFile may fragment. |
| Windows installer media | Same layout, boot records, and FAT32 `install.wim` split | The MBR UEFI:NTFS partition becomes type 0xEF once its files are in. Copied files and split parts are read back after a dismount. |
| Old-BIOS fixes and the Rufus MBR | Same options as on Linux, for Windows installer media and FreeDOS; the layout goes to `IOCTL_DISK_SET_DRIVE_LAYOUT_EX` | Windows lays out the partitions (including the 0xEA partition) and works out the CHS values itself, as for upstream. Sectors per track come from the driver's `DISK_GEOMETRY_EX` (63 when it reports none). NTFS refuses a partition that does not start on a multiple of its clusters (`FCC_ALIGNMENT_VIOLATION`), which upstream avoids the same way, by aligning to the file system's default cluster size, and a failed format's error now carries the provider's own message. |
| Bad-block test (passes as above), verification, cancellation | Built into the engine | Cancellation is a `cancel` line on the control pipe or the window closing it. |
| Extended label and icon files | Written through the new volume's path before its drive letter returns | As above; Windows media adds them before verification, so they are read back with the copied files. |
| Light and dark presentation | Same Slint workbench | System, Light and Dark choices, with Windows high contrast and reduced motion preferences. Settings live in `%APPDATA%\Rufust\settings.conf`. |
| Drag-and-drop, log Save, remembered settings, key chords | Same code; winit's OLE drop target; the common Save dialog | As in the Linux table. Drops work because the window never runs elevated (an elevated window would not receive drops from a normal Explorer). `rufust.log` sits beside `settings.conf`, so a portable copy keeps its log with its settings. Log files are saved with Windows line endings. |
| Installer | `rufust-<version>-windows-x86_64-setup.exe` (Inno Setup) | Per-machine install into Program Files with a Start menu entry and uninstaller; not code-signed yet. |
| Portable desktop | `rufust-<version>-windows-x86_64.exe` | The executable itself, nothing to extract, with an `asInvoker` manifest; not code-signed yet. |

Blocked only on Windows: ext2/3/4 creation (no Windows formatter) and ReFS
creation (only Pro for Workstations, Enterprise, and Server editions allow it,
through VDS).

## Changes in 1.3.2

No capability changed. Starting a write or format no longer crashes the window
right after the confirmation, and keyboard focus moves from Cancel to Close
when an operation ends.

## Changes in 1.3.1

- Windows writes every frame of a Zstandard image. Both platforms decode
  LZMA, limit XZ and LZMA decoder memory, and check the size and CRC of the
  single file in a ZIP archive.
- Linux refuses active swap and holds the target exclusively throughout DD
  writes. Windows checks the disk again before format retries and attempts
  a flush even if an image write is interrupted.
- File-copy planning accounts for allocation units and filesystem overhead.
  UEFI validation updates existing lists to cover split Windows installer files.
- Confirmation shows the mode, boot code and partition count when available.
  Unplugging the selected drive requires a new choice. Checksums are cancellable,
  and dialogs and lists support keyboard navigation on shorter displays.

## Changes in 1.3.0

New boot media: FreeDOS drives in upstream's layout, and Windows ISOs on FAT32
with an `install.wim` over 4 GB split into `.swm` parts. New options from
Rufus 4.16: the Windows CA 2023 signed bootloaders, "Add fixes for old BIOSes"
with the Rufus MBR as the default (Alt+A for the Windows 7 MBR), one, two, or
four bad-block passes, and extended label and icon files; see the table above
for each. Dialogs no longer crash while an accessibility tool is running
(Slint 1.15.1). On Windows, a format that fails because the new volume is
briefly in use is retried, as upstream retries it.

Desktop conveniences from upstream Rufus: drop an image on the window to select
it; save the log from the Log window and, with Ctrl+P, keep each session's log
in `rufust.log` beside the settings; the Advanced section, expert mode, the
persistent log and a manually chosen theme are remembered; and the Rufus key
chords that match a Rufust feature (Ctrl+L, Ctrl+P, Alt+F, Ctrl+Alt+E,
Ctrl+Alt+D) work. No disk operation changed. Nothing is written to the log
file unless the user saves it or turns the persistent log on.

Non-hybrid Linux (and other) ISOs are written file by file, as upstream's
ISO Image mode: the image's UEFI loaders (or those inside its `efi.img` or
El Torito UEFI image), and for BIOS on MBR, Syslinux 4.07 or 6.04-pre1 or
GRUB 2.16 when the image uses a compatible version. Boot configurations that
name the ISO label are pointed at the USB label. Images that need another
Syslinux 5+ or GRUB version are refused for BIOS with that reason and can be
written for UEFI; Rufust does not download boot files. ISOHybrid images now
ask on Start whether to write in ISO Image mode (recommended) or DD Image
mode, unless upstream treats them as DD only. The old-BIOS fixes and the extended label apply to them too. Persistence stays blocked.

Rufus 4.5's "Enable runtime UEFI media validation" is an Expert option for ISO
file-copy media, Windows and Linux. It writes `md5sum.txt` and the uefi-md5sum
bootloaders so the media checks its own files at boot, then starts the
original loader, and, as Rufus 4.16 fixed, the list covers the final bytes and
names of the files the Windows customization and the CA 2023 option replace.
Rufus 4.16's AMI NTFS workaround comes with it: every file is created at its
final length so NTFS stores it in one run. The choice persists in
`settings.conf` as `uefi_media_validation`, and an option that does not apply to
the selected image keeps its stored value while showing unchecked.

## Changes in 1.2.2

Windows hardening. Both executables load DLLs from System32 only and link the
C runtime statically, so a planted DLL beside `rufust.exe` is not loaded and
no Visual C++ redistributable is needed. The elevated worker writes through
the disk's device interface path and rechecks its number, size, sector size,
and serial before locking its volumes, before every raw write, and before
each volume step, so a different disk that takes the same number is refused.
The disk holding `rufust.exe` is never listed or written, and the worker
refuses to write when it cannot tell which disk that is.

A `settings.conf` beside `rufust.exe` makes that copy portable. The Windows
User Experience local account name may contain dots again, as in Rufus 4.16;
a name made only of dots drops the option.

## Changes in 1.2.1

The warning under the device picker appears only for unusual targets and
names the reason: an internal disk, an external hard disk or SSD, or a drive
Rufust refuses (system, boot, swap or page file, RAID/LVM/multi-disk member,
read-only, or no usable identity). Mounted volumes no longer trigger it, so an
ordinary USB flash drive with a drive letter or desktop automount shows no
warning; the engine still unmounts or dismounts them before writing.

## Changes in 1.2.0

Rufust now runs on Windows 10 and 11 (x64), alongside the Linux build, with
the capabilities in the [Windows](#windows) table. The window stays
unprivileged and each operation runs in an elevated copy of itself after one
UAC approval. Elevated tests on throwaway VHDX disks format with every
provider and scheme, write raw, gzip, and VHDX images with read-back
verification, build Windows installer media, run large FAT32, and cancel
through the worker pipes. Releases include a Windows installer
(`rufust-<version>-windows-x86_64-setup.exe`) and a portable executable
(`rufust-<version>-windows-x86_64.exe`). Linux behavior is unchanged.

## Changes in 1.1.0

Rufus Linux is renamed **Rufust**: the application, binaries (`rufust`,
`rufust-helper`), crates, desktop ID `io.github.nitrodiesel.rufust`, polkit
policy, packages, and repository. The Debian, Fedora, and Arch packages replace
an installed `rufus-linux`, AppStream lists the old ID under `<replaces>`, and
preferences saved under `~/.config/rufus-linux` are read when no Rufust
settings exist yet. The default volume label is now `RUFUST`. No feature
changed.

## Changes in 1.0.1

The Status card's size menu adds binary KiB, MiB and GiB. KB, MB and GB are
now decimal (1000-based), so a fixed unit always means what its name says.
Auto still scales in binary steps and now labels them KiB, MiB and GiB.

## Changes in 1.0.0

Start now shows upstream's **Windows User Experience** dialog for Windows 10
and 11 installer ISOs, with the options upstream offers for the image's build
(read from the `install.wim`/`install.esd` index) and its tooltips in a
details area. The choices become an answer file on the media and are listed in
the destructive confirmation. Silent install asks for the edition and the three
acknowledgements, and appends ` (SILENT)` to the label. Choices other than
silent install and S-Mode persist. Regional options come from the session
locale, the configured XKB layout, and the time zone, mapped to Windows names
through Unicode CLDR data. Media made from a Windows 11 build 26300 ISO with
the bypass and silent install booted in QEMU (UEFI, no TPM, 2.5 GB of RAM) and
went straight to "Installing Windows 11" without a prompt.

## Changes in 0.1.8

Progress readouts name their units. Byte stages show transferred and total
size, transfer rate, and time left, such as
`380.2 MB / 8.42 GB · 40.0 MB/s · 3:26 left`; other stages read "Step 3 of 7".
The Size (Auto, Bytes, KB, MB, GB) and Speed (KB/s, Kbps, MB/s, Mbps, GB/s,
Gbps) choices in the Status header persist in
`$XDG_CONFIG_HOME/rufust/settings.conf`. Byte multiples are binary, like
the device list; bit rates are decimal, as network speeds are quoted.

## Changes in 0.1.7

The partition scheme list follows upstream Rufus: **Super Floppy Disk** (the
filesystem on the whole device, no partition table) is offered only when Boot
selection is "Non bootable", under upstream's name. Leaving "Non bootable"
with it selected returns to GPT, the startup default.

## Changes in 0.1.6

Writing and formatting run through the system udisks2 daemon as the desktop
user, so the AppImage works with nothing else installed; native packages fall
back to their helper only where udisks2 is not running. Windows installer ISOs
(found by their contents, not their names) are written in upstream Rufus's
layout: NTFS by default, with the signed UEFI:NTFS partition for UEFI, or
FAT32 when no file exceeds 4 GB, plus Windows 7 MBR and NTFS/FAT32 boot
records for MBR "BIOS or UEFI" targets. Choosing a scheme sets the matching
target system. Loop-device tests run the real daemon for GPT/MBR with NTFS,
exFAT and FAT32, and OVMF and SeaBIOS boot the results through UEFI:NTFS and
the BIOS boot records. Release titles are now `v<version>`.

## Changes in 0.1.5

Selecting an ISO proposes its volume name as the USB label, as upstream Rufus
does: the UDF logical volume identifier (Windows media) or else the ISO 9660
volume identifier. A label the user typed is kept. Labels are converted to
what the chosen file system accepts, following upstream `ToValidLabel`; FAT
labels keep 11 uppercase characters, so a Windows 11 label is stored as
`CCCOMA_X64F` on FAT32. The form shows the stored label when it differs. Typed
labels are now synchronized immediately instead of only at Start.

## Changes in 0.1.4

The desktop workbench adopts a T3 Code–style skin in a fixed-size,
non-maximizable window laid out like upstream Rufus. It fixes centered section
titles, device details, and image controls; clipped action labels; and cards
hidden under the scrollbar. No capability moved between available, blocked, and
planned.

## Changes in 0.1.3

VHD recognition checks footer signatures as well as the leading signature and
filename. Renaming a fixed VHD to `.img` no longer offers it as raw media.
Native packages install `qemu-nbd`, `nbdinfo`, and `nbdcopy`. With those tools
present, Start writes a converted standalone VHD/VHDX through the existing
bounded writer. Missing tools keep Start disabled with an install remedy.
AppImage writes still need the matching native helper; the AppImage does not
bundle those providers. This does not prove every guest will boot.

## Planned secondary workflows

- Optical disc or mounted media to ISO through read-only providers.
- Signed in-app download catalog with explicit image selection.
- Package-manager-aware update policy.
- Full gettext/Fluent catalogs and RTL layouts.
- CLI preselection, and remembering the settings of features Rufust does not have yet (Rufus MBR, VDS, file indexing, and the like) as those features arrive.
- VHD/VHDX capture after safe file-descriptor passing is available.

## Expert controls

USB hard drives and fixed/internal disks remain separated from ordinary removable devices and require an explicit session opt-in. The opt-in is never saved: it is off at every start. Alt+F (upstream's chord) toggles the USB hard drive listing like its checkbox; fixed/internal disks have no chord. Enabling visibility never bypasses root/boot/home, swap, holder, identity, source-on-target, size, unmount, lock, or flush checks.

Controls that weaken the safety boundary—ignoring size checks, shared writes, silent target selection, or arbitrary helper commands—are not accepted as feature-parity requirements.
