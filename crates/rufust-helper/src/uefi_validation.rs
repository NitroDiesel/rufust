//! Runtime UEFI media validation, as upstream Rufus (4.5 and later) offers it.
//!
//! For ISO file-copy media, an `md5sum.txt` lists the MD5 of every copied
//! file, and the [uefi-md5sum](https://github.com/pbatard/uefi-md5sum)
//! bootloaders from upstream `res/md5` are installed in front of the media's
//! own UEFI loaders. At boot, the validator checks the files named in
//! `md5sum.txt`, then chain-loads the original loader, which was renamed to
//! `boot<arch>_original.efi` in the same directory.
//!
//! This is upstream's `UpdateMD5Sum` (hash.c) and the `md5sum.txt` writing in
//! `iso.c`/`wue.c`, with these differences:
//!
//! * The sums come from the bytes written during the copy (and from the bytes
//!   of every file a later step wrote or replaced, as Rufus 4.16 does for the
//!   CA 2023 files), not from a second read of the volume.
//! * A generated `md5sum.txt` lists the image's files in upstream's order
//!   (depth first, a directory's files where the directory is), though the
//!   copy itself walks the image directory by directory.
//! * A file named in an image's own `md5sum.txt` is found by its whole path.
//!   Upstream's substring search can match `./sources/setup.exe` when it
//!   looks for `/setup.exe`.
//! * An unusable setup stops the operation before anything is written (no
//!   UEFI loader to validate) or after a loader could not be installed
//!   (undone first), rather than leaving media that claims validation and
//!   has none.
//! * `md5sum.txt` is finalized whichever name the image's own sum list has;
//!   upstream finalizes `MD5SUMS` instead when that is what the image has.

use std::collections::HashMap;
use std::path::Path;

use md5::{Digest as _, Md5};
use rufust_image::isofs::{IsoEntry, IsoListing};

use crate::windows_media::{self as winmedia, CopiedFile};
use crate::HelperError;

/// The list the validator reads, at the root of the volume.
pub(crate) const MD5SUM_NAME: &str = "md5sum.txt";

/// Upstream's `md5sum_totalbytes` header, which the validator uses to show
/// progress before it has read the list.
const TOTAL_BYTES_KEY: &str = "# md5sum_totalbytes = 0x";

/// Longest list upstream rewrites (`md5_size > 64 * MB`).
const MAX_LIST_BYTES: u64 = 64 * 1024 * 1024;

/// The validation bootloaders from upstream `res/md5`, by the architecture
/// name in `boot<arch>.efi`, in upstream's `efi_archname` order. Only some
/// are Secure Boot signed: aa64, ia32, and x64. See
/// `assets/uefi-md5sum/PROVENANCE.md`.
pub(crate) const LOADERS: &[(&str, &[u8])] = &[
    ("ia32", include_bytes!("../assets/uefi-md5sum/bootia32.efi")),
    ("x64", include_bytes!("../assets/uefi-md5sum/bootx64.efi")),
    ("arm", include_bytes!("../assets/uefi-md5sum/bootarm.efi")),
    ("aa64", include_bytes!("../assets/uefi-md5sum/bootaa64.efi")),
    (
        "riscv64",
        include_bytes!("../assets/uefi-md5sum/bootriscv64.efi"),
    ),
    (
        "loongarch64",
        include_bytes!("../assets/uefi-md5sum/bootloongarch64.efi"),
    ),
];

/// UEFI architectures upstream knows a `boot<arch>.efi` for but that have no
/// validation bootloader (`ia64`, `ebc`).
const UNSUPPORTED: &[&str] = &["ia64", "ebc"];

fn original_name(arch: &str) -> String {
    format!("boot{arch}_original.efi")
}

fn loader_path(arch: &str) -> String {
    format!("efi/boot/boot{arch}.efi")
}

/// What validation needs from the image, decided before anything is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The architectures whose `efi/boot/boot<arch>.efi` the image's own files
    /// have. Which loaders get a validator is decided when the media is
    /// finished, from the files that are on it (a Linux image may get its
    /// loaders from its FAT boot image).
    pub(crate) archs: Vec<&'static str>,
    /// The image has its own root `md5sum.txt`, which is kept (with its
    /// bootloader lines renamed) instead of generating one.
    pub(crate) own_list: bool,
    /// Where each image file falls in upstream's traversal of the image: a
    /// directory's contents come where the directory is, in the order the
    /// image lists them. A generated list follows it.
    order: HashMap<String, usize>,
}

/// A file the copy writes in pieces instead: the image path and the paths of
/// its parts, in order (a FAT32 split `install.wim`).
pub(crate) type Split = (String, Vec<String>);

