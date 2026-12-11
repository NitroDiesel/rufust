# FreeDOS boot records and the Rufus MBR

Byte arrays from upstream Rufus `src/ms-sys/inc/` (Rufus 4.16), converted
unchanged to binary:

| File | Upstream array | Origin and license | Use |
|---|---|---|---|
| `mbr_rufus_0x0.bin` | `mbr_rufus.h` | Rufus MBR (`res/mbr/mbr.S`), © Pete Batard, GPL-3.0-or-later | MBR boot code (first 440 bytes) |
| `br_fat16_0x0.bin`, `br_fat16fd_0x3e.bin` | `br_fat16_0x0.h`, `br_fat16fd_0x3e.h` | ms-sys, GPL-2.0-or-later | FAT16 boot record that loads `KERNEL.SYS` |
| `br_fat32_0x0.bin`, `br_fat32fd_0x52.bin`, `br_fat32fd_0x3f0.bin` | `br_fat32_0x0.h`, `br_fat32fd_0x52.h`, `br_fat32fd_0x3f0.h` | ms-sys, GPL-2.0-or-later | FAT32 boot record that loads `KERNEL.SYS` |

They are written where upstream `write_rufus_mbr`, `write_fat_16_fd_br`, and
`write_fat_32_fd_br` write them, keeping the BIOS Parameter Block (and the
FAT32 FSInfo cluster counters). A unit test pins them to these digests:

| File | SHA-256 |
|---|---|
| `mbr_rufus_0x0.bin` | `4fca7dcfac9f90390d00ab42c2e814952fbce41c83aa87c5c696e663efd60259` |
| `br_fat16_0x0.bin` | `efe670a3aaaeadde3bb613d4c40887d3103d7f13da34826ed4a93492607f2512` |
| `br_fat16fd_0x3e.bin` | `a21e45c56784afd8972d86c66de87af6cb896ff62d04d5ceb61f57b33490ed95` |
| `br_fat32_0x0.bin` | `e08eb0254294a42a6dc29fa094f8c6e4fee38513b4082deb81f305b2c31e5531` |
| `br_fat32fd_0x52.bin` | `8a6fd500a6c4ca72d0a27149528a2e811954528d4340c9c2d7d284f2c5e897aa` |
| `br_fat32fd_0x3f0.bin` | `2435a2b31cfd762807f6538ff3363b21abbc9c3caa2ad936c8a54848da3f6165` |
