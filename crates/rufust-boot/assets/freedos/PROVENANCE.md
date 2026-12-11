# FreeDOS 1.4 system files

The unchanged contents of upstream Rufus `res/freedos/` (Rufus 4.16, upstream
commit `bed2c33669048a432c7135441d8cbcae72fd315f`), which upstream extracted
from the FreeDOS 1.4 full USB distribution
(<https://www.ibiblio.org/pub/micro/pc-stuff/freedos/files/distributions/1.4/FD14-FullUSB.zip>).
Upstream's `readme.txt`, kept here, names the package each file comes from.

| Package (FreeDOS 1.4 `packages/base/`) | Files | License |
|---|---|---|
| `kernel.zip` (`KERNL386.SYS`) | `KERNEL.SYS` | GPL-2.0-or-later |
| `freecom.zip` | `COMMAND.COM` | GPL-2.0-or-later |
| `display.zip` | `DISPLAY.EXE` | GPL-2.0-or-later |
| `keyb.zip` | `KEYB.EXE` | GPL-2.0-or-later |
| `keyb_lay.zip` | `KEYBOARD.SYS`, `KEYBRD2.SYS`, `KEYBRD3.SYS`, `KEYBRD4.SYS` | GPL-2.0-or-later |
| `cpidos.zip` | `EGA.CPX` to `EGA18.CPX` | GPL-2.0-or-later |
| `mode.zip` | `MODE.COM` | GPL-2.0-or-later |

`COPYING.GPL-2.0` is the license text. Complete corresponding source for each
package is in the same FreeDOS 1.4 distribution (`packages/base/*.zip` carry
`SOURCE/`), and at <https://gitlab.com/FreeDOS>.

The only change upstream made is in `KERNEL.SYS`: byte 0x0D is set to 0x01
(FORCELBA), so the kernel uses LBA disk access on USB media. A unit test
(`freedos::tests::bundled_files_match_the_pinned_upstream_files`) pins every
file to these digests:

| File | SHA-256 | Bytes |
|---|---|---|
| `COMMAND.COM` | `077808379e896476f7f69d62e6c8989d8fc23e8ef58d1c8492db1ac106784107` | 87772 |
| `KERNEL.SYS` | `57504a0d5e1d57a0407d995e77fcebb9627da2c0dbe0f1cbf7c5fa901d2efc6c` | 46256 |
| `DISPLAY.EXE` | `16c7ab70957f72974d644f1d2dcbde3f1921d2f49cee2a03ca5173fc7e6ddbae` | 3657 |
| `KEYB.EXE` | `1845b9a91b933042d85d8c9b129e1d61aa014b90d1371ad4fc9724aa97d391d8` | 11819 |
| `MODE.COM` | `a8dfbfd17b7402407cfe35b9fdb5a72e6894d488f6c736289eb0991be4a1ab09` | 16244 |
| `KEYBOARD.SYS` | `5cf40be4b062681f4b50446a60f0bd4b5077451ef278dea74044ef22862fb433` | 40362 |
| `KEYBRD2.SYS` | `39131eddb9c55a4488fa4b3555f5c0f4d00acaf197b91adb5b5c79123f844a56` | 29750 |
| `KEYBRD3.SYS` | `00b0e774792fde542eb3d29e9b1de1e11d00bf685e39989d91b6b45a5453a401` | 32178 |
| `KEYBRD4.SYS` | `3d4723d1c5c2e276849f8353790f0ced5b2eb4ff5464c2be58bee5d07a7878e8` | 13105 |
| `EGA.CPX` | `8c903b7a9e35715d38ee29a3ed42be3975c0840dbfd4fc5f9f028632bf28758d` | 6464 |
| `EGA2.CPX` | `60a4b001c05eb5c21ec4463fe5a31d890a566cd9ef3309d61b56f671f1c454fc` | 7059 |
| `EGA3.CPX` | `84ba78e35a0b3b2a55c829c26a25aca27ff1bdd07e3f918d0a93e6f5bb218a4a` | 5469 |
| `EGA4.CPX` | `3bb7958d837e00639c5d97943bcc9073b579eba2e9f2730a2d65ffc4da34be30` | 4431 |
| `EGA5.CPX` | `15726b1ee4b2deb48f4b93f5e209b486db7cbe8cf0223692466b7aa1dd3b8743` | 7217 |
| `EGA6.CPX` | `4791297678611ab4900f137853002233a12e2c0387f9db5259df33e0213ff0ff` | 7409 |
| `EGA7.CPX` | `fe5b927dccd2c5c8f792d827b871248b06ff79b20d9d1807eced5b89122dcc04` | 5387 |
| `EGA8.CPX` | `30a37619137f93fff9b8ab35e7cb7ab573bf411e575046ae468e0c884df4c936` | 6973 |
| `EGA9.CPX` | `cb7615db6ae6b9bf2e12d9bea079126478ea1b0ff48e4bd378c538d7a077f987` | 5785 |
| `EGA10.CPX` | `847c835ef80284704ef3594032cfffde4d22958eb8bc154c5a282ee3c07e920a` | 5543 |
| `EGA11.CPX` | `1793d99f8cd9d6017e6a0dd14a679080ba60e46fb9b59c344b5df986c50973ee` | 7228 |
| `EGA12.CPX` | `02751b3aa18225c197e9b0fdadbbd5989b6e76b13aec19c350956f64c3b2910a` | 8119 |
| `EGA13.CPX` | `287073ea7ad566d57b3c82ad84e079a7268a699dca863c2132f9c3faa02ac02e` | 6281 |
| `EGA14.CPX` | `76a8f3737a198961750783f74cb3b5f5054aa8491a36f33ba5c410528e97de22` | 7758 |
| `EGA15.CPX` | `26a2395cd6651a715ce78f4e70ae4d2b959e32aca775241a3bb094ae7efe9fee` | 6458 |
| `EGA16.CPX` | `e8ad25e433e3213609d44d25e690aee046192f4f91b3ee705ac28a0643b4da74` | 7793 |
| `EGA17.CPX` | `a53f84a041014a3815f489b71336a0a1253f853c6fc10d1c7c60020d9453c717` | 8929 |
| `EGA18.CPX` | `11944b119a838656de3fc795521e90bbc610b000fe603f95f8c685ee21216b1f` | 5158 |
