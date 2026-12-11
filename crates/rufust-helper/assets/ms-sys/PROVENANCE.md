# BIOS boot records

Byte arrays from upstream Rufus `src/ms-sys/inc/` (ms-sys, GPLv2 or later),
converted unchanged to binary:

| File | Upstream array | Use |
|---|---|---|
| `mbr_win7_0x0.bin` | `mbr_win7.h` | Windows 7 MBR boot code (first 440 bytes) |
| `br_ntfs_0x0.bin`, `br_ntfs_0x54.bin` | `br_ntfs_0x0.h`, `br_ntfs_0x54.h` | NTFS boot record that loads BOOTMGR |
| `br_fat32_0x0.bin`, `br_fat32pe_0x52.bin`, `br_fat32pe_0x3f0.bin`, `br_fat32pe_0x1800.bin` | `br_fat32_0x0.h`, `br_fat32pe_*.h` | FAT32 boot record that loads BOOTMGR |

They are written exactly where upstream `write_win7_mbr`, `write_ntfs_br`,
and `write_fat_32_pe_br` write them, keeping the BIOS Parameter Block.

For Linux ISO media in ISO (file copy) mode:

| File | Upstream array | Use |
|---|---|---|
| `mbr_syslinux_0x0.bin` | `mbr_syslinux.h` (Syslinux 6.02 `mbr.bin`, GPL-2.0-or-later) | MBR boot code for Syslinux media (first 440 bytes) |
| `mbr_grub2_0x0.bin` | `mbr_grub2.h` (first 432 bytes of GRUB 2.16 `boot.img` with the 0x66 jump NOPed, GPL-3.0-or-later) | MBR boot code for GRUB 2 media; identical to the first 432 bytes of upstream `res/grub2/boot.img` |

Digests (pinned by unit tests):

```
4746f74bc9b9d3d579c41988a4a29bb7ac932ad1c70470ea779ea161eb799b64  mbr_syslinux_0x0.bin
82d8879ed51b42cab56ad071eb3b0d28d60cd83d57f24fe788014a639940e41e  mbr_grub2_0x0.bin
```
