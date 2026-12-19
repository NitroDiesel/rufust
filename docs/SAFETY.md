# Safety and privilege model

The safety boundary is more important than feature parity. The desktop process must be usable without root or administrator privileges and must never gain ambient raw-disk access. The sections below describe Linux; [Windows](#windows) keeps the same boundary with UAC.

## Process boundary

Rufust has two execution paths for the same versioned request. It
prefers the first.

```text
Slint desktop application (user)
  -> inspect Linux sysfs, mountinfo, and swap state
  -> build an immutable operation plan
  -> show target-specific confirmation
  -> udisks2 path: execute in a worker thread as the user
       -> revalidate the target, match it to the udisks2 object by
          major:minor, size, and serial
       -> udisks2 (root, system service, its own polkit policy) unmounts,
          partitions, runs mkfs, mounts as the user, and hands out raw
          descriptors after authorization
  -> helper path (no udisks2): request one polkit authorization and
     send the request to a narrow helper over standard I/O

Privileged helper (root, no UI)
  -> independently resolve and revalidate the target
  -> refuse active swap, unmount target filesystems and lock the device
  -> execute only allowlisted operations
  -> stream structured progress/errors
  -> flush, reread, close, and exit
```

The helper does not accept arbitrary commands, shell fragments, output paths, environment-controlled tool names, or relative paths. It receives a versioned operation enum, an absolute regular source path, target stable identity, expected major/minor, size, model, serial, and an explicit byte limit. It rejects source symlinks and rechecks source metadata after authorization. Device capture stays disabled until the desktop can pass a user-opened output file descriptor.

## Target eligibility

A candidate is rejected if it backs or contains any of:

- `/`, `/usr`, `/boot`, `/boot/efi`, or the running application's executable;
- the selected image file;
- active swap, LVM physical volumes in active use, mounted RAID members, or active device-mapper parents/children;
- a loop device whose backing file is on the target;
- a read-only, missing, zero-size, or unexpectedly changed device.

USB HDDs/SSDs and large memory cards are hidden by default. Enabling them is session-visible and does not bypass the checks above.

Do not trust `/dev/sdX` names. Capture a stable `/dev/disk/by-id` path where available, kernel major/minor, size, logical/physical sector sizes, model, serial, transport, and device graph. Resolve all of them again after authorization and immediately before the first write. Any mismatch cancels the operation.

## Destructive confirmation

The final confirmation names the device, model, serial (or a clearly marked unavailable value), capacity, and the number of existing partitions when available. An unknown count is shown as unavailable. It uses the exact action name—“Write image,” “Format device,” “Erase device”—and states that all data will be destroyed.

Additional confirmations are required for:

- a fixed disk or non-USB removable disk;
- multiple existing partitions;
- a bad-block/fake-capacity test (the confirmation names its passes);
- full zeroing or fast zeroing;
- a Windows installer configured to erase a destination silently.

The silent installer retains three separate acknowledgements: other destination disks will be disconnected, the media will not be left in an unintended computer, and the user accepts responsibility for resulting data loss.

## Write sequence invariants

1. Open the source read-only and reject symlinks unless the user selected the resolved regular file.
2. Verify the source is not on the target device graph.
3. Refuse active swap partitions and swap files on the target. Leave swap
   enabled. Unmount target filesystems and recheck the device graph before
   opening the target. Linux DD writes keep a kernel-exclusive device claim
   through verification. The fallback formatter uses an advisory lock because
   the filesystem tools must be able to open child partitions.
4. Refuse if any consumer remains. Never silently fall back from exclusive to shared write access.
5. Check source size, decompressed upper bound, target size, partition arithmetic, sector alignment, filesystem limits, and integer overflow.
6. Write within an explicit byte range. Short reads/writes are errors.
7. On cancellation, stop at a safe boundary, flush, and explain that the device may be unusable.
8. `fsync` written descriptors, request the kernel block flush, reread the partition table, then close.
9. Report success only after flushing has completed. Verification failures are failures, not warnings.

A read-back compares the device with the bytes emitted by the decoder.
The decoder must independently reach a clean end of input. For ZIP, both
engines require one regular file, a matching expanded length and CRC, and
a size within the target capacity. Linux keeps bsdtar unprivileged. Windows
consumes every Zstandard frame and checks any frame checksums. Both platforms
limit XZ and LZMA decoder memory to 256 MiB. These checks
detect corruption. Verify a publisher's trusted digest separately for image
authenticity.

Image contents are untrusted input. The ISO and WIM readers in
`rufust-image` bound every count, length, offset, and decompressed size
against the data before allocating or reading, decompress only into buffers
of the recorded size, and check each WIM resource against its recorded
SHA-1. Names taken from an image are refused unless they are plain file
names. Everything an option needs from `sources/boot.wim` is read before
the target is touched.

## Downloads and trust

- Require HTTPS with normal certificate and hostname validation.
- Accept release data, DBX data, helper payloads, and boot assets only after detached signature and digest verification.
- Pin the signing identity/public key in reviewed source; key rotation requires a signed transition.
- Fail closed on a missing, malformed, unknown, expired, or invalid signature.
- Preserve UEFI revoked-bootloader warnings and distinguish “not revoked,” “revoked,” and “could not determine.”
- Never use MD5 or SHA-1 as a trust decision; those hashes exist only for user comparison with legacy published values.
  Runtime UEFI media validation follows the same rule: its `md5sum.txt` detects
  corruption of the media, not tampering, and the written files are still
  verified with SHA-256 read-back. The option puts bundled third-party
  bootloaders (uefi-md5sum, from upstream Rufus, digests pinned by a test) in
  front of the image's own UEFI loaders only when the user turns it on. It adds
  no privileged surface: the files are written through the same mounted volume
  as every other file of the image.

## Logging and privacy

Logs include the operation plan, stable device identity, tools/versions, stage transitions, byte counts, warnings, and error causes. They exclude authorization tokens, user passwords, full network credentials, and unrelated device contents. Persistent logging is opt-in.

The desktop writes its log to disk in exactly two cases, both chosen by the user: the Log window's Save button, which writes the log shown to a file picked in the native save dialog, and the persistent log (Ctrl+P, off by default), which appends each session's log to `rufust.log` beside `settings.conf` when the window closes, rotating at 1 MiB. Upstream Rufus rewrites `rufus.log` on every exit; Rufust deliberately does not. Both write from the unprivileged desktop process as the desktop user. The log is the Log window's text, so it also holds what the user chose (the image path, the local account name for the Windows User Experience dialog, device identity) but never a password, token, or device contents, because none is ever logged. Settings persistence never stores a choice that gates a safety confirmation: the silent install, quick format, the verification and bad-block checks, and the USB-hard-disk and fixed-disk listing always start from their defaults. Dropping an image on the window runs the same inspection as Select and is ignored during an operation or any dialog.

## udisks2 path

No code of ours runs as root. The desktop never opens a block device node
itself; raw descriptors come only from `Block.OpenDevice`, opened `O_EXCL`
and checked against the selected major:minor before use, and each such
operation is authorized by the system's `org.freedesktop.udisks2.open-device`
policy (administrator authentication, kept briefly). Partitioning, mkfs, and
mounting a removable drive follow the system's udisks2 policy, which allows
them on an active local session without a password; the in-app destructive
confirmation is the guard there, exactly as for desktop disk utilities.
The same revalidation, source-on-target, size, and identity checks as the
helper run immediately before the first destructive call. Mounts made for
file copies are always released through udisks2, including on failure. The
extended label files are written through the same kind of mount, as the user.

The pkexec helper has one mount of its own, for the extended label files of
a plain format: after it formats the partition, it mounts that partition
at a fresh `0700` directory under `/run` with `nosuid,nodev,noexec`, using the
fixed-path `mount` and `umount` with a cleared environment (`mount` gets a
fixed `PATH` like the formatters), writes `autorun.inf` and `autorun.ico`
(fixed content plus a label the protocol bounds and rejects control
characters in, so it cannot add INF keys), and unmounts and removes the
directory again before the request ends. A volume that will not
mount or take the files is only logged; one that will not unmount is an error.
The request carries the bad-block choice as a closed enum. Native DD writes
use the built-in test on the exclusively opened disk. The fallback formatter
uses `badblocks` with fixed arguments and a numeric pattern.

FreeDOS media adds no privileged surface: the request carries only a
keyboard code and code page, checked against the bundled FreeDOS tables, and
every engine writes the boot record and files with its existing raw access
to the target (`OpenDevice` on udisks2, the locked whole-disk descriptor in
the native helper, the locked and dismounted volume on Windows). Nothing is
mounted by root and no file path crosses the boundary.

The old-BIOS fixes add no new privileged surface. Because udisks2 aligns the
partitions it creates, the engine instead writes the MBR partition table (four
typed entries computed in `rufust-boot`, never taken from the request) to
sector 0 of the selected disk through the same `OpenDevice` descriptor that
the BIOS boot code uses, after the same identity checks, and then requires the
kernel to report every partition at exactly the planned offset and size before
anything is formatted. The native helper, which makes FreeDOS media only,
writes the same table (after an empty `parted mklabel`) to the target it
already holds open and locked, then rereads it. Windows hands the same layout
to the disk IOCTLs. The Rufus MBR is the same 440 bytes of boot code in every
request (a bundled asset pinned by digest) with the first partition's boot flag
set to 0x80; the request carries only the typed flag that disables it.

## Polkit policy

The packaged policy in `packaging/polkit/` authorizes a single helper entry point. Authorization is expected for each destructive operation (`auth_admin`), is never granted to inactive sessions, and is not replaced by permissive udev rules such as `MODE="0666"`.

The AppImage never supplies an executable that polkit authorizes. Portable
user-owned bytes stay unprivileged and reach the disk only through udisks2, a
root-owned system service. Where udisks2 is unavailable, destructive actions
require the root-owned `/usr/libexec/rufust-helper` and exact-path policy
installed by a native package; the desktop checks file ownership, write
permissions, policy content, and the effective registered action before
launching `pkexec`.

## Windows

The same boundary holds on Windows, with UAC in place of polkit:

```text
rufust.exe (user, unelevated)
  -> discover disks with zero-access IOCTL queries
  -> build the plan and show the target-specific confirmation
  -> create two single-instance, local-only pipes with random names
  -> start rufust.exe --elevated-worker <name> with "runas" (UAC prompt)
  -> accept only clients whose process ID is that worker's
  -> send one request; render events; "cancel" or closing cancels

Elevated worker (administrator, no window)
  -> validate the typed request; refuse anything but \\.\PhysicalDriveN
  -> open the source refusing links, deny other writers, recheck its size
  -> refuse a source on the target; rediscover and compare the interface
     path, disk number, size, sector size, serial, and model
  -> refuse read-only targets, disks holding Windows, the system
     partition, a page file, part of a spanned volume, or the disk that
     holds rufust.exe
  -> open that interface path, not \\.\PhysicalDriveN, and recheck the
     number, size, sector size, and serial on the open handle
  -> list that disk's volumes, recheck the handle, then lock and dismount them
  -> recheck the handle before every raw write, before accepting a volume,
     and before each volume step (format, file copy, boot record)
  -> write, verify, flush, and exit
```

The window never runs elevated and never opens a disk; disk discovery opens
devices with no access rights. Each operation needs its own UAC approval, and
declining writes nothing. Virtual disks are never listed as targets. The
disk that holds `rufust.exe` is omitted from the list. If the worker
cannot trace `rufust.exe` to a disk (a network share counts as none), it
refuses to write. The worker
runs the bytes of the executable the user started, and both executables load
DLLs from System32 only (`SetDefaultDllDirectories` and
`/DEPENDENTLOADFLAG:0x800`; `fmifs.dll` is loaded with
`LOAD_LIBRARY_SEARCH_SYSTEM32`). The installer puts that executable in Program
Files, where only administrators can replace it, and starts the app after
setup as the original user, never elevated. Authenticode signing of releases
is an open gate. Compressed images are decoded in the elevated worker, so
only memory-safe Rust decoders are used there. Formatting uses Windows' own
file system providers. A card swapped in the same reader is refused when its
size or serial differs: at the next raw write, or at the next volume step if
the swap happens while Windows formats or files are copied. One with the same
size and serial (or none) is not detected.
