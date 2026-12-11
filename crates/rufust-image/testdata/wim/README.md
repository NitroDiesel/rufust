# WIM fixtures

Small WIMs that test the pure-Rust WIM reader (`src/wim_read.rs`) and the
CA 2023 bootloader option (`src/ca2023.rs`) against a real compressor. Every
file inside is synthetic: the bytes come from `wim_read::fixture::code` and
`noise` (deterministic generators: x86-like bytes full of `E8` calls, and
incompressible bytes). They contain nothing from Microsoft.

| File | Images | Compression |
|---|---|---|
| `boot-lzx.wim` | 1 "Microsoft Windows PE (amd64)", 2 "Microsoft Windows Setup (amd64)" | LZX, 32 KiB chunks |
| `boot-xpress.wim` | the same two images | XPRESS, 32 KiB chunks |
| `boot-single.wim` | 1 "Microsoft Windows Setup (amd64)", without `bootmgr_EX.efi` | LZX, 64 KiB chunks |

The Setup image mirrors the paths upstream Rufus extracts from a real
`boot.wim`: `Windows/Boot/EFI_EX/bootmgfw_EX.efi`, `bootmgr_EX.efi`, an
`en-US` subfolder, and `Windows/Boot/Fonts_EX/*_EX.ttf` (one compressible,
one stored raw), plus an empty file.

## Regenerating

Made with wimlib-imagex 1.14.4 on Windows (any platform works):

```sh
RUFUST_WIM_FIXTURE_DIR=/tmp/wimtrees \
  cargo test -p rufust-image --lib -- --ignored write_wim_fixture_trees
cd /tmp/wimtrees
wimlib-imagex capture pe boot-lzx.wim "Microsoft Windows PE (amd64)" --compress=LZX --no-acls
wimlib-imagex append setup boot-lzx.wim "Microsoft Windows Setup (amd64)" --no-acls
wimlib-imagex capture pe boot-xpress.wim "Microsoft Windows PE (amd64)" --compress=XPRESS --no-acls
wimlib-imagex append setup boot-xpress.wim "Microsoft Windows Setup (amd64)" --no-acls
wimlib-imagex capture single boot-single.wim "Microsoft Windows Setup (amd64)" --compress=LZX --chunk-size=65536 --no-acls
```

WIMs record timestamps and a random GUID, so regenerated files differ in
those bytes; the tests compare file contents, not WIM bytes.
