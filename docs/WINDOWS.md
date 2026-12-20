# Windows

Rufust runs natively on Windows 10 and 11 (x64) with the same interface,
operation planner, helper protocol, Windows-media layout, and safety checks as
on Linux. Only the platform layer differs: device discovery, privilege, and
the disk engine. Read this before changing anything under a `windows` module.

## Privilege model

The window never runs as administrator, mirroring the unprivileged desktop on
Linux. Writing to `\\.\PhysicalDriveN` needs administrator rights, so each
operation runs in a separate elevated worker:

```text
rufust.exe (unelevated window)
  -> discover disks with zero-access IOCTL queries
  -> build and confirm the same immutable plan as on Linux
  -> create two single-instance, local-only named pipes
       \\.\pipe\rufust-<pid>-<nonce>-control   (window writes)
       \\.\pipe\rufust-<pid>-<nonce>-events    (window reads)
  -> ShellExecuteEx "runas": rufust.exe --elevated-worker <name>  (one UAC prompt)
  -> accept the pipe clients only if their process ID is that worker's
  -> send one NDJSON HelperRequest; render HelperEvents

rufust.exe --elevated-worker <name> (elevated, no window)
  -> validate the request (rufust_helper::serve_pipe -> execute)
  -> bind the source, revalidate the target, lock and dismount its volumes
  -> partition, format, write, copy, verify, flush
  -> stream events; a "cancel" line or a closed control pipe cancels
```

The worker is the desktop executable itself, so the portable download is one
file, like upstream Rufus, and the installer installs just that file. `rufust-helper.exe --execute-pipe <name>` serves the
same pipes and is what the automated tests launch. Declining UAC writes
nothing. Pipe names accept only letters, digits, and `-`.

## Device discovery and identity

`rufust-platform/src/windows.rs` enumerates `GUID_DEVINTERFACE_DISK` and
queries each disk with `IOCTL_STORAGE_GET_DEVICE_NUMBER`,
`IOCTL_STORAGE_QUERY_PROPERTY`, `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`, and
`IOCTL_DISK_IS_WRITABLE`, opening it with no access rights so no elevation is
needed. In `DeviceIdentity`:

| Field | Windows meaning |
|---|---|
| `node` | `\\.\PhysicalDriveN` (a display name, not identity) |
| `sysfs_path` | the device interface path, which embeds the PnP instance ID |
| `major` / `minor` | `0` / the disk number |
| `transport` | from `STORAGE_BUS_TYPE`; file-backed and virtual disks are `loop` |

The volume table (`FindFirstVolume`, `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS`)
marks the disk holding the Windows directory (`ContainsRoot`), the system
partition named in `HKLM\SYSTEM\Setup` (`ContainsBoot`), a page or swap file
(`ContainsSwap`), mounted volumes (`MountedChildren`), and volumes spanning
several disks (`ActiveVolumeMember`). The disk that holds `rufust.exe` is
omitted, so a portable copy cannot erase the stick it was started from.
Virtual disks (attached VHDs) are never listed, like Linux loop devices.
Hot-plug polls disk interfaces and volume names twice a second.

## Disk engine

`rufust-helper/src/windows/` mirrors the udisks2 engine step for step:

- **Revalidation.** The worker rediscovers the disk and compares the
  interface path, disk number, size, sector size, serial, and model, then
  refuses read-only media, every blocking risk above, and the disk that holds
  `rufust.exe`. The source must not live on a volume of the target. The write
  handle is the device interface path from that check, not
  `\\.\PhysicalDriveN`. Number, size, sector size, and serial are read from
  that handle again before the volumes are locked (after listing them), before
  every raw write, on every poll for a new volume, and before each volume
  step: formatting, the UEFI:NTFS files, the file copy, and the boot record.
  The worker refuses to write if it cannot trace `rufust.exe` to a disk.
- **Exclusive access.** Every volume on the target is locked
  (`FSCTL_LOCK_VOLUME`, retried, then forced) and dismounted before raw I/O,
  and stays locked until the write is done. Boot records are written through
  the locked, still-mounted volume, as upstream does.