/// Check that the image can carry validation. Upstream's UI disables the
/// option for an image with no UEFI loader (`IS_EFI_BOOTABLE`, which counts a
/// FAT boot image: `efi_image`); the engines refuse instead.
pub(crate) fn plan(
    listing: &IsoListing,
    split: Option<Split>,
    efi_image: bool,
) -> Result<Plan, HelperError> {
    let archs: Vec<&'static str> = LOADERS
        .iter()
        .map(|(arch, _)| *arch)
        .filter(|arch| listing.has_file(&loader_path(arch)))
        .collect();
    if archs.is_empty() && !efi_image {
        return Err(HelperError::Operation(
            "runtime UEFI media validation needs a UEFI boot loader (efi/boot/boot<arch>.efi) \
             in the image; it has none Rufust can validate"
                .into(),
        ));
    }
    for arch in &archs {
        let taken = format!("efi/boot/{}", original_name(arch));
        if listing.find(&taken).is_some() {
            return Err(HelperError::Operation(format!(
                "the image already has {taken}, where the original boot loader must be moved"
            )));
        }
    }
    Ok(Plan {
        archs,
        own_list: listing.has_file(MD5SUM_NAME),
        order: traversal_order(listing, split.as_ref()),
    })
}

/// The files of the image in the order upstream extracts them, and so lists
/// them: depth first, each directory's entries in directory order, a
/// subdirectory's files where the subdirectory is (`udf_extract_files` and
/// `iso_extract_files` recurse as they meet it). The listing keeps each
/// directory's entries together, in directory order, but not the nesting.
///
/// A split file takes the place of the original, one rank per part.
fn traversal_order(listing: &IsoListing, split: Option<&Split>) -> HashMap<String, usize> {
    let mut children: HashMap<&str, Vec<&IsoEntry>> = HashMap::new();
    for entry in &listing.entries {
        let parent = entry.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        children.entry(parent).or_default().push(entry);
    }
    let mut order = HashMap::new();
    let mut pending: Vec<&IsoEntry> = children
        .get("")
        .map(|root| root.iter().rev().copied().collect())
        .unwrap_or_default();
    while let Some(entry) = pending.pop() {
        if entry.is_dir {
            if let Some(inside) = children.get(entry.path.as_str()) {
                pending.extend(inside.iter().rev().copied());
            }
        } else if let Some((_, parts)) = split.filter(|(path, _)| *path == entry.path) {
            for part in parts {
                let rank = order.len();
                order.insert(part.clone(), rank);
            }
        } else {
            let rank = order.len();
            order.insert(entry.path.clone(), rank);
        }
    }
    order
}

/// Loaders the image has but validation cannot cover, for the log.
pub(crate) fn unsupported(listing: &IsoListing) -> Vec<&'static str> {
    UNSUPPORTED
        .iter()
        .copied()
        .filter(|arch| listing.has_file(&loader_path(arch)))
        .collect()
}

fn hex(sum: &[u8; 16]) -> String {
    crate::hex_lower(sum)
}

