# GRUB 2 boot files

`core.img` is an unchanged copy of upstream Rufus `res/grub2/core.img`
(GNU GRUB 2.16, GPL-3.0-or-later, <https://www.gnu.org/software/grub/>).
Upstream built it from `grub-2.16.tar.xz` with:

```
./configure --disable-nls --enable-boot-time
make
cd grub-core
../grub-mkimage -v -O i386-pc -d. -p\(hd0,msdos1\)/boot/grub biosdisk fat exfat ext2 ntfs ntfscomp part_msdos -o core.img
```

It is written from the second sector of an MBR disk, after GRUB's
`boot.img` in the MBR (`../ms-sys/mbr_grub2_0x0.bin`), and is used only for
images whose `/boot/grub/i386-pc/normal.mod` reports GRUB 2.16. A unit test
pins its digest:

```
5f3ec6f568fc07e36f108463c2de0a8287e9650dd0bdd8b9879cb4faf0f13882  core.img
```