- **Partitioning.** `IOCTL_DISK_CREATE_DISK` and
  `IOCTL_DISK_SET_DRIVE_LAYOUT_EX` after zeroing the first and last MiB. New
  volumes are found by their extent on the target disk, never by drive letter;
  their letters are removed while formatting (so Explorer does not offer to
  format them) and one is assigned when the job finishes.
- **Old-BIOS fixes.** With "Add fixes for old BIOSes", the data partition
  starts two tracks in, rounded up to the cluster size the file system will
  have (`CEILING_ALIGN(bytes_per_track, ClusterSize) * 2`, where upstream's
  `ClusterSize` is the default the drive properties list, 4 KB for NTFS: NTFS
  refuses a partition that starts elsewhere with `FCC_ALIGNMENT_VIOLATION`, 0x25
  in `format.h`). A one-track type 0xEA partition (or UEFI:NTFS) ends the disk.
  Both are aligned to the track length that `DISK_GEOMETRY_EX` reports (`rufust_boot::bios::old_bios_layout`, ported from upstream's
  `CreatePartition`). `IOCTL_DISK_SET_DRIVE_LAYOUT_EX` takes those offsets as
  they are and fills in the CHS values.
- **MBR boot code.** Windows installer media for BIOS gets upstream's Rufus
  MBR by default, as Rufus 4.16 does (`use_rufus_mbr`), with the first
  partition's boot flag at 0x80; the Windows 7 MBR is used when the
  `disable_rufus_mbr` setting is on. The MBR is written through the disk
  handle, which is also what is flushed (a flush on a dismounted volume handle
  fails).
- **Failed jobs.** A job that ends in an error, a cancellation included, gives
  the new volumes the drive letters it took away, takes each volume's lock once
  so a half-finished format keeps no claim on it, and asks Windows to reread
  the disk's layout. Raw copies attempt to flush while still locked, including
  after cancellation or decoder failure. A busy or unready volume gets up to
  four format attempts five seconds apart, with cancellation and disk identity
  checked before each attempt. Other provider errors stop the format.
- **File systems.** FAT, FAT32, exFAT, NTFS, and UDF come from Windows' own
  provider (`fmifs.dll` `FormatEx`). FAT32 over 32 GB, which Windows refuses,
  uses a built-in formatter ported from upstream's `FormatLargeFAT32`
  (`rufust-helper/src/fat32.rs`). ext2/3/4 and ReFS are not offered.
- **Images.** Raw and ISOHybrid images are copied in whole sectors (the final
  sector is zero-padded). gzip, bzip2, xz, lzma, zstd, and single-file zip
  images are decoded in process. The worker reads the first decoded byte
  before starting a destructive bad-block test. Later corruption can still
  interrupt a write. XZ and LZMA have a 256 MiB decoder budget. Zstandard
  reads concatenated frames, skips metadata frames and checks available sizes
  and checksums. Stored and deflated ZIP entries require a valid CRC and
  expanded size. The confirmation uses occupied entries from
  `IOCTL_DISK_GET_DRIVE_LAYOUT_EX` and reports an unavailable count when
  the query fails. Standalone
  512-byte-sector VHD/VHDX images are attached read-only through
  `virtdisk.dll` and copied from their disk; differencing disks are refused.
- **Windows installer media.** The shared `windows_media.rs` layout, copy,
  customization (including the CA 2023 boot files read from `boot.wim`),
  boot-record, and FAT32 `install.wim` split code. On MBR,
  the UEFI:NTFS partition is created as FAT12 for its files and switched to
  type 0xEF afterwards.
- **FreeDOS media.** One active FAT16/FAT32 partition on MBR, formatted by
  Windows; the shared `rufust-boot` code writes the FreeDOS boot record and
  files through the locked, dismounted volume (so Windows rereads the file
  system afterwards), reads them back, and installs the Rufus MBR (the
  Windows 7 MBR when the Rufus MBR is disabled). With the old-BIOS fixes the
  partition starts two tracks in and is followed by the 0xEA partition. The
  keyboard and code page come from `GetKeyboardLayoutName`,
  `GetSystemDefaultLangID`, and `GetOEMCP`, as upstream reads them.
