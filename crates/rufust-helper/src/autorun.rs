//! The files behind upstream Rufus's "Create extended label and icon files"
//! (`SetAutorun` and `ExtractAppIcon` in `src/icon.c`): an `autorun.inf` that
//! gives the volume the label as typed, with international characters and
//! more than the file system's 11 or 32, and an `autorun.ico` for Windows to
//! show as the drive's icon.
//!
//! The icon is the original Rufus icon set from `assets/icons`, which are
//! unmodified copies of upstream's public-domain PNGs, in an ICO container
//! like the one `rufust.exe` embeds. Upstream rebuilds the same container
//! from its own icon resource.

/// Both files go in the root of the volume.
pub(crate) const INF: &str = "autorun.inf";
pub(crate) const ICON: &str = "autorun.ico";

/// The sizes of the icon set, which the ICO holds as PNG images (Vista and
/// later), the largest as 256 pixels, written as 0 in the directory.
const ICON_PNGS: [(u8, &[u8]); 7] = [
    (16, include_bytes!("../../../assets/icons/rufust-16.png")),
    (24, include_bytes!("../../../assets/icons/rufust-24.png")),
    (32, include_bytes!("../../../assets/icons/rufust-32.png")),
    (48, include_bytes!("../../../assets/icons/rufust-48.png")),
    (64, include_bytes!("../../../assets/icons/rufust-64.png")),
    (128, include_bytes!("../../../assets/icons/rufust-128.png")),
    (0, include_bytes!("../../../assets/icons/rufust-256.png")),
];

/// The `autorun.inf` bytes. As upstream writes them with
/// `fopen(.., "w, ccs=UTF-16LE")`, the text is UTF-16LE with a byte order mark
/// and CRLF line ends, so labels in any script survive. The first two lines
/// are comments naming the program, as upstream's name its own.
pub(crate) fn inf(label: &str) -> Vec<u8> {
    let text = format!(
        "; Created by Rufust {}\r\n; {}\r\n[autorun]\r\nicon  = {ICON}\r\nlabel = {label}\r\n",
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_REPOSITORY"),
    );
    let mut bytes = vec![0xff, 0xfe];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// The `autorun.ico` bytes: an icon directory of PNG images.
pub(crate) fn icon() -> Vec<u8> {
    let count = ICON_PNGS.len();
    let mut bytes = vec![0, 0, 1, 0];
    bytes.extend_from_slice(&(count as u16).to_le_bytes());
    let mut offset = (6 + 16 * count) as u32;
    for (side, png) in ICON_PNGS {
        // Width, height, no palette, reserved, one plane, 32 bits per pixel.
        bytes.extend_from_slice(&[side, side, 0, 0, 1, 0, 32, 0]);
        bytes.extend_from_slice(&(png.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in ICON_PNGS {
        bytes.extend_from_slice(png);
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> String {
        assert_eq!(&bytes[..2], [0xff, 0xfe], "UTF-16LE byte order mark");
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(bytes.len() % 2, 0);
        String::from_utf16(&units).expect("valid UTF-16")
    }

    #[test]
    fn the_inf_is_utf16le_with_upstreams_keys() {
        let text = decode(&inf(
            "Ünïcode Étiquette 日本語 and a long label over 32 chars",
        ));
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert!(lines[0].starts_with("; Created by Rufust "), "{lines:?}");
        assert!(lines[1].starts_with("; https://"), "{lines:?}");
        assert_eq!(
            lines[2..],
            [
                "[autorun]",
                "icon  = autorun.ico",
                "label = Ünïcode Étiquette 日本語 and a long label over 32 chars",
                ""
            ]
        );
        // Every line ends CRLF and nothing else breaks a line.
        assert_eq!(text.matches('\n').count(), text.matches("\r\n").count());
    }

    #[test]
    fn an_empty_label_still_writes_the_icon_key() {
        let text = decode(&inf(""));
        assert!(
            text.ends_with("icon  = autorun.ico\r\nlabel = \r\n"),
            "{text:?}"
        );
    }

    #[test]
    fn the_icon_is_the_rufus_icon_set_in_an_ico_container() {
        let ico = icon();
        assert_eq!(&ico[..6], [0, 0, 1, 0, 7, 0]);
        let mut sides = Vec::new();
        for entry in ico[6..6 + 16 * 7].chunks_exact(16) {
            let size = u32::from_le_bytes(entry[8..12].try_into().expect("size")) as usize;
            let offset = u32::from_le_bytes(entry[12..16].try_into().expect("offset")) as usize;
            // Each image is one of the PNG files, byte for byte.
            let png = &ico[offset..offset + size];
            assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
            let width = u32::from_be_bytes(png[16..20].try_into().expect("width"));
            let height = u32::from_be_bytes(png[20..24].try_into().expect("height"));
            assert_eq!(width, height);
            let side = if entry[0] == 0 {
                256
            } else {
                u32::from(entry[0])
            };
            assert_eq!((u32::from(entry[1]), width), (u32::from(entry[0]), side));
            sides.push(side);
        }
        assert_eq!(sides, [16, 24, 32, 48, 64, 128, 256]);
        let end = 6 + 16 * 7 + ICON_PNGS.iter().map(|(_, png)| png.len()).sum::<usize>();
        assert_eq!(ico.len(), end);
    }
}
