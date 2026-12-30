# Building and packaging

## Source build

Minimum build dependencies:

- Rust 1.88 or newer (`cargo`, `rustc`); `rust-toolchain.toml` pins 1.88.0,
  the minimum Slint 1.15 supports
- `pkg-config`
- Fontconfig, FreeType, libxkbcommon, and Wayland/X11 development files for Slint's native platform backend
- udisks2 at runtime for writing and formatting (the native helper with polkit
  and `pkexec` is the fallback where udisks2 is not running)

```sh
cargo build
cargo test
cargo run
```

### Working with limited disk space or memory

Development and test builds keep line numbers for backtraces. To inspect
local variables and types in a debugger, enable full debug information for
that build with `cargo build --config profile.dev.debug=2` or
`cargo test --config profile.dev.debug=2`. Switching debug levels rebuilds
affected crates. Release settings are unchanged.

During iteration, test the package you changed. For example,
`cargo test --locked -p rufust-image --lib` skips the desktop build.
Use `cargo test --locked -p rufust --bin rufust ui_tests` for the headless
window tests without linking the previews. Run the full workspace checks
before submitting.

Keep one target directory per active checkout and reuse it across edits.
On a constrained machine, run full checks one at a time. Limit concurrent
compiler processes with `-j 2` if memory is tight. For a disposable build,
set `CARGO_INCREMENTAL=0` to avoid writing an incremental cache. Leave it
enabled for repeated edits.

After changing dependencies, run `cargo +stable audit --deny unsound --deny yanked`
with cargo-audit 0.23.0. The dependency workflow checks lockfile and manifest
pull requests and runs weekly. Review maintenance warnings separately.

Linux CI saves light and dark startup frames at full, intermediate and minimum
window heights in the `linux-desktop-frames` artifact. The private loop
device test also exercises an exclusive claim, a competing open, the
surface test and read-back through the same descriptor.

To compare copy timings, set `RUFUST_BENCH_DIR` to a writable test directory
with spare space and run
`cargo test -p rufust-helper measures_sync -- --ignored --nocapture`.
The default workload includes 2,000 small files and a 1 GiB file. Keep
per-file synchronization unless measurements on removable media and error
handling tests support a change.

Use `cargo build --release` for packaging. Do not run the complete GUI with `sudo`; privileged steps belong to udisks2 or the helper only.

The desktop pins the winit backend to the same version as Slint. The first
`resumed` callback supplies the monitor dimensions before Slint creates the
OpenGL drawable. Keep the Rust initial dimensions and Slint preferred
dimensions together when changing the default window size.