- **Linux ISO media (ISO file copy).** The same layout and copy code, from
  `linux_media.rs`. Syslinux and GRUB boot code go to the MBR and the gap
  before the partition through the disk handle, and Syslinux's boot record
  and patched `ldlinux.sys` through the locked, still-mounted volume, like
  the Windows boot records; BIOS loaders need 512-byte sectors. The old-BIOS layout and the extended label files are
  shared with Windows media; the MBR stays Syslinux's or GRUB's.
- **Files on the media.** Every file is created and given its final length
  (`File::set_len`, which is `SetEndOfFile`, upstream's
  `CreatePreallocatedFile`) before its data is written, so NTFS stores it in
  one run of clusters. The AMI UEFI NTFS driver returns wrong data for a file
  with several runs when a read ends on a run boundary
  (<https://github.com/pbatard/AmiNtfsBug>), which would make runtime UEFI
  media validation report good files as corrupt.
- **Runtime UEFI media validation.** The shared `uefi_validation.rs`, run
  after the copy and the customization (the CA 2023 files included), on the
  mounted data volume, for Windows and Linux ISO media alike: it moves
  `efi/boot/boot<arch>.efi` to `boot<arch>_original.efi`, writes the bundled
  uefi-md5sum loader in its place, and writes `md5sum.txt` from the MD5 sums
  taken while copying. The files go through the same read-back verification as
  the rest.
- **Verification.** Image writes are read back from the disk and hashed;
  copied files are read back after a dismount so the cache is not trusted.
- **Bad-block test.** The shared test of `engine.rs` over the locked disk's
  handle: one, two, or four passes with upstream's patterns, each written over
  the whole disk and read back, block numbers stamped in the first pass, and
  a stop at 256 bad blocks. A disk that passes has its first and last MiB
  zeroed before it is partitioned.
- **Extended label files.** When the request carries a label, `autorun.inf`
  (UTF-16LE) and `autorun.ico` are written through the new volume's path after
  the disk is rechecked, before its drive letter returns; Windows media adds
  them before the copied files are read back. An image's own `autorun.inf`
  stays.

The desktop's VHD/VHDX capacity preview uses `OpenVirtualDisk` with
get-info access, which needs no elevation.

## Desktop integration

- File chooser: the common Open dialog, owned by the workbench window. The
  Log window's Save uses the common Save dialog (it asks before replacing a
  file) and writes Windows line endings.
- Drag-and-drop: winit registers the window as an OLE drop target and reports
  `DroppedFile`. The window never runs elevated, so Explorer can drop onto it
  (UIPI would block a drop onto an elevated window).
- Start the workbench as a standard user. It refuses an elevated token,
  including accounts where every process starts as administrator. Only the
  worker needs elevation. The version command still works in either session.
- Choose System, Light or Dark in the theme menu. System follows Windows
  app mode. `RUFUST_THEME` overrides the saved choice at startup. The window
  observes high contrast and reduced motion and fits its height to the work
  area, from 400 to 720 logical pixels.
- Tab and Shift+Tab stay in dialogs. Escape returns focus to the opener.
  The Checksums dialog identifies the file, supports selection and Copy all,
  and shows digests of the original file. Hashing can be cancelled.
- Settings: `%APPDATA%\Rufust\settings.conf`, or a `settings.conf` that
  already sits beside `rufust.exe`, which makes that copy portable.
- Persistent log (Ctrl+P): `rufust.log` in the same folder as `settings.conf`,
  so a portable copy keeps its log beside its settings.
- Regional options for the Windows User Experience dialog: the system and user
  locales, display language, keyboard layout, and time zone key name, read
  from Windows as upstream does.
- `rufust.exe` embeds the original Rufus icon and an `asInvoker` manifest
  (per-monitor DPI aware, common controls 6). Release builds use the GUI
  subsystem; `--version` still prints when output is redirected.