/// A path as the list writes it: relative to the volume root, `/`-separated.
fn relative(root: &Path, path: &Path) -> Option<String> {
    let parts: Vec<_> = path
        .strip_prefix(root)
        .ok()?
        .components()
        .map(|part| part.as_os_str().to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    Some(parts.join("/"))
}

/// What a generated list calls a loader that was moved aside: the name the
/// image gave it, with `.efi` turned into `_original.efi` (upstream keeps the
/// case it found; the file on the volume is `boot<arch>_original.efi`).
fn moved_name(listed_as: &str) -> String {
    let stem = listed_as.strip_suffix(".efi").or_else(|| {
        listed_as
            .len()
            .checked_sub(4)
            .and_then(|at| listed_as.get(..at))
    });
    format!("{}_original.efi", stem.unwrap_or(listed_as))
}

/// Writes a validator at a path, adding its record.
type LoaderWriter<'a> =
    dyn FnMut(&Path, &[u8], &mut Vec<CopiedFile>) -> Result<(), HelperError> + 'a;

/// Whether the media has a copied file at `relative`, matched without regard to case.
fn has_record(root: &Path, relative: &str, copies: &[CopiedFile]) -> bool {
    let Ok(wanted) = winmedia::destination(root, relative) else {
        return false;
    };
    copies.iter().any(|copy| {
        copy.path
            .to_str()
            .zip(wanted.to_str())
            .is_some_and(|(have, want)| have.eq_ignore_ascii_case(want))
    })
}

/// Install one validation bootloader: the media's own loader moves to
/// `boot<arch>_original.efi` and the validator takes its name. The move is
/// undone when the validator cannot be written.
fn install_loader(
    root: &Path,
    arch: &str,
    bytes: &[u8],
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
    write: &mut LoaderWriter<'_>,
) -> Result<(), HelperError> {
    let wanted = loader_path(arch);
    let destination = winmedia::destination(root, &wanted)?;
    let target = copies
        .iter()
        .position(|copy| {
            copy.path
                .to_str()
                .zip(destination.to_str())
                .is_some_and(|(have, want)| have.eq_ignore_ascii_case(want))
        })
        .ok_or_else(|| {
            HelperError::Operation(format!(
                "{wanted} was not copied to the media; cannot move it"
            ))
        })?;
    let original = copies[target].path.clone();
    let moved = original.with_file_name(original_name(arch));
    if std::fs::symlink_metadata(&moved).is_ok() {
        return Err(HelperError::Operation(format!(
            "{} already exists on the media",
            moved.display()
        )));
    }
    std::fs::rename(&original, &moved).map_err(|error| {
        HelperError::Operation(format!(
            "could not rename {wanted} to its original name: {error}"
        ))
    })?;
    let validator = original.with_file_name(format!("boot{arch}.efi"));
    let shown = |path: &Path| relative(root, path).unwrap_or_else(|| path.display().to_string());
    log(format!("Renamed: {} → {}", shown(&original), shown(&moved)));
    let mut added = Vec::new();
    if let Err(error) = write(&validator, bytes, &mut added) {
        // Put the media's own loader back: a missing validator is better
        // than a renamed loader nothing starts.
        let undone = std::fs::rename(&moved, &original);
        return Err(HelperError::Operation(format!(
            "could not write the validation bootloader {}: {error}{}",
            shown(&validator),
            if undone.is_err() {
                "; the original loader could not be put back"
            } else {
                ""
            }
        )));
    }
    copies[target].path = moved;
    copies[target].list_as = copies[target].list_as.as_deref().map(moved_name);
    copies.extend(added);
    log(format!(
        "Created: {} ({} bytes)",
        shown(&validator),
        bytes.len()
    ));
    Ok(())
}

/// Write a file Rufust adds, at its final length, adding its record.
fn write_new(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    records: &mut Vec<CopiedFile>,
) -> Result<(), HelperError> {
    let relative = relative(root, path)
        .ok_or_else(|| HelperError::Operation("file is outside the target volume".into()))?;
    winmedia::add_file(root, &relative, bytes, records)
}

/// The generated list's lines, in upstream's order: the image's files in the
/// order upstream extracts them (`ranks`, one per record as it stood before
/// the loaders moved), then whatever a later step listed after them.
fn generated_entries(
    copies: &[CopiedFile],
    ranks: &[usize],
) -> Result<Vec<(String, [u8; 16], u64)>, HelperError> {
    let mut listed: Vec<(usize, usize, &CopiedFile)> = copies
        .iter()
        .enumerate()
        .filter(|(_, copy)| copy.list_as.is_some())
        .map(|(index, copy)| (ranks.get(index).copied().unwrap_or(usize::MAX), index, copy))
        .collect();
    // Records with no place in the image keep the order they were added in.
    listed.sort_by_key(|(rank, index, _)| (*rank, *index));
    listed
        .into_iter()
        .map(|(_, _, copy)| {
            let name = copy.list_as.as_deref().unwrap_or_default();
            let md5 = copy.md5.ok_or_else(|| {
                HelperError::Operation(format!(
                    "{name} was copied without an MD5 sum; media validation cannot list it"
                ))
            })?;
            Ok((name.to_owned(), md5, copy.size))
        })
        .collect()
}

/// A new `md5sum.txt`, byte for byte what upstream writes: a
/// `# md5sum_totalbytes` header (when the files total anything), then one
/// `<md5>  ./<path>` line per file.
pub(crate) fn render_list(entries: &[(String, [u8; 16], u64)]) -> String {
    let total: u64 = entries.iter().map(|(_, _, size)| size).sum();
    let mut text = String::new();
    if total != 0 {
        text.push_str(&format!("{TOTAL_BYTES_KEY}{total:x}\n"));
    }
    for (name, md5, _) in entries {
        text.push_str(&format!("{}  ./{name}\n", hex(md5)));
    }
    text
}

/// One line of an existing list: where the 32 hex digits are, and the path.
fn parse_line(line: &str) -> Option<&str> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let bytes = line.as_bytes();
    if bytes.len() < 35 || !bytes[..32].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    if bytes[32] != b' ' || !matches!(bytes[33], b' ' | b'*') {
        return None;
    }
    let path = &line[34..];
    Some(path.strip_prefix("./").unwrap_or(path))
}

