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
//!   UEFI loader to validate) or after a loader or the list could not be
//!   installed (every loader is put back first), rather than leaving media
//!   that claims validation and has none.
//! * An image's own `md5sum.txt` is made to describe the media: an
//!   `install.wim` the copy split is listed as its parts, and lines the
//!   validator would reject the whole list for are commented out. Lines that
//!   cannot pass at boot (a missing file, a sum the image does not match) are
//!   kept and logged; upstream says nothing about either.
//! * `md5sum.txt` is finalized whichever name the image's own sum list has;
//!   upstream finalizes `MD5SUMS` instead when that is what the image has.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use md5::{Digest as _, Md5};
use rufust_image::isofs::{IsoEntry, IsoListing};

use crate::windows_media::{self as winmedia, CopiedFile};
use crate::HelperError;

/// The list the validator reads, at the root of the volume.
pub(crate) const MD5SUM_NAME: &str = "md5sum.txt";

/// Upstream's `md5sum_totalbytes` header, which the validator uses to show
/// progress before it has read the list.
const TOTAL_BYTES_KEY: &str = "# md5sum_totalbytes = 0x";

/// Longest list upstream rewrites (`md5_size > 64 * MB`), and the longest the
/// validator reads (`HASH_FILE_SIZE_MAX`).
const MAX_LIST_BYTES: u64 = 64 * 1024 * 1024;

/// Most lines the validator reads (`HASH_FILE_LINES_MAX`). It starts the
/// original loader without checking anything when the list has more.
const MAX_LIST_LINES: usize = 100_000;

/// Longest path the validator reads, in bytes (`PATH_MAX`). One longer path
/// makes it reject the whole list.
const MAX_LISTED_PATH: usize = 512;

/// Syslinux's loader, which the engine writes before the copy in place of any
/// the image has, and patches after the list is final.
const PATCHED_LATER: &str = "ldlinux.sys";

/// How many file names one log line spells out.
const NAMES_LOGGED: usize = 10;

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
    /// The file the copy writes in parts, which an image's own list names
    /// whole.
    split: Option<Split>,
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
        split,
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

/// Writes a new file (a validator or the list) at a path, adding its record.
type FileWriter<'a> = dyn FnMut(&Path, &[u8], &mut Vec<CopiedFile>) -> Result<(), HelperError> + 'a;

/// A validator in the place of a loader, and how to undo it.
struct InstalledLoader {
    original: PathBuf,
    moved: PathBuf,
    validator: PathBuf,
}