Slint is pinned to 1.15.1 (`slint`, `i-slint-backend-winit`, `slint-build`,
`i-slint-common`, and `i-slint-backend-testing` for the tests, all with `=`),
with AccessKit accessibility enabled. Slint 1.9.2's AccessKit aborted the app
when a dialog opened while a screen reader or other assistive technology was
reading the window
([#40](https://github.com/NitroDiesel/rufust/issues/40)). On Linux, Slint finds
fonts through fontconfig; the `fontconfig-dlopen` feature of `i-slint-common`
loads `libfontconfig.so.1` at run time, as winit loads the display libraries,
so the binary links only glibc and the AppImage's `--version` check still runs
in bare containers. Check `ldd` output after a Slint upgrade.

Update the lockfile with Cargo's MSRV-aware resolver so no dependency needs a
newer Rust than the pinned toolchain:

```sh
CARGO_RESOLVER_INCOMPATIBLE_RUST_VERSIONS=fallback cargo update -p slint
```

The X11 startup regression requires Xvfb, xauth, xdotool, ImageMagick, Mesa,
libxkbcommon-x11, and a session D-Bus launcher. Ubuntu's `libxkbcommon-dev` does
not supply the X11 runtime; install `libxkbcommon-x11-0` explicitly. Run the test
without a window manager on a private display:

```sh
timeout 90s xvfb-run -a -s '-screen 0 2200x1800x24' \
  dbus-run-session bash scripts/ci/desktop-render.sh \
  target/release/rufust target/ui-validation/ci
timeout 60s xvfb-run -a -s '-screen 0 800x488x24' \
  dbus-run-session bash scripts/ci/desktop-render.sh \
  target/release/rufust target/ui-validation/short short
timeout 60s xvfb-run -a -s '-screen 0 1366x768x24' \
  dbus-run-session bash scripts/ci/desktop-render.sh \
  target/release/rufust target/ui-validation/laptop laptop
```

These tests launch only the unprivileged GUI and check the fixed window
dimensions and canvas at both edges and the midpoint. The short screen
exercises the 400-pixel minimum. The laptop screen leaves 680 physical
pixels for the window at both 100% and 125% application scale. The tests never
write devices or replace keyboard, modal, real-desktop, or physical-media tests.

## Runtime capability providers

Native packages explicitly require the display libraries below. Winit and
Glutin load them with `dlopen`, so linked-library dependency scanners cannot
discover them. The release workflow checks each generated package's metadata.
AppImage users supply these libraries through their host display stack.

| Display runtime | Debian/Ubuntu | Fedora | Arch |
|---|---|---|---|
| X11 keyboard, cursor, input, XCB bridge | `libxkbcommon-x11-0 libxcursor1 libx11-xcb1 libxi6` | `libxkbcommon-x11 libXcursor libX11-xcb libXi` | `libxkbcommon-x11 libxcursor libxi libx11 libxcb` |
| Wayland client and EGL bridge | `libwayland-client0 libwayland-egl1` | `wayland-libs` | `wayland` |
| OpenGL/EGL dispatch | `libgl1 libegl1` | `libglvnd-glx libglvnd-egl` | `libglvnd` |

The host still supplies a working display server and graphics driver. Metadata
checks do not replace installation and GUI tests on a clean desktop.

Distribution installers include the filesystem formatters below so the complete format menu works immediately. Archive decoders remain optional. Provider detection still fails closed and shows a direct remedy if a tool is removed.

| Feature | Executables/libraries | Debian/Ubuntu | Fedora | Arch |
|---|---|---|---|---|
| Core device/partition | `parted`, `blockdev`, `umount`, `udevadm` | `parted util-linux udev` | `parted util-linux systemd-udev` | `parted util-linux systemd` |
| FAT/FAT32 | `mkfs.fat` | `dosfstools` | `dosfstools` | `dosfstools` |
| exFAT | `mkfs.exfat` | `exfatprogs` | `exfatprogs` | `exfatprogs` |
| ext2/3/4 | `mke2fs` | `e2fsprogs` | `e2fsprogs` | `e2fsprogs` |
| NTFS | `mkfs.ntfs` / `mkntfs` | `ntfs-3g` | `ntfsprogs` | `ntfsprogs` |
| UDF | `mkudffs` | `udftools` | `udftools` | `udftools` |
| Archive formats | libarchive, xz, bzip2, zstd | `libarchive-tools xz-utils bzip2 zstd` | `libarchive xz bzip2 zstd` | `libarchive xz bzip2 zstd` |

Package names can change; verify them against the distribution release being targeted. A missing provider disables only its feature and displays the package/executable needed.

Native packages install `qemu-nbd`, `nbdinfo`, and `nbdcopy` so VHD/VHDX
conversion is available after install: `qemu-utils libnbd-bin` on Debian/Ubuntu
or `qemu-img libnbd` on Fedora/Arch. `bzip2` is also needed for compressed `.bz2` images. Host tools also
enable read-only desktop capacity inspection; writing additionally needs
`nbdcopy`. AppImage users supply the host display stack; writes go through the
host's udisks2. Run the desktop
preview test as a non-root user with `cargo test -p rufust
desktop_virtual_preview --locked -- --ignored`. See
[`VIRTUAL_DISKS.md`](VIRTUAL_DISKS.md) for remaining boot and physical-media
gates.

## Packaging metadata

The `packaging/` directory contains integration metadata and starter recipes:

- `desktop/` — freedesktop desktop entry;
- `metainfo/` — AppStream metadata;
- `polkit/` — authorization policy for the narrow helper;
- `tmpfiles/` — volatile root-owned runtime directory;
- `debian/`, `rpm/`, `arch/` — distribution recipes;
- `appimage/` — AppImage staging, verification, launcher, and security notes;
- `windows/` — the Inno Setup installer script and the README it installs.

Recipes intentionally do not download proprietary boot or Windows assets. Release builders must be reproducible, use Cargo's locked dependencies, generate a software bill of materials, and preserve license texts.

## Install from a staged release build

The exact binaries depend on the final workspace layout. A conventional staged install is:

```sh
cargo build --release --locked
install -Dm0755 target/release/rufust "$DESTDIR/usr/bin/rufust"
install -Dm0755 target/release/rufust-helper "$DESTDIR/usr/libexec/rufust-helper"
install -Dm0644 packaging/desktop/io.github.nitrodiesel.rufust.desktop \
  "$DESTDIR/usr/share/applications/io.github.nitrodiesel.rufust.desktop"
install -Dm0644 packaging/metainfo/io.github.nitrodiesel.rufust.metainfo.xml \
  "$DESTDIR/usr/share/metainfo/io.github.nitrodiesel.rufust.metainfo.xml"
install -Dm0644 packaging/polkit/io.github.nitrodiesel.rufust.policy \
  "$DESTDIR/usr/share/polkit-1/actions/io.github.nitrodiesel.rufust.policy"
install -Dm0644 packaging/tmpfiles/rufust.conf \
  "$DESTDIR/usr/lib/tmpfiles.d/rufust.conf"
```

If the helper is not built, omit the helper, polkit policy, and tmpfiles rule. The desktop then writes only through udisks2 and never attempts raw access itself.

The udisks2 integration test drives the real daemon on loop devices it creates
(no root, no real disks). Run it from an active desktop session:

```sh
cargo test -p rufust-helper loop_devices -- --ignored
```

This includes FAT32 Windows media whose synthetic `install.wim` is split into
`.swm` parts under a lowered size limit, so no 4 GiB fixture is needed.

Set `RUFUST_TEST_KEEP_DIR` (and optionally `RUFUST_TEST_EFI_APP`) to keep the
resulting Windows-layout disk images for OVMF/SeaBIOS boot checks.

## AppImage

Build the AppImage GUI on the pinned Rocky Linux 8 baseline used by the release
workflow, then stage and verify it with:

```sh
packaging/appimage/stage-appdir.sh target/release/rufust Rufust.AppDir
appimagetool --runtime-file runtime-x86_64 Rufust.AppDir rufust.AppImage
packaging/appimage/verify-appimage.sh rufust.AppImage 1.3.2 2.28
```

The release workflow supplies SHA-verified appimagetool and type-2 runtime
artifacts and embeds GitHub zsync update information. Do not stage the helper,
polkit policy, setuid files, partitioning tools, formatters, glibc, or graphics
drivers in the AppDir. The native package owns the privileged integration.

## Windows

Build on Windows 10/11 with the Rust MSVC toolchain (rustup) and Visual Studio
Build Tools with the "Desktop development with C++" workload. The Windows SDK
resource compiler embeds the original Rufus icon and the `asInvoker` manifest
into `rufust.exe`; `apps/rufust/build.rs` assembles the icon from
`assets/icons/`. No other system libraries or tools are needed: formatting
uses Windows' own providers, and decoders are linked in.

```powershell
cargo build --release --locked -p rufust
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

From an elevated PowerShell, `scripts\windows\vhd-tests.ps1` runs the
end-to-end tests on throwaway VHDX disks (see [Windows](WINDOWS.md)).
`scripts\windows\accessibility-tests.ps1 target\release\rufust.exe` runs
unelevated in a desktop session: it reads the window through UI Automation, as
Narrator does, while it opens and closes dialogs. CI runs the other steps on
`windows-2022`; it cannot run this one, because its runners have no OpenGL for
the window.

The release workflow's Windows job publishes the bare executable as the
portable `rufust-<version>-windows-x86_64.exe`, as upstream Rufus does. It
checks the reported version, the x86-64 PE machine, and the embedded
`asInvoker` manifest before the executable joins `SHA256SUMS` and the build
provenance. Do not
ship a manifest that requests elevation: the window must stay unprivileged.

The same job compiles `packaging/windows/rufust.iss` with Inno Setup 6 into
`rufust-<version>-windows-x86_64-setup.exe`, then installs it silently, checks
the installed files, Start menu entry, and uninstall entry, and uninstalls it
again. To build the installer yourself after the release build:

```powershell
$icon = (Get-ChildItem target\release\build\rufust-*\out\rufust.ico)[0].FullName
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DVersion=1.3.2 "/DIconFile=$icon" packaging\windows\rufust.iss
```

The installer lands in `dist\`.
