# uefi-md5sum validation bootloaders

These are the unchanged contents of upstream Rufus's `res/md5/` (Rufus 4.16,
commit `bed2c33`): the [uefi-md5sum](https://github.com/pbatard/uefi-md5sum)
bootloaders Rufus adds for runtime UEFI media validation. `README.txt` is
upstream's `res/md5/readme.txt`: the aa64, ia32 and x64 versions are signed
for Secure Boot, the others are not. Each binary carries the banner
`uefi-md5sum 1.1`.

When the user enables "Enable runtime UEFI media validation", Rufust moves
each of the image's `efi/boot/boot<arch>.efi` to `boot<arch>_original.efi`
and writes the matching file below in its place, plus an `md5sum.txt` of
the files on the media. At boot the validator reads `md5sum.txt`, checks the
files it names, and starts `boot<arch>_original.efi`. Which file is used for
which architecture is the `LOADERS` table in `src/uefi_validation.rs`; a unit
test pins the digests below.

uefi-md5sum is licensed GPL-2.0 (its `LICENSE` is the GNU GPL version 2).
Rufust only copies these files onto the media it writes; it does not link
them. The source is at <https://github.com/pbatard/uefi-md5sum>.

```
089190606ad0e16b58b208aa262533c941f11a9a27a48fade672efcca3a720c1  bootia32.efi
9b0b326ca3da0693fc99789f73e548c3dc69a2cd654bd7abcd1a92ba900878cc  bootx64.efi
10eadb8e80f446ebd62568f9275d6a328cfdc399ef8b2ee71857c3d2f7134f28  bootarm.efi
799b64e8d32cbe5829b2f81c96a1a4936935da31df7ce70c0e6ae68ffdaf23bd  bootaa64.efi
3e53e975fad71c7e30ac35bfc83ba5b31fad7e6d9deaaee14f77dab820ed2c7a  bootriscv64.efi
0085afb9ca64ac5f922b21d541344b3ff140e13acf596041ff6ce7b7d71c229e  bootloongarch64.efi
```