impl InstalledLoader {
    /// Remove the validator, whole or partly written, and give the media's
    /// own loader its name back.
    fn undo(&self) -> std::io::Result<()> {
        // Not left to the rename: where names are case sensitive, the
        // validator need not be at the original's path.
        match std::fs::remove_file(&self.validator) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        std::fs::rename(&self.moved, &self.original)
    }
}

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
    write: &mut FileWriter<'_>,
) -> Result<InstalledLoader, HelperError> {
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
    let loader = InstalledLoader {
        moved: original.with_file_name(original_name(arch)),
        validator: original.with_file_name(format!("boot{arch}.efi")),
        original,
    };
    let taken = |path: &Path| {
        HelperError::Operation(format!("{} already exists on the media", path.display()))
    };
    if std::fs::symlink_metadata(&loader.moved).is_ok() {
        return Err(taken(&loader.moved));
    }
    std::fs::rename(&loader.original, &loader.moved).map_err(|error| {
        HelperError::Operation(format!(
            "could not rename {wanted} to its original name: {error}"
        ))
    })?;
    let shown = |path: &Path| relative(root, path).unwrap_or_else(|| path.display().to_string());
    // Another file by that name, in another case: not ours to remove.
    if std::fs::symlink_metadata(&loader.validator).is_ok() {
        let error = taken(&loader.validator);
        return Err(match std::fs::rename(&loader.moved, &loader.original) {
            Ok(()) => error,
            Err(undo) => HelperError::Operation(format!(
                "{error}; the original loader could not be put back: {undo}"
            )),
        });
    }
    log(format!(
        "Renamed: {} → {}",
        shown(&loader.original),
        shown(&loader.moved)
    ));
    let mut added = Vec::new();
    if let Err(error) = write(&loader.validator, bytes, &mut added) {
        // Put the media's own loader back: a missing validator is better
        // than a renamed loader nothing starts.
        return Err(HelperError::Operation(format!(
            "could not write the validation bootloader {}: {error}{}",
            shown(&loader.validator),
            match loader.undo() {
                Ok(()) => String::new(),
                Err(undo) => format!("; the original loader could not be put back: {undo}"),
            }
        )));
    }
    copies[target].path = loader.moved.clone();
    copies[target].list_as = copies[target].list_as.as_deref().map(moved_name);
    copies.extend(added);
    log(format!(
        "Created: {} ({} bytes)",
        shown(&loader.validator),
        bytes.len()
    ));
    Ok(loader)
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
/// the loaders moved), then whatever a later step listed after them. The
/// second list is the files the validator has no way to read the name of.
fn generated_entries(
    copies: &[CopiedFile],
    ranks: &[usize],
) -> Result<(Vec<ListEntry>, Vec<String>), HelperError> {
    let mut listed: Vec<(usize, usize, &CopiedFile)> = copies
        .iter()
        .enumerate()
        .filter(|(_, copy)| copy.list_as.is_some())
        .map(|(index, copy)| (ranks.get(index).copied().unwrap_or(usize::MAX), index, copy))
        .collect();
    // Records with no place in the image keep the order they were added in.
    listed.sort_by_key(|(rank, index, _)| (*rank, *index));
    let (mut entries, mut unlistable) = (Vec::with_capacity(listed.len()), Vec::new());
    for (_, _, copy) in listed {
        let name = copy.list_as.as_deref().unwrap_or_default();
        if is_listable(format!("./{name}").as_bytes()) {
            entries.push((name.to_owned(), md5_for_list(copy, name)?, copy.size));
        } else {
            unlistable.push(name.to_owned());
        }
    }
    Ok((entries, unlistable))
}

/// A line of a generated list: the path, its MD5, and the file's size.
type ListEntry = (String, [u8; 16], u64);

/// The sum a list gives `copy`, which the copy took when it was asked to.
fn md5_for_list(copy: &CopiedFile, name: &str) -> Result<[u8; 16], HelperError> {
    copy.md5.ok_or_else(|| {
        HelperError::Operation(format!(
            "{name} was copied without an MD5 sum; media validation cannot list it"
        ))
    })
}

/// Whether the validator accepts `path`, as a line writes it. It gives up on
/// the whole list at the first one it does not.
fn is_listable(path: &[u8]) -> bool {
    !path.is_empty() && path.len() <= MAX_LISTED_PATH && path.iter().all(|byte| *byte >= b' ')
}

/// A new `md5sum.txt`, byte for byte what upstream writes: a
/// `# md5sum_totalbytes` header (when the files total anything), then one
/// `<md5>  ./<path>` line per file.
fn render_list(entries: &[ListEntry]) -> String {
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

/// What the validator makes of one line of a list, without its line break.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// Nothing but blanks, or a comment other than the total.
    Ignored,
    /// The `md5sum_totalbytes` header. The validator runs the digits of two
    /// of them together, so a list must have one at most.
    Total,
    /// A sum at `hash..hash + 32`, and the path (after any `./`) to the end.
    Entry { hash: usize, path: usize },
    /// The validator rejects the whole list for this line, and then starts
    /// the original loader without having checked anything.
    Malformed,
}

/// Read a line as the validator's `Parse` (uefi-md5sum, parse.c) does.
fn parse_line(line: &[u8]) -> Line {
    let control = |byte: &u8| *byte < b' ' && *byte != b'\t';
    if line.iter().any(control) {
        return Line::Malformed;
    }
    let blank = |byte: &u8| matches!(*byte, b' ' | b'\t');
    // Blanks and anything that is not ASCII (a byte order mark) may lead.
    let Some(start) = line.iter().position(|byte| !blank(byte) && *byte < 0x80) else {
        return Line::Ignored;
    };
    if line[start] == b'#' {
        let comment = line[start + 1..].trim_ascii_start();
        return if comment.starts_with(b"md5sum_totalbytes") {
            Line::Total
        } else {
            Line::Ignored
        };
    }
    let after = start + 32;
    if line.len() <= after
        || !line[start..after].iter().all(u8::is_ascii_hexdigit)
        || !blank(&line[after])
    {
        return Line::Malformed;
    }
    let Some(skipped) = line[after..].iter().position(|byte| !blank(byte)) else {
        return Line::Malformed;
    };
    let mut path = after + skipped;
    if line[path] == b'*' {
        path += 1;
    }
    if !is_listable(&line[path..]) {
        return Line::Malformed;
    }
    if line[path..].starts_with(b"./") {
        path += 2;
    }
    Line::Entry { hash: start, path }
}

/// The lines of a list with their line breaks, which the validator takes in
/// any of the three styles.
fn split_lines(text: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .iter()
            .position(|byte| matches!(byte, b'\r' | b'\n'))
            .unwrap_or(rest.len());
        let ending = match &rest[end..] {
            [b'\r', b'\n', ..] => 2,
            [] => 0,
            _ => 1,
        };
        let (line, after) = rest.split_at(end + ending);
        rest = after;
        Some(line.split_at(end))
    })
}