/// Port of `UpdateMD5Sum`'s list edits for an image that ships its own
/// `md5sum.txt`: refresh the sum of every listed file a later step rewrote,
/// point the loader lines at `_original.efi`, and put the total in front.
/// Returns the new text and the files whose sums changed.
pub(crate) fn update_list(
    text: &str,
    root: &Path,
    archs: &[&str],
    copies: &[CopiedFile],
) -> (String, Vec<String>) {
    let mut by_path = std::collections::HashMap::new();
    for copy in copies {
        if let Some(path) = relative(root, &copy.path) {
            by_path.insert(path.to_ascii_lowercase(), copy);
        }
    }
    let mut updated = Vec::new();
    let mut total = 0u64;
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let (body, ending) = if let Some(body) = line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = line.strip_suffix('\n') {
            (body, "\n")
        } else if let Some(body) = line.strip_suffix('\r') {
            (body, "\r")
        } else {
            (line, "")
        };
        let Some(listed) = parse_line(body) else {
            out.push_str(line);
            continue;
        };
        // Loader lines first, so the lookup below finds the moved file.
        let mut listed = listed.to_owned();
        let mut body = body.to_owned();
        for arch in archs {
            let wanted = loader_path(arch);
            if listed.eq_ignore_ascii_case(&wanted) {
                let renamed = moved_name(&listed);
                let at = body.len() - listed.len();
                body.replace_range(at.., &renamed);
                listed = renamed;
                break;
            }
        }
        if let Some(copy) = by_path.get(&listed.to_ascii_lowercase()) {
            total = total.saturating_add(copy.size);
            // Only files Rufust wrote or rewrote change; the image's own
            // sums are left as the image has them.
            if !copy.from_image {
                if let Some(md5) = copy.md5 {
                    body.replace_range(..32, &hex(&md5));
                    updated.push(listed.clone());
                }
            }
        }
        out.push_str(&body);
        out.push_str(ending);
    }
    if total != 0 {
        out.insert_str(0, &format!("{TOTAL_BYTES_KEY}{total:x}\n"));
    }
    (out, updated)
}

/// Finish validation once every file is on the volume mounted at `root`:
/// move the media's UEFI loaders aside, put the validators in their place, and
/// write the list they read. `copies` must describe the final bytes of every
/// file, and every image file must carry its MD5 (the copy was asked for it).
pub(crate) fn finalize(
    root: &Path,
    plan: &Plan,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    let list = winmedia::destination(root, MD5SUM_NAME)?;
    let existing = copies.iter().position(|copy| {
        copy.path
            .to_str()
            .zip(list.to_str())
            .is_some_and(|(have, want)| have.eq_ignore_ascii_case(want))
    });
    if existing.is_some() != plan.own_list {
        return Err(HelperError::Operation(format!(
            "{MD5SUM_NAME} was planned {} but the copy {} it",
            if plan.own_list {
                "to be kept"
            } else {
                "to be generated"
            },
            if plan.own_list {
                "did not make"
            } else {
                "also made"
            }
        )));
    }
    // Upstream leaves the media alone when the image's own list is empty or
    // implausibly large (md5_size == 0 || md5_size > 64 MB).
    if let Some(at) = existing {
        let size = copies[at].size;
        if size == 0 || size > MAX_LIST_BYTES {
            log(format!(
                "WARNING: the image's {MD5SUM_NAME} is empty or too large to use; \
                 runtime UEFI media validation is not installed"
            ));
            return Ok(());
        }
    }
    // Where each file sits in upstream's traversal, noted before the loaders
    // are renamed (a moved loader keeps the place it had).
    let ranks: Vec<usize> = copies
        .iter()
        .map(|copy| {
            copy.list_as
                .as_deref()
                .and_then(|name| plan.order.get(name))
                .copied()
                .unwrap_or(usize::MAX)
        })
        .collect();
    // The loaders on the media now: the image's, and any extracted from its
    // FAT boot image, as upstream's PathFileExists finds them.
    let mut installed = Vec::new();
    for (arch, bytes) in LOADERS {
        if has_record(root, &loader_path(arch), copies) {
            install_loader(
                root,
                arch,
                bytes,
                copies,
                log,
                &mut |path, bytes, records| write_new(root, path, bytes, records),
            )?;
            installed.push(*arch);
        }
    }
    if installed.is_empty() {
        return Err(HelperError::Operation(
            "runtime UEFI media validation needs a UEFI boot loader (efi/boot/boot<arch>.efi) \
             on the media; it has none Rufust can validate"
                .into(),
        ));
    }
    match existing {
        Some(at) => {
            let record = &copies[at];
            let bytes = std::fs::read(&record.path)?;
            let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
            if digest != record.sha256 {
                return Err(HelperError::Operation(format!(
                    "{MD5SUM_NAME} on the media is not what was copied"
                )));
            }
            let text = String::from_utf8(bytes).map_err(|_| {
                HelperError::Operation(format!("the image's {MD5SUM_NAME} is not text"))
            })?;
            let (new_text, updated) = update_list(&text, root, &installed, copies);
            if !updated.is_empty() {
                log(format!("Updating {MD5SUM_NAME}:"));
                for name in &updated {
                    log(format!("● {name}"));
                }
            }
            rewrite_list(copies, at, new_text.as_bytes())?;
            log(format!("Updated {MD5SUM_NAME} ({} bytes)", new_text.len()));
        }
        None => {
            let entries = generated_entries(copies, &ranks)?;
            let text = render_list(&entries);
            winmedia::add_file(root, MD5SUM_NAME, text.as_bytes(), copies)?;
            log(format!("Created {MD5SUM_NAME} ({} bytes)", text.len()));
        }
    }
    Ok(())
}