- Both executables link the C runtime statically (`.cargo/config.toml`), so
  they need no Visual C++ redistributable, and load DLLs from System32 only
  (`/DEPENDENTLOADFLAG:0x800` in `build.rs` plus `SetDefaultDllDirectories`
  at startup). The release workflow checks both with `dumpbin`.

## Building

Install Rust with rustup and the MSVC toolchain (Visual Studio Build Tools
with the "Desktop development with C++" workload, which includes the Windows
SDK resource compiler). No other system libraries are needed.

```powershell
cargo build --release -p rufust
target\release\rufust.exe
```

`cargo test --workspace` and `cargo clippy --workspace --all-targets -- -D
warnings` run unelevated. So does the accessibility regression test for
[#40](https://github.com/NitroDiesel/rufust/issues/40), which needs a desktop
session and refuses an elevated shell. It starts no media writes.

```powershell
powershell -ExecutionPolicy Bypass -File scripts\windows\accessibility-tests.ps1 target\release\rufust.exe
```

It acts as a UI Automation client, as Narrator does, so AccessKit builds its
tree. It reads every node, then opens and closes About and Log and toggles the
Advanced panel and the theme, checking that each dialog appears, takes focus,
and goes away while the app keeps running. These dialogs take focus the same
way the Start confirmation and Windows User Experience dialogs do. Slint
1.9.2 aborted at the first one with "Focused id ... is not in the node list".
The script sends no keystrokes and keeps its settings in a temporary
`%APPDATA%`. CI cannot run it: GitHub's Windows runners have no OpenGL
driver for the window, so run it on a desktop before a release.

The end-to-end tests need an elevated PowerShell;
they create and attach throwaway VHDX disks and refuse every disk that is not
file-backed virtual storage:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\windows\vhd-tests.ps1
```

They format with every provider and scheme, write raw, gzip, and VHDX images
with read-back verification, build Windows installer media (MBR BIOS+UEFI with
UEFI:NTFS, GPT UEFI, FAT32, and FAT32 with a synthetic `install.wim` split
into `.swm` parts under a lowered size limit) from a synthetic ISO, build media
with runtime UEFI media validation (checking `md5sum.txt` against every file on
the volume, and on NTFS that each file is in at most one run of clusters), build FreeDOS
media on FAT16 and FAT32 and read it back through Windows' FAT driver, run large
FAT32 on a sparse 40 GiB disk, and drive the window's pipe launcher through a format and a
cancellation. CI runs them on every push.

`scripts\windows\usb-tests.ps1 -DiskNumber N -Serial S` runs destructive
tests on one disposable USB flash drive. **It erases the drive.** The engine
tests check the serial (`RUFUST_TEST_USB_SERIAL`) for physical targets.
The script's final cleanup uses the original disk number alone. Keep the
device connected and avoid concurrent disk changes. If the drive disconnects,
stop the script before cleanup and identify the device again.

An earlier run passed on 2026-11-14 on a 16 GB Kingston
DataTraveler 101 G2 (USB 2.0 flash drive) under Windows 11: every file system
provider, raw, gzip, and VHDX image writes with read-back, Windows installer
media in all three layouts, and a format and a cancelled bad-block test
through the worker pipes. The drive is under 32 GB, so large FAT32 did not
run on it.

### USB and boot tests for 1.3.1

On 2026-12-20 we tested the Windows engine from the `v1.3.1` source tag
on a **16 GB Kingston DT 101 G2**. We ran individual tests with a temporary
test harness that checked the USB identity before each stage. The engine
code was unchanged. This exercise did not cover the installer or UAC prompt.

**What read-back covers.** Image verification reads the written data back
and checks it against the expected content. We skipped the full two-pass
surface test. That test writes and reads the entire drive twice, about
64 GB of I/O on this stick, and can take hours on USB 2.0. These results
do not certify every sector or measure drive endurance.

| Physical USB test | Result |
| --- | --- |
| NTFS, FAT32, exFAT and UDF | Each formatted volume passed a file write and read. |
| Extended labels and icons | The first run stopped with Windows error 21 during dismount. The same test passed on retry. The cause remains unresolved. |
| Raw, gzip, multi-frame Zstandard and VHDX | The engine completed read-back verification. |
| Alpine Linux 3.25.1 | Both DD mode and ISO file copy to GPT/FAT32 with runtime validation passed read-back. |
| FreeDOS | FAT32 system files, boot records, old BIOS compatibility and MBR options passed. FAT16 was omitted on the 16 GB stick. |
| Synthetic installer images | Linux file copy, Windows layouts, a split WIM using a reduced test threshold and CA 2023 file replacement passed. These fixtures check file contents and layout, not Windows Setup startup. |
| Windows worker | Cancellation during a bad-block test reached the worker. A subsequent NTFS format through the worker pipes passed. |

**Firmware tests.** QEMU 11.2 presented Windows-built disk images as USB
storage, with networking and Secure Boot disabled. These are emulated
boots. No physical PC was rebooted.

For the Kingston boot check, we captured both GPT headers, the FAT32
metadata and the data through the last allocated cluster in a sparse disk
image. QEMU booted this copy with runtime validation enabled. GRUB warned
that it could not find the original ISO label, then reached the boot menu
and started Alpine. The remaining boot checks used separate virtual disks.

| Image | Firmware and layout | Result |
| --- | --- | --- |
| FreeDOS | SeaBIOS, MBR, FAT16 and FAT32 on separate 1 GiB images | Both reached the FreeCOM prompt. |
| Alpine Linux 3.25.1 virt x86_64 in ISO mode | OVMF, GPT, FAT32 | Reached login with and without runtime validation. The validator processed 114 files with zero failures. |
| Same Alpine ISO | OVMF, GPT, NTFS with UEFI:NTFS | UEFI:NTFS started GRUB 2.16. GRUB reported `unknown filesystem` for `(hd0,gpt1)` and stopped at its prompt. Use FAT32 for this image. |

The Alpine image was `alpine-virt-3.25.1-x86_64.iso` with SHA-256
`898a1dbca84095f8d154feb34c190d2e7d0c158057bf4013b41b666212d57352`.

## Packaging

The release workflow builds two downloads:

- `rufust-<version>-windows-x86_64.exe`: the portable executable itself,
  nothing installed, like upstream Rufus.
- `rufust-<version>-windows-x86_64-setup.exe`: an Inno Setup installer
  (`packaging/windows/rufust.iss`). It installs `rufust.exe`, `README.txt`
  (from `packaging/windows/`), `LICENSE.txt`, and `THIRD_PARTY.md` per machine into Program Files
  with a Start menu entry, an optional desktop icon, and an uninstaller.
  Because only administrators can write to Program Files, a standard user
  cannot replace the executable that the elevated worker runs. Setup itself
  is elevated, so its "Launch Rufust" option starts the app as the original
  user (`runasoriginaluser`); the window never runs elevated. Uninstalling
  keeps `%APPDATA%\Rufust\settings.conf`.

The job checks the PE machine and the `asInvoker` manifest, installs and
uninstalls the installer silently, and adds both files to `SHA256SUMS` and the
build provenance. Neither the executable nor the installer is
Authenticode-signed yet, so SmartScreen may warn on first launch.

## Open gates

- The rest of the physical-media smoke test: a USB SSD or hard disk, a drive
  over 32 GB (large FAT32), a full multi-pass bad-block run on a physical
  drive, and unplugging during a write. The flash-drive run above covers
  format, image write, Windows media, verification, and cancellation.
- Explorer showing the extended label and icon from `autorun.inf` on a
  physical USB drive (the VHD tests check the files, not the shell).
- Windows Setup boots from Windows-built media, Secure Boot, and physical
  firmware tests. Check the Alpine NTFS limitation before assuming other
  distributions support NTFS in ISO mode.
- Authenticode signing of release executables and the installer.
- ext2/3/4 and ReFS creation, drive capture, and the other features blocked
  on Linux remain blocked here.
