# Syslinux boot files

Unchanged copies of upstream Rufus `res/syslinux/` (Syslinux,
GPL-2.0-or-later, <https://www.kernel.org/pub/linux/utils/boot/syslinux/>).
Per upstream's `readme.txt`:

- `ldlinux_v4.sys`, `ldlinux_v4.bss`: `ldlinux.sys`/`ldlinux.bss` from
  `syslinux-4.07/core/`, used for every image with Syslinux 4 or older.
- `ldlinux_v6.sys`, `ldlinux_v6.bss`: from `syslinux-6.04-pre1/bios/core/`,
  used only for images whose `isolinux.bin` is that exact version.

`ldlinux.sys` is patched at install time with its sector list and
configuration directory (Syslinux `libinstaller` `syslinux_patch`), and the
boot code of `ldlinux.bss` is copied over the new volume's boot sector,
keeping its BIOS Parameter Block. A unit test pins these digests:

```
d5b6310740a596ba4367719a3dff4b3442f6da81cbeafbb0bf3fab026d8bc910  ldlinux_v4.sys
8dc6ec58b4f1df391db68d9e2165ccd47d84f4ba64675f87b677077aae5b53fa  ldlinux_v4.bss
73b62767a16200b9af193a7d5c94e9c294c6dbb6d5b17c15038c9f3173c9a7bc  ldlinux_v6.sys
cc40ba0349782cb4c9021e54dcc0a4540c3a8b96088b3a5648671926ef44d2f0  ldlinux_v6.bss
```