/// Replace the content of the already copied list, keeping its place.
fn rewrite_list(copies: &mut [CopiedFile], at: usize, bytes: &[u8]) -> Result<(), HelperError> {
    use std::io::Write;
    let record = &mut copies[at];
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&record.path)?;
    winmedia::preallocate(&file, bytes.len() as u64);
    file.write_all(bytes)?;
    file.sync_all()?;
    record.rewrite(bytes);
    Ok(())
}

/// MD5 of the bytes, as the list writes it. For tests and callers that hold
/// the final bytes of a file.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn md5_of(bytes: &[u8]) -> [u8; 16] {
    Md5::digest(bytes).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rufust_core::progress::CancellationToken;
    use rufust_image::isofs::{
        self,
        fixture::{self, Node},
    };
    use sha2::Digest;
    use std::fs::File;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rufust-uefimd5-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            std::fs::create_dir(&path).expect("temporary directory");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// An image the way a Windows or Linux UEFI ISO lays out its loaders.
    fn image(dir: &TempDir, nodes: Vec<Node>) -> (File, IsoListing) {
        let path = dir.0.join("image.iso");
        std::fs::write(&path, fixture::udf(nodes)).expect("write fixture");
        let mut iso = File::open(&path).expect("open fixture");
        let listing = isofs::list(&mut iso).expect("list").expect("UDF listing");
        (iso, listing)
    }

    fn copy(iso: &mut File, listing: &IsoListing, root: &Path, md5: bool) -> Vec<CopiedFile> {
        let cancel = CancellationToken::new();
        let whole = winmedia::CopyPlan {
            split: None,
            total_bytes: listing.total_file_bytes(),
        };
        winmedia::copy_listing_with(
            iso,
            listing,
            &whole,
            root,
            &cancel,
            winmedia::CopyOptions { md5 },
            &mut |_, _| {},
        )
        .expect("copy")
        .0
    }

    fn windows_nodes() -> Vec<Node> {
        vec![
            Node::File("bootmgr", 1000),
            Node::Dir(
                "efi",
                vec![Node::Dir(
                    "boot",
                    vec![
                        Node::File("bootx64.efi", 4096),
                        Node::File("bootia32.efi", 2048),
                    ],
                )],
            ),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 70_000),
                    Node::File("install.wim", 200_000),
                ],
            ),
        ]
    }

    #[test]
    fn the_bundled_validators_are_the_pinned_upstream_binaries() {
        let digest = |bytes: &[u8]| crate::hex_lower(&sha2::Sha256::digest(bytes));
        let wanted = [
            (
                "ia32",
                "089190606ad0e16b58b208aa262533c941f11a9a27a48fade672efcca3a720c1",
            ),
            (
                "x64",
                "9b0b326ca3da0693fc99789f73e548c3dc69a2cd654bd7abcd1a92ba900878cc",
            ),
            (
                "arm",
                "10eadb8e80f446ebd62568f9275d6a328cfdc399ef8b2ee71857c3d2f7134f28",
            ),
            (
                "aa64",
                "799b64e8d32cbe5829b2f81c96a1a4936935da31df7ce70c0e6ae68ffdaf23bd",
            ),
            (
                "riscv64",
                "3e53e975fad71c7e30ac35bfc83ba5b31fad7e6d9deaaee14f77dab820ed2c7a",
            ),
            (
                "loongarch64",
                "0085afb9ca64ac5f922b21d541344b3ff140e13acf596041ff6ce7b7d71c229e",
            ),
        ];
        assert_eq!(LOADERS.len(), wanted.len());
        for ((arch, bytes), (name, sum)) in LOADERS.iter().zip(wanted) {
            assert_eq!(*arch, name);
            assert_eq!(digest(bytes), sum, "{arch}");
            // A UEFI application: MZ header.
            assert_eq!(&bytes[..2], b"MZ", "{arch}");
        }
    }

    #[test]
    fn a_list_is_rendered_like_upstream() {
        let entries = vec![
            ("bootmgr".to_owned(), md5_of(b"abc"), 3),
            ("sources/boot.wim".to_owned(), md5_of(b""), 0),
            (
                "efi/boot/bootx64_original.efi".to_owned(),
                md5_of(b"hello"),
                5,
            ),
        ];
        assert_eq!(
            render_list(&entries),
            "# md5sum_totalbytes = 0x8\n\
             900150983cd24fb0d6963f7d28e17f72  ./bootmgr\n\
             d41d8cd98f00b204e9800998ecf8427e  ./sources/boot.wim\n\
             5d41402abc4b2a76b9719d911017c592  ./efi/boot/bootx64_original.efi\n"
        );
        // Upstream writes no header when the files total nothing.
        assert_eq!(
            render_list(&[("empty".to_owned(), md5_of(b""), 0)]),
            "d41d8cd98f00b204e9800998ecf8427e  ./empty\n"
        );
    }

    #[test]
    fn planning_needs_a_loader_and_a_free_original_name() {
        let dir = TempDir::new("plan");
        let (_, listing) = image(&dir, windows_nodes());
        let planned = plan(&listing, None, false).expect("plan");
        assert_eq!(planned.archs, ["ia32", "x64"]);
        assert!(!planned.own_list);

        let (_, bare) = image(&dir, vec![Node::File("bootmgr", 10)]);
        let error = plan(&bare, None, false).expect_err("no loader").to_string();
        assert!(error.contains("UEFI boot loader"), "{error}");

        let (_, taken) = image(
            &dir,
            vec![Node::Dir(
                "efi",
                vec![Node::Dir(
                    "boot",
                    vec![
                        Node::File("bootx64.efi", 10),
                        Node::File("bootx64_original.efi", 10),
                    ],
                )],
            )],
        );
        assert!(plan(&taken, None, false).is_err());

        let (_, own) = image(
            &dir,
            vec![
                Node::File("md5sum.txt", 10),
                Node::Dir(
                    "EFI",
                    vec![Node::Dir("BOOT", vec![Node::File("BOOTAA64.EFI", 10)])],
                ),
            ],
        );
        let planned = plan(&own, None, false).expect("case-insensitive plan");
        assert_eq!(planned.archs, ["aa64"]);
        assert!(planned.own_list);
    }

    #[test]
    fn a_generated_list_covers_every_file_and_the_moved_loaders() {
        let dir = TempDir::new("generate");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let planned = plan(&listing, None, false).expect("plan");
        let mut log = Vec::new();
        finalize(&root, &planned, &mut copies, &mut |line| log.push(line)).expect("finalize");

        let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let lines: Vec<_> = text.lines().collect();
        // Header, then the files in the order the image lists them, with the
        // moved loaders under their new names; nothing else.
        assert_eq!(
            lines[0],
            format!("# md5sum_totalbytes = 0x{:x}", listing.total_file_bytes())
        );
        let names: Vec<_> = lines[1..]
            .iter()
            .map(|line| line.split_once("  ./").expect("md5sum line").1)
            .collect();
        assert_eq!(
            names,
            [
                "bootmgr",
                "efi/boot/bootx64_original.efi",
                "efi/boot/bootia32_original.efi",
                "sources/boot.wim",
                "sources/install.wim"
            ]
        );
        for line in &lines[1..] {
            let (sum, name) = line.split_once("  ./").expect("md5sum line");
            // Every sum is of the file now on the volume under that name.
            let bytes = std::fs::read(root.join(name)).expect("listed file exists");
            assert_eq!(sum, crate::hex_lower(&Md5::digest(&bytes)), "{name}");
        }
        // The validators are in the loaders' places, the originals beside them.
        assert_eq!(
            std::fs::read(root.join("efi/boot/bootx64.efi")).expect("validator"),
            LOADERS[1].1
        );
        assert_eq!(
            std::fs::read(root.join("efi/boot/bootia32.efi")).expect("validator"),
            LOADERS[0].1
        );
        assert_eq!(
            std::fs::metadata(root.join("efi/boot/bootx64_original.efi"))
                .expect("original")
                .len(),
            4096
        );
        assert!(log.iter().any(|line| line.contains("Created md5sum.txt")));
        // Verification still covers every file, validators and list included.
        let cancel = CancellationToken::new();
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
        assert_eq!(
            winmedia::copied_bytes(&copies),
            listing.total_file_bytes()
                + LOADERS[0].1.len() as u64
                + LOADERS[1].1.len() as u64
                + text.len() as u64
        );
    }

    #[test]
    fn the_list_is_what_upstream_writes_for_a_fixture() {
        // Sums from md5sum(1); the traversal is upstream's: a directory's
        // files come where the directory is, in directory order, and the
        // loader line says _original.efi.
        let dir = TempDir::new("upstream-fixture");
        let (mut iso, listing) = image(
            &dir,
            vec![
                Node::Bytes("alpha.txt", b"alpha".to_vec()),
                Node::Dir(
                    "efi",
                    vec![Node::Dir(
                        "boot",
                        vec![Node::Bytes("bootx64.efi", b"loader-x64".to_vec())],
                    )],
                ),
                Node::Dir(
                    "d",
                    vec![
                        Node::Bytes("x", b"xray".to_vec()),
                        Node::Dir("deep", vec![Node::Bytes("z", b"zulu".to_vec())]),
                        Node::Bytes("y", b"yankee".to_vec()),
                    ],
                ),
                Node::Bytes("bravo.txt", b"bravo".to_vec()),
            ],
        );
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |_| {},
        )
        .expect("finalize");
        assert_eq!(
            std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt"),
            "# md5sum_totalbytes = 0x22\n\
             2c1743a391305fbf367df8e4f069f9f9  ./alpha.txt\n\
             ccbf12b346a71b9afb4e11aa491da985  ./efi/boot/bootx64_original.efi\n\
             32599e5387251a477e16894dca7417bf  ./d/x\n\
             7ab2493176d187c505a837d3c5cf8af5  ./d/deep/z\n\
             8ce18893d7762bff7bff7f487716030a  ./d/y\n\
             fd9ab41e47a9ef4f6477a8a000bf404f  ./bravo.txt\n"
        );
    }

    #[test]
    fn customization_changes_reach_the_list_in_upstream_order() {
        let dir = TempDir::new("customize");
        let mut setup = vec![0u8; 0x200];
        setup[..2].copy_from_slice(b"MZ");
        setup[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        setup[0x80..0x84].copy_from_slice(b"PE\0\0");
        setup[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        let (mut iso, listing) = image(
            &dir,
            vec![
                Node::Bytes("setup.exe", setup.clone()),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4096)])],
                ),
                Node::Dir(
                    "sources",
                    vec![
                        Node::File("appraiserres.dll", 3000),
                        Node::File("install.wim", 5000),
                        Node::Bytes("setup.exe", vec![7; 100]),
                    ],
                ),
            ],
        );
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let answer = crate::unattend::answer_file(
            &rufust_helper_protocol::WindowsCustomization {
                bypass_requirements: true,
                ..Default::default()
            },
            rufust_image::windows::WindowsArch::Amd64,
            "en-US",
        );
        winmedia::apply_customization(&root, &answer, true, 26100, &mut copies, &mut |_| {})
            .expect("customize");
        finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |_| {},
        )
        .expect("finalize");

        let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let names: Vec<_> = text
            .lines()
            .skip(1)
            .map(|line| line.split_once("  ./").expect("md5sum line").1)
            .collect();
        // appraiserres.dll and setup.exe stay where the image has them (with
        // the placeholder's and the wrapper's sums); setup.dll comes last;
        // the backup and the answer file are not listed.
        assert_eq!(
            names,
            [
                "setup.exe",
                "efi/boot/bootx64_original.efi",
                "sources/appraiserres.dll",
                "sources/install.wim",
                "sources/setup.exe",
                "setup.dll"
            ],
            "no backup and no answer file"
        );
        let sum_of = |name: &str| {
            text.lines()
                .find(|line| line.ends_with(&format!("  ./{name}")))
                .map(|line| line[..32].to_owned())
                .expect("entry")
        };
        assert_eq!(
            sum_of("sources/appraiserres.dll"),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            sum_of("setup.exe"),
            crate::hex_lower(&Md5::digest(
                std::fs::read(root.join("setup.exe")).expect("wrapper")
            ))
        );
        assert_eq!(sum_of("setup.dll"), crate::hex_lower(&Md5::digest(&setup)));
        assert_ne!(sum_of("setup.exe"), sum_of("setup.dll"));
        // The unrelated sources/setup.exe keeps its own sum.
        assert_eq!(
            sum_of("sources/setup.exe"),
            crate::hex_lower(&Md5::digest([7u8; 100]))
        );
        // The total counts the placeholder as empty and the wrapper by size.
        let wrapper = std::fs::metadata(root.join("setup.exe"))
            .expect("wrapper")
            .len();
        let total = setup.len() as u64 + wrapper + 4096 + 5000 + 100;
        assert_eq!(
            text.lines().next(),
            Some(format!("# md5sum_totalbytes = 0x{total:x}").as_str())
        );
        let cancel = CancellationToken::new();
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn an_images_own_list_is_kept_with_its_loader_lines_renamed() {
        let dir = TempDir::new("own-list");
        let own = "\
            00000000000000000000000000000001  ./EFI/boot/bootx64.efi\r\n\
            00000000000000000000000000000002  ./casper/vmlinuz\r\n\
            00000000000000000000000000000003 *./EFI/boot/grubx64.efi\r\n\
            # a comment\r\n\
            00000000000000000000000000000004  ./EFI/boot/bootx64.efi.sig\r\n\
            00000000000000000000000000000005  ./missing\r\n";
        let (mut iso, listing) = image(
            &dir,
            vec![
                Node::Bytes("md5sum.txt", own.as_bytes().to_vec()),
                Node::Dir("casper", vec![Node::File("vmlinuz", 6000)]),
                Node::Dir(
                    "EFI",
                    vec![Node::Dir(
                        "boot",
                        vec![
                            Node::File("bootx64.efi", 4096),
                            Node::File("grubx64.efi", 8000),
                            Node::File("bootx64.efi.sig", 100),
                        ],
                    )],
                ),
            ],
        );
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let planned = plan(&listing, None, false).expect("plan");
        assert!(planned.own_list);
        // A step that rewrites a listed file after the copy.
        let at = copies
            .iter()
            .position(|copy| copy.path.ends_with("vmlinuz"))
            .expect("vmlinuz");
        let patched = vec![9u8; 6100];
        std::fs::write(&copies[at].path, &patched).expect("patch");
        copies[at].rewrite(&patched);
        let mut log = Vec::new();
        finalize(&root, &planned, &mut copies, &mut |line| log.push(line)).expect("finalize");

        let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("md5sum.txt");
        let total = 4096 + 6100 + 8000 + 100;
        assert_eq!(
            text,
            format!(
                "# md5sum_totalbytes = 0x{total:x}\n\
                 00000000000000000000000000000001  ./EFI/boot/bootx64_original.efi\r\n\
                 {}  ./casper/vmlinuz\r\n\
                 00000000000000000000000000000003 *./EFI/boot/grubx64.efi\r\n\
                 # a comment\r\n\
                 00000000000000000000000000000004  ./EFI/boot/bootx64.efi.sig\r\n\
                 00000000000000000000000000000005  ./missing\r\n",
                crate::hex_lower(&Md5::digest(&patched))
            )
        );
        assert!(log.iter().any(|line| line == "● casper/vmlinuz"));
        assert!(!log.iter().any(|line| line.contains("Created md5sum.txt")));
        let cancel = CancellationToken::new();
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn an_empty_own_list_leaves_the_media_as_copied() {
        let dir = TempDir::new("empty-list");
        let (mut iso, listing) = image(
            &dir,
            vec![
                Node::Bytes("md5sum.txt", Vec::new()),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4096)])],
                ),
            ],
        );
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let before = copies.len();
        let mut log = Vec::new();
        finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |line| log.push(line),
        )
        .expect("a warning, not a failure");
        assert!(
            log.iter().any(|line| line.contains("not installed")),
            "{log:?}"
        );
        // Upstream returns before touching anything: no validator, no rename.
        assert_eq!(copies.len(), before);
        assert!(root.join("efi/boot/bootx64.efi").is_file());
        assert!(!root.join("efi/boot/bootx64_original.efi").exists());
    }

    #[test]
    fn a_file_without_an_md5_cannot_be_listed() {
        let dir = TempDir::new("no-md5");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, false);
        let error = finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |_| {},
        )
        .expect_err("sums were not computed")
        .to_string();
        assert!(error.contains("MD5"), "{error}");
    }

    #[test]
    fn an_occupied_original_name_leaves_the_loader_alone() {
        let dir = TempDir::new("occupied");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let mut planned = plan(&listing, None, false).expect("plan");
        planned.archs = vec!["x64"];
        let original = std::fs::read(root.join("efi/boot/bootx64.efi")).expect("original");
        std::fs::create_dir(root.join("efi/boot/bootx64_original.efi")).expect("blocker");
        let error = finalize(&root, &planned, &mut copies, &mut |_| {})
            .expect_err("name is taken")
            .to_string();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(
            std::fs::read(root.join("efi/boot/bootx64.efi")).expect("untouched"),
            original
        );
    }

    #[test]
    fn a_validator_that_cannot_be_written_puts_the_original_back() {
        let dir = TempDir::new("undo");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let before = copies.len();
        let original = std::fs::read(root.join("efi/boot/bootx64.efi")).expect("original");
        let mut log = Vec::new();
        let error = install_loader(
            &root,
            "x64",
            LOADERS[1].1,
            &mut copies,
            &mut |line| log.push(line),
            &mut |_, _, _| Err(HelperError::Operation("disk full".into())),
        )
        .expect_err("the write fails")
        .to_string();
        assert!(error.contains("disk full"), "{error}");
        // Back where it was, under its own name, and still recorded there.
        assert_eq!(
            std::fs::read(root.join("efi/boot/bootx64.efi")).expect("restored"),
            original
        );
        assert!(!root.join("efi/boot/bootx64_original.efi").exists());
        assert_eq!(copies.len(), before);
        assert!(copies
            .iter()
            .any(|copy| copy.path == root.join("efi").join("boot").join("bootx64.efi")));
        let cancel = CancellationToken::new();
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
    }

    #[test]
    fn list_lines_are_parsed_like_md5sum_does() {
        assert_eq!(
            parse_line("d41d8cd98f00b204e9800998ecf8427e  ./a/b"),
            Some("a/b")
        );
        assert_eq!(
            parse_line("d41d8cd98f00b204e9800998ecf8427e *./a/b\r"),
            Some("a/b")
        );
        assert_eq!(
            parse_line("d41d8cd98f00b204e9800998ecf8427e  plain"),
            Some("plain")
        );
        assert_eq!(parse_line("# md5sum_totalbytes = 0x10"), None);
        assert_eq!(parse_line("d41d8cd98f00b204e9800998ecf8427z  ./a"), None);
        assert_eq!(parse_line(""), None);
        assert_eq!(
            moved_name("EFI/BOOT/BOOTX64.EFI"),
            "EFI/BOOT/BOOTX64_original.efi"
        );
        assert_eq!(
            moved_name("efi/boot/bootaa64.efi"),
            "efi/boot/bootaa64_original.efi"
        );
    }
}