/// How files are compared with the names a list gives them: from the volume
/// root, whatever the case, as the validator's file systems look them up.
fn lookup_key(path: &str) -> String {
    path.split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

/// An image's own list, brought up to date with the media, and what the log
/// should say about it.
#[derive(Debug, Default)]
struct ListUpdate {
    text: Vec<u8>,
    /// Files whose sums were refreshed or added.
    updated: Vec<String>,
    /// Entries taken out: they name a file whose sum cannot be given.
    removed: Vec<String>,
    /// Lines the validator would reject the list for, now comments.
    disabled: usize,
    /// Entries that name no file the copy made. Kept: the validator reports
    /// them.
    missing: Vec<String>,
    /// Entries whose sum the image's own file does not have. Kept likewise.
    mismatched: Vec<String>,
}

/// `UpdateMD5Sum`'s list edits for an image that ships its own `md5sum.txt`:
/// refresh the sum of every listed file a later step rewrote, point the loader
/// lines at `_original.efi`, and put the total in front. Beyond upstream, a
/// listed file the copy `split` becomes its parts, and what the validator
/// would reject the list for is commented out. `added` are the image files
/// that stand under a name the image does not have, which are listed last.
fn update_list(
    text: &[u8],
    root: &Path,
    archs: &[&str],
    split: Option<&Split>,
    added: &[&CopiedFile],
    copies: &[CopiedFile],
) -> Result<ListUpdate, HelperError> {
    let mut by_path = HashMap::new();
    for copy in copies {
        if let Some(path) = relative(root, &copy.path) {
            by_path.insert(lookup_key(&path), copy);
        }
    }
    let split = split.map(|(whole, parts)| (lookup_key(whole), parts));
    let mut update = ListUpdate::default();
    let mut total = 0u64;
    let mut seen = HashSet::new();
    let mut line_break: &[u8] = b"";
    let mut out = Vec::with_capacity(text.len() + 256);
    for (line, ending) in split_lines(text) {
        if line_break.is_empty() {
            line_break = ending;
        }
        let (hash, path) = match parse_line(line) {
            Line::Ignored => {
                out.extend_from_slice(line);
                out.extend_from_slice(ending);
                continue;
            }
            Line::Total => continue,
            Line::Malformed => {
                update.disabled += 1;
                out.extend_from_slice(b"# ");
                out.extend(line.iter().map(|byte| match byte {
                    0..=0x1f => b'?',
                    _ => *byte,
                }));
                out.extend_from_slice(ending);
                continue;
            }
            Line::Entry { hash, path } => (hash, path),
        };
        let mut listed = String::from_utf8_lossy(&line[path..]).into_owned();
        let mut body = line.to_vec();
        // A split file's parts stand in its place.
        if let Some((_, parts)) = split
            .as_ref()
            .filter(|(whole, _)| *whole == lookup_key(&listed))
        {
            // The preflight line budget reserves one set of parts, even
            // when the image lists the same WIM under several spellings.
            if !seen.insert(lookup_key(&listed)) {
                continue;
            }
            for part in *parts {
                let copy = by_path.get(&lookup_key(part)).ok_or_else(|| {
                    HelperError::Operation(format!("{part} was not copied to the media"))
                })?;
                out.extend_from_slice(&line[..hash]);
                out.extend_from_slice(hex(&md5_for_list(copy, part)?).as_bytes());
                out.extend_from_slice(&line[hash + 32..path]);
                out.extend_from_slice(part.as_bytes());
                // Between parts even when the list ends without a break.
                out.extend_from_slice(if ending.is_empty() { b"\n" } else { ending });
                total = total.saturating_add(copy.size);
                seen.insert(lookup_key(part));
                update.updated.push(part.clone());
            }
            continue;
        }
        // Loader lines next, so the lookup below finds the moved file.
        if archs
            .iter()
            .any(|arch| lookup_key(&listed) == loader_path(arch))
        {
            listed = moved_name(&listed);
            body.truncate(path);
            body.extend_from_slice(listed.as_bytes());
        }
        let key = lookup_key(&listed);
        match by_path.get(&key) {
            // No list can have its own sum.
            _ if key == MD5SUM_NAME => {
                update.removed.push(listed);
                continue;
            }
            None if key == PATCHED_LATER && root.join(PATCHED_LATER).is_file() => {
                update.removed.push(listed);
                continue;
            }
            None => update.missing.push(listed),
            Some(copy) => {
                total = total.saturating_add(copy.size);
                let md5 = md5_for_list(copy, &listed)?;
                if !copy.from_image {
                    // Only files Rufust wrote or rewrote change; the image's
                    // own sums are left as the image has them.
                    body[hash..hash + 32].copy_from_slice(hex(&md5).as_bytes());
                    update.updated.push(listed);
                } else if !body[hash..hash + 32].eq_ignore_ascii_case(hex(&md5).as_bytes()) {
                    update.mismatched.push(listed);
                }
            }
        }
        seen.insert(key);
        out.extend_from_slice(&body);
        out.extend_from_slice(ending);
    }
    if line_break.is_empty() {
        line_break = b"\n";
    }
    for copy in added {
        let name = copy.list_as.as_deref().unwrap_or_default();
        if seen.contains(&lookup_key(name)) {
            continue;
        }
        if !out.is_empty() && !out.ends_with(b"\n") && !out.ends_with(b"\r") {
            out.extend_from_slice(line_break);
        }
        out.extend_from_slice(format!("{}  ./{name}", hex(&md5_for_list(copy, name)?)).as_bytes());
        out.extend_from_slice(line_break);
        total = total.saturating_add(copy.size);
        update.updated.push(name.to_owned());
    }
    if total != 0 {
        update.text = format!("{TOTAL_BYTES_KEY}{total:x}\n").into_bytes();
    }
    update.text.extend_from_slice(&out);
    Ok(update)
}

/// The first few of `names`, and how many more there are.
fn name_some(names: &[String]) -> String {
    let shown = names
        .iter()
        .take(NAMES_LOGGED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().saturating_sub(NAMES_LOGGED) {
        0 => shown,
        more => format!("{shown}, and {more} more"),
    }
}

impl ListUpdate {
    /// Say what changed and what the validator will find at boot.
    fn report(&self, log: &mut dyn FnMut(String)) {
        if !self.updated.is_empty() {
            log(format!("Updating {MD5SUM_NAME}:"));
            for name in &self.updated {
                log(format!("● {name}"));
            }
        }
        if !self.removed.is_empty() {
            log(format!(
                "WARNING: not validated at boot, as {MD5SUM_NAME} cannot hold their final sums: {}",
                name_some(&self.removed)
            ));
        }
        if self.disabled != 0 {
            log(format!(
                "WARNING: commented out invalid lines of the image's {MD5SUM_NAME} ({}); the \
                 validator would have rejected the whole list",
                self.disabled
            ));
        }
        if !self.missing.is_empty() {
            log(format!(
                "WARNING: the image's {MD5SUM_NAME} lists files the image does not have ({}); the \
                 validator will report them at boot: {}",
                self.missing.len(),
                name_some(&self.missing)
            ));
        }
        if !self.mismatched.is_empty() {
            log(format!(
                "WARNING: files differ from the image's own {MD5SUM_NAME} ({}): the image may be \
                 damaged, or was changed after it was listed; the validator will report them at \
                 boot: {}",
                self.mismatched.len(),
                name_some(&self.mismatched)
            ));
        }
    }
}

/// Finish validation once every file is on the volume mounted at `root`:
/// move the media's UEFI loaders aside, put the validators in their place, and
/// write the list they read. `copies` must describe the final bytes of every
/// file, and every image file must carry its MD5 (the copy was asked for it).
///
/// When anything fails, every loader is put back, `copies` is as it was, and
/// no list of Rufust's is left behind.
pub(crate) fn finalize(
    root: &Path,
    plan: &Plan,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
) -> Result<(), HelperError> {
    finalize_with(root, plan, copies, log, &mut |path, bytes, records| {
        write_new(root, path, bytes, records)
    })
}

fn finalize_with(
    root: &Path,
    plan: &Plan,
    copies: &mut Vec<CopiedFile>,
    log: &mut dyn FnMut(String),
    write: &mut FileWriter<'_>,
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
    let own = match existing {
        Some(at) => Some((at, read_own_list(&copies[at])?)),
        None => None,
    };
    // Upstream leaves the media alone when the image's own list is empty or
    // implausibly large (md5_size == 0 || md5_size > 64 MB). The same goes for
    // any list the validator would not read: it would say so, or nothing at
    // all, and start the media unchecked.
    let unusable = match &own {
        Some((_, None)) => Some("is empty or too large to use"),
        Some((_, Some(text))) => {
            let parts = plan.split.as_ref().map_or(0, |(_, parts)| parts.len());
            let (mut lines, mut entries) = (parts + 1, 0);
            for (line, _) in split_lines(text) {
                lines += 1;
                if lines + 2 > MAX_LIST_LINES {
                    break;
                }
                if let Line::Entry { path, .. } = parse_line(line) {
                    let key = lookup_key(&String::from_utf8_lossy(&line[path..]));
                    if key != MD5SUM_NAME
                        && !(key == PATCHED_LATER && root.join(PATCHED_LATER).is_file())
                    {
                        entries += 1;
                    }
                }
            }
            if lines + 2 > MAX_LIST_LINES {
                Some("has too many lines for the validator")
            } else {
                (entries == 0).then_some("has no line the validator can read")
            }
        }
        None => {
            let listed = copies.iter().filter(|copy| copy.list_as.is_some()).count();
            (listed + 2 > MAX_LIST_LINES).then_some("would have too many lines for the validator")
        }
    };
    if let Some(why) = unusable {
        log(format!(
            "WARNING: {} {MD5SUM_NAME} {why}; runtime UEFI media validation is not installed",
            if plan.own_list { "the image's" } else { "the" }
        ));
        return Ok(());
    }

    let before = copies.clone();
    let mut installed = Vec::new();
    let result = install(
        root,
        plan,
        own.and_then(|(at, text)| Some((at, text?))),
        copies,
        &mut installed,
        log,
        write,
    );
    let Err(error) = result else {
        return Ok(());
    };
    *copies = before;
    let mut stuck = Vec::new();
    for loader in installed.iter().rev() {
        match loader.undo() {
            Ok(()) => log(format!(
                "Put back: {}",
                relative(root, &loader.original).unwrap_or_default()
            )),
            Err(undo) => stuck.push(format!(
                "{} could not be put back: {undo}",
                loader.original.display()
            )),
        }
    }
    if stuck.is_empty() {
        Err(error)
    } else {
        Err(HelperError::Operation(format!(
            "{error}; {}",
            stuck.join("; ")
        )))
    }
}

/// The image's own list as it was copied, or `None` when its size alone makes
/// it unusable.
fn read_own_list(record: &CopiedFile) -> Result<Option<Vec<u8>>, HelperError> {
    if record.size == 0 || record.size > MAX_LIST_BYTES {
        return Ok(None);
    }
    let bytes = std::fs::read(&record.path)?;
    let digest: [u8; 32] = sha2::Sha256::digest(&bytes).into();
    if digest != record.sha256 {
        return Err(HelperError::Operation(format!(
            "{MD5SUM_NAME} on the media is not what was copied"
        )));
    }
    Ok(Some(bytes))
}

/// Move the loaders, then write the list: `own` is the place and the text of
/// the image's. The loaders in `installed` are the caller's to put back when
/// this fails.
fn install(
    root: &Path,
    plan: &Plan,
    own: Option<(usize, Vec<u8>)>,
    copies: &mut Vec<CopiedFile>,
    installed: &mut Vec<InstalledLoader>,
    log: &mut dyn FnMut(String),
    write: &mut FileWriter<'_>,
) -> Result<(), HelperError> {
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
    let mut archs = Vec::new();
    for (arch, bytes) in LOADERS {
        if has_record(root, &loader_path(arch), copies) {
            installed.push(install_loader(root, arch, bytes, copies, log, write)?);
            archs.push(*arch);
        }
    }
    if installed.is_empty() {
        return Err(HelperError::Operation(
            "runtime UEFI media validation needs a UEFI boot loader (efi/boot/boot<arch>.efi) \
             on the media; it has none Rufust can validate"
                .into(),
        ));
    }
    let Some((at, text)) = own else {
        let (entries, unlistable) = generated_entries(copies, &ranks)?;
        if !unlistable.is_empty() {
            log(format!(
                "WARNING: not validated at boot, as the validator cannot read their names: {}",
                name_some(&unlistable)
            ));
        }
        let text = render_list(&entries);
        let path = winmedia::destination(root, MD5SUM_NAME)?;
        write_or_remove(&path, text.as_bytes(), copies, write)?;
        log(format!("Created {MD5SUM_NAME} ({} bytes)", text.len()));
        return Ok(());
    };
    // The image's own files under names it does not have (setup.dll behind the
    // Setup wrapper), which upstream adds to the list too.
    let added: Vec<&CopiedFile> = copies
        .iter()
        .zip(&ranks)
        .filter(|(copy, rank)| copy.from_image && copy.list_as.is_some() && **rank == usize::MAX)
        .map(|(copy, _)| copy)
        .collect();
    let update = update_list(&text, root, &archs, plan.split.as_ref(), &added, copies)?;
    update.report(log);
    rewrite_list(&mut copies[at], &update.text, write)?;
    log(format!(
        "Updated {MD5SUM_NAME} ({} bytes)",
        update.text.len()
    ));
    Ok(())
}

/// Write a new file, leaving nothing of it when that fails. A file that was
/// already there is refused and stays.
fn write_or_remove(
    path: &Path,
    bytes: &[u8],
    records: &mut Vec<CopiedFile>,
    write: &mut FileWriter<'_>,
) -> Result<(), HelperError> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(HelperError::Operation(format!(
            "{} already exists on the media",
            path.display()
        )));
    }
    write(path, bytes, records).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Replace the content of the already copied list, keeping its place. The new
/// one is written beside it and renamed over it, so that a failure leaves the
/// image's list whole.
fn rewrite_list(
    record: &mut CopiedFile,
    bytes: &[u8],
    write: &mut FileWriter<'_>,
) -> Result<(), HelperError> {
    let staged = record
        .path
        .with_file_name(format!("{MD5SUM_NAME}.rufust-new"));
    write_or_remove(&staged, bytes, &mut Vec::new(), write)?;
    if let Err(error) = std::fs::rename(&staged, &record.path) {
        let _ = std::fs::remove_file(&staged);
        return Err(HelperError::Operation(format!(
            "could not replace {MD5SUM_NAME}: {error}"
        )));
    }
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
        // What will fail at boot is kept, and said: the file the image does
        // not have, and the three whose made-up sums are not theirs.
        assert!(
            log.iter()
                .any(|line| line.contains("does not have (1)") && line.ends_with(": missing")),
            "{log:?}"
        );
        assert!(
            log.iter().any(|line| line.contains("own md5sum.txt (3)")
                && line.ends_with(
                    ": EFI/boot/bootx64_original.efi, EFI/boot/grubx64.efi, EFI/boot/bootx64.efi.sig"
                )),
            "{log:?}"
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
        let error = match install_loader(
            &root,
            "x64",
            LOADERS[1].1,
            &mut copies,
            &mut |line| log.push(line),
            // Some of the validator reaches the volume first.
            &mut |path, bytes, _| {
                std::fs::write(path, &bytes[..1000])?;
                Err(HelperError::Operation("disk full".into()))
            },
        ) {
            Ok(_) => panic!("the write fails"),
            Err(error) => error.to_string(),
        };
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

    /// Every entry of a list as the validator reads it: no line it rejects, one
    /// total at most, and the sum of each file that is on the volume.
    fn validated(root: &Path) -> Vec<String> {
        let text = std::fs::read(root.join("md5sum.txt")).expect("md5sum.txt");
        let (mut totals, mut listed, mut size) = (Vec::new(), Vec::new(), 0);
        for (line, _) in split_lines(&text) {
            match parse_line(line) {
                Line::Ignored => {}
                Line::Total => totals.push(String::from_utf8(line.to_vec()).expect("total")),
                Line::Entry { hash, path } => {
                    let name = std::str::from_utf8(&line[path..]).expect("name");
                    let bytes = std::fs::read(root.join(name)).expect("listed file exists");
                    assert_eq!(&line[hash..hash + 32], hex(&md5_of(&bytes)).as_bytes());
                    size += bytes.len();
                    listed.push(name.to_owned());
                }
                Line::Malformed => panic!("{}", String::from_utf8_lossy(line)),
            }
        }
        assert_eq!(totals, [format!("{TOTAL_BYTES_KEY}{size:x}")]);
        listed
    }

    /// The sum `md5sum(1)` would give a fixture file of `size` bytes.
    fn fixture_sum(size: u64) -> String {
        hex(&md5_of(
            &(0..size).map(fixture::pattern).collect::<Vec<_>>(),
        ))
    }

    /// Windows media on FAT32 whose `install.wim` is split, through the same
    /// steps as the engines: planned, copied, and validated.
    fn split_media(dir: &TempDir, own: Option<&dyn Fn(&str) -> String>) -> (PathBuf, Vec<String>) {
        use winmedia::tests::{assert_parts_rebuild, split_fixture_wim, SMALL_SPLIT};

        let wim = split_fixture_wim();
        let mut nodes = vec![
            Node::File("bootmgr", 1000),
            Node::Dir(
                "sources",
                vec![
                    Node::File("boot.wim", 5000),
                    Node::Bytes("install.wim", wim.bytes.clone()),
                ],
            ),
            Node::Dir(
                "efi",
                vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4096)])],
            ),
        ];
        if let Some(own) = own {
            let text = own(&hex(&md5_of(&wim.bytes)));
            nodes.push(Node::Bytes("md5sum.txt", text.into_bytes()));
        }
        let (mut iso, listing) = image(dir, nodes);
        winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(Some(SMALL_SPLIT)));
        let copy_plan = winmedia::plan_copy(
            &mut iso,
            &listing,
            rufust_core::plan::FileSystem::Fat32,
            4096,
            1 << 30,
        );
        winmedia::TEST_SPLIT_LIMITS.with(|limits| limits.set(None));
        let copy_plan = copy_plan.expect("copy plan");
        let mut log = Vec::new();
        let planned =
            crate::engine::plan_validation(&listing, copy_plan.split.as_ref(), false, &mut |_| {})
                .expect("validation plan");
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let cancel = CancellationToken::new();
        let (mut copies, _) = winmedia::copy_listing_with(
            &mut iso,
            &listing,
            &copy_plan,
            &root,
            &cancel,
            winmedia::CopyOptions { md5: true },
            &mut |_, _| {},
        )
        .expect("copy");
        finalize(&root, &planned, &mut copies, &mut |line| log.push(line)).expect("finalize");
        winmedia::verify_copies(&copies, &root, &root, &cancel, &mut |_| {}).expect("verify");
        let split = copy_plan.split.expect("split");
        let parts: Vec<_> = (0..split.plan.part_count())
            .map(|index| std::fs::read(root.join(split.part_path(index))).expect("part"))
            .collect();
        assert!(parts.len() >= 4);
        assert_parts_rebuild(&parts, &wim);
        assert!(!root.join("sources/install.wim").exists());
        (root, log)
    }

    fn part_names(root: &Path) -> Vec<String> {
        (1..)
            .map(|number| {
                format!(
                    "sources/{}",
                    rufust_image::wim_split::part_name("install", number)
                )
            })
            .take_while(|name| root.join(name).is_file())
            .collect()
    }

    #[test]
    fn a_generated_list_has_the_parts_of_a_split_install_wim() {
        let dir = TempDir::new("split-generated");
        let (root, log) = split_media(&dir, None);
        let mut wanted = vec!["bootmgr".to_owned(), "sources/boot.wim".to_owned()];
        wanted.extend(part_names(&root));
        wanted.push("efi/boot/bootx64_original.efi".to_owned());
        assert_eq!(validated(&root), wanted);
        assert!(!log.iter().any(|line| line.contains("WARNING")), "{log:?}");
    }

    #[test]
    fn an_images_own_list_gets_the_parts_of_a_split_install_wim() {
        let dir = TempDir::new("split-own");
        // As Rufus or Rufust leave a list, so with a total of its own, and
        // with the split file last and no line break after it.
        let own = |wim: &str| {
            format!(
                "# md5sum_totalbytes = 0x1234\r\n\
                 {}  ./bootmgr\r\n\
                 {} *EFI/BOOT/BOOTX64.EFI\r\n\
                 {}  ./sources/boot.wim\r\n\
                 {wim}  ./sources/install.wim\r\n\
                 {wim}  ./Sources/Install.WIM",
                fixture_sum(1000),
                fixture_sum(4096),
                fixture_sum(5000).to_uppercase(),
            )
        };
        let (root, log) = split_media(&dir, Some(&own));
        // Names as the list has them; compare without their case, and read the
        // files by the names on the volume.
        let text = std::fs::read_to_string(root.join("md5sum.txt")).expect("list");
        assert!(
            text.contains(" *EFI/BOOT/BOOTX64_original.efi\r\n"),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("install.wim"), "{text}");
        assert_eq!(text.matches("md5sum_totalbytes").count(), 1, "{text}");
        let parts = part_names(&root);
        let listed: Vec<_> = split_lines(text.as_bytes())
            .filter_map(|(line, _)| match parse_line(line) {
                Line::Entry { hash, path } => Some((
                    String::from_utf8_lossy(&line[hash..hash + 32]).to_lowercase(),
                    String::from_utf8_lossy(&line[path..]).into_owned(),
                )),
                Line::Malformed => panic!("{text}"),
                _ => None,
            })
            .collect();
        assert_eq!(
            listed[3..]
                .iter()
                .map(|(_, name)| name.clone())
                .collect::<Vec<_>>(),
            parts
        );
        let mut total = 1000 + 4096 + 5000;
        for (sum, name) in &listed[3..] {
            let bytes = std::fs::read(root.join(name)).expect("part");
            assert_eq!(*sum, hex(&md5_of(&bytes)), "{name}");
            total += bytes.len();
        }
        assert!(
            text.starts_with(&format!("# md5sum_totalbytes = 0x{total:x}\n")),
            "{text}"
        );
        for part in &parts {
            assert!(log.iter().any(|line| *line == format!("● {part}")));
        }
        assert!(!log.iter().any(|line| line.contains("WARNING")), "{log:?}");
    }

    /// A Linux image with its own list, finalized after `change`.
    fn own_list_media(
        dir: &TempDir,
        list: Vec<u8>,
        change: &mut dyn FnMut(&Path, &mut Vec<CopiedFile>),
    ) -> (PathBuf, Vec<String>, Vec<CopiedFile>) {
        let (mut iso, listing) = image(
            dir,
            vec![
                Node::File("setup.exe", 700),
                Node::Dir("casper", vec![Node::File("vmlinuz", 6000)]),
                Node::Dir(
                    "efi",
                    vec![Node::Dir("boot", vec![Node::File("bootx64.efi", 4096)])],
                ),
                Node::Bytes("md5sum.txt", list),
            ],
        );
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        change(&root, &mut copies);
        let mut log = Vec::new();
        finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |line| log.push(line),
        )
        .expect("finalize");
        winmedia::verify_copies(
            &copies,
            &root,
            &root,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .expect("verify");
        (root, log, copies)
    }

    #[test]
    fn a_sound_linux_list_passes_without_a_warning() {
        let dir = TempDir::new("sound");
        let list = format!(
            "{}  ./casper/vmlinuz\n{}  ./efi/boot/bootx64.efi\n",
            fixture_sum(6000),
            fixture_sum(4096)
        );
        let (root, log, _) = own_list_media(&dir, list.into_bytes(), &mut |_, _| {});
        // setup.exe was not in the image's list, and is not put there.
        assert_eq!(
            validated(&root),
            ["casper/vmlinuz", "efi/boot/bootx64_original.efi"]
        );
        assert!(!log.iter().any(|line| line.contains("WARNING")), "{log:?}");
    }

    #[test]
    fn lines_the_validator_would_reject_the_list_for_become_comments() {
        let dir = TempDir::new("malformed");
        let mut list = b"\xef\xbb\xbf".to_vec();
        list.extend_from_slice(
            format!(
                "{vmlinuz}  ./casper/vmlinuz\n\
                 MD5 (casper/vmlinuz) = {vmlinuz}\n\
                 \n\
                 {loader} efi/boot/bootx64.efi\r\n\
                 {loader}  ./bell\x07\n\
                 {loader}  ./{long}\n\
                 {loader}  ./md5sum.txt\n\
                 {loader}  ./ldlinux.sys\n\
                 {loader}",
                vmlinuz = fixture_sum(6000),
                loader = fixture_sum(4096),
                long = "x".repeat(MAX_LISTED_PATH),
            )
            .as_bytes(),
        );
        let (root, log, _) = own_list_media(&dir, list, &mut |root, _| {
            std::fs::write(root.join("ldlinux.sys"), b"not patched yet").expect("ldlinux.sys");
        });
        assert_eq!(
            validated(&root),
            ["casper/vmlinuz", "efi/boot/bootx64_original.efi"]
        );
        let text = std::fs::read(root.join("md5sum.txt")).expect("list");
        let text = String::from_utf8_lossy(&text);
        // Nothing that was commented out is lost.
        assert!(text.contains("\n# MD5 (casper/vmlinuz) = "), "{text}");
        assert!(text.contains("./bell?\n"), "{text}");
        assert!(
            log.iter()
                .any(|line| line.contains("invalid lines of the image's md5sum.txt (4)")),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line.ends_with("final sums: md5sum.txt, ldlinux.sys")),
            "{log:?}"
        );
    }

    #[test]
    fn a_list_the_validator_cannot_read_leaves_the_media_as_copied() {
        for (name, list, why) in [
            (
                "self-only",
                format!("{}  ./md5sum.txt\n", fixture_sum(6000)),
                "no line the validator can read",
            ),
            (
                "bsd",
                format!("MD5 (casper/vmlinuz) = {}\n", fixture_sum(6000)),
                "no line the validator can read",
            ),
            (
                "long",
                format!("{}  ./casper/vmlinuz\n", fixture_sum(6000)) + &"\n".repeat(MAX_LIST_LINES),
                "too many lines",
            ),
        ] {
            let dir = TempDir::new(name);
            let (root, log, _) = own_list_media(&dir, list.clone().into_bytes(), &mut |_, _| {});
            assert!(
                log.iter()
                    .any(|line| line.contains(why) && line.contains("not installed")),
                "{log:?}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("md5sum.txt")).expect("list"),
                list
            );
            assert!(!root.join("efi/boot/bootx64_original.efi").exists());
        }
    }

    #[test]
    fn a_listed_file_that_moved_aside_is_listed_where_it_is() {
        let dir = TempDir::new("displaced");
        let list = format!(
            "{}  ./setup.exe\n{}  ./casper/vmlinuz",
            fixture_sum(700),
            fixture_sum(6000)
        );
        let (root, _, _) = own_list_media(&dir, list.into_bytes(), &mut |root, copies| {
            // As the Setup wrapper goes in: setup.exe becomes setup.dll.
            std::fs::rename(root.join("setup.exe"), root.join("setup.dll")).expect("rename");
            let setup = copies
                .iter_mut()
                .find(|copy| copy.path.ends_with("setup.exe"))
                .expect("setup.exe");
            setup.path = root.join("setup.dll");
            setup.list_as = Some("setup.dll".into());
            winmedia::add_file(root, "setup.exe", b"wrapper", copies).expect("wrapper");
        });
        assert_eq!(
            validated(&root),
            ["setup.exe", "casper/vmlinuz", "setup.dll"]
        );
    }

    /// Every file under `root` with its content.
    fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let (mut pending, mut files) = (vec![root.to_owned()], Vec::new());
        while let Some(directory) = pending.pop() {
            for entry in std::fs::read_dir(directory).expect("directory") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let bytes = std::fs::read(&path).expect("file");
                    files.push((path, bytes));
                }
            }
        }
        files.sort();
        files
    }

    /// Finalize media of two loaders while the write of `failing` breaks off
    /// half way: the error comes out and the media is as it was.
    fn fails_whole(name: &str, own: bool, failing: &str) {
        let dir = TempDir::new(name);
        let mut nodes = windows_nodes();
        if own {
            let list = format!("{}  ./bootmgr\n", fixture_sum(1000));
            nodes.push(Node::Bytes("md5sum.txt", list.into_bytes()));
        }
        let (mut iso, listing) = image(&dir, nodes);
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let describe = |copies: &[CopiedFile]| -> Vec<_> {
            copies
                .iter()
                .map(|copy| (copy.path.clone(), copy.sha256, copy.list_as.clone()))
                .collect()
        };
        let (media, records) = (snapshot(&root), describe(&copies));
        let mut log = Vec::new();
        let error = finalize_with(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |line| log.push(line),
            &mut |path, bytes, records| {
                if path.ends_with(failing) {
                    std::fs::write(path, &bytes[..bytes.len() / 2])?;
                    return Err(HelperError::Operation("disk full".into()));
                }
                write_new(&root, path, bytes, records)
            },
        )
        .expect_err("a write fails")
        .to_string();
        assert!(error.contains("disk full"), "{error}");
        assert!(!error.contains("could not be put back"), "{error}");
        assert_eq!(snapshot(&root), media, "{failing}");
        assert_eq!(describe(&copies), records, "{failing}");
        assert!(
            log.iter()
                .any(|line| line == "Put back: efi/boot/bootia32.efi"),
            "{log:?}"
        );
    }

    #[test]
    fn a_failure_anywhere_puts_every_loader_back() {
        // ia32 goes first, so it is in place when x64 fails.
        fails_whole("undo-second", false, "bootx64.efi");
        fails_whole("undo-generated", false, "md5sum.txt");
        fails_whole("undo-own", true, "md5sum.txt.rufust-new");
    }

    #[test]
    fn a_stray_list_is_refused_and_kept() {
        let dir = TempDir::new("stray");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        std::fs::write(root.join("md5sum.txt"), b"someone else's").expect("stray");
        let media = snapshot(&root);
        let error = finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |_| {},
        )
        .expect_err("not Rufust's to replace")
        .to_string();
        assert!(error.contains("already exists"), "{error}");
        assert_eq!(snapshot(&root), media);
    }

    #[test]
    fn a_name_the_validator_cannot_read_is_left_out_and_said() {
        let dir = TempDir::new("unlistable");
        let (mut iso, listing) = image(&dir, windows_nodes());
        let root = dir.0.join("volume");
        std::fs::create_dir(&root).expect("volume");
        let mut copies = copy(&mut iso, &listing, &root, true);
        let long = "n".repeat(MAX_LISTED_PATH);
        copies[0].list_as = Some(long.clone());
        let mut log = Vec::new();
        finalize(
            &root,
            &plan(&listing, None, false).expect("plan"),
            &mut copies,
            &mut |line| log.push(line),
        )
        .expect("finalize");
        assert!(!validated(&root).contains(&"bootmgr".to_owned()));
        assert!(
            log.iter()
                .any(|line| line.contains("cannot read their names") && line.ends_with(&long)),
            "{log:?}"
        );
    }

    #[test]
    fn list_lines_are_parsed_like_the_validator_does() {
        const SUM: &str = "d41d8cd98f00b204e9800998ecf8427e";
        let path = |line: &str| match parse_line(line.as_bytes()) {
            Line::Entry { hash, path } => {
                assert_eq!(&line[hash..hash + 32], SUM);
                Some(line[path..].to_owned())
            }
            _ => None,
        };
        for line in ["  ./a/b", " *./a/b", " ./a/b", "\t./a/b", "   a/b"] {
            assert_eq!(path(&format!("{SUM}{line}")).as_deref(), Some("a/b"));
        }
        assert_eq!(
            path(&format!("\u{feff} {SUM}  a b ")).as_deref(),
            Some("a b ")
        );
        let is = |line: &str| parse_line(line.as_bytes());
        assert_eq!(is("# md5sum_totalbytes = 0x10"), Line::Total);
        assert_eq!(is("#md5sum_totalbytes=0x10"), Line::Total);
        assert_eq!(is("# a comment"), Line::Ignored);
        assert_eq!(is(""), Line::Ignored);
        assert_eq!(is(" \t"), Line::Ignored);
        for line in [
            "d41d8cd98f00b204e9800998ecf8427z  ./a",
            "d41d8cd98f00b204e9800998ecf8427e",
            "d41d8cd98f00b204e9800998ecf8427e  ",
            "d41d8cd98f00b204e9800998ecf8427ef  ./a",
            "d41d8cd98f00b204e9800998ecf8427e  ./a\tb",
            "SHA256SUMS",
        ] {
            assert_eq!(is(line), Line::Malformed, "{line}");
        }
        let lines: Vec<_> = split_lines(b"a\r\nb\rc\n\nd").collect();
        assert_eq!(
            lines,
            [
                (&b"a"[..], &b"\r\n"[..]),
                (b"b", b"\r"),
                (b"c", b"\n"),
                (b"", b"\n"),
                (b"d", b"")
            ]
        );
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
