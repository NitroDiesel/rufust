//! Opening the source image on Windows and turning it into a byte stream:
//! plain files, compressed images decoded in-process by memory-safe Rust
//! decoders, and VHD/VHDX attached read-only through the system's virtual
//! disk service.

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

use rufust_core::plan::ImageSourceKind;
use rufust_helper_protocol::SourceSpec;
use rufust_platform::windows::{ioctl, wide, Handle};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{
    GetFinalPathNameByHandleW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_SHARE_READ, VOLUME_NAME_GUID,
};
use windows_sys::Win32::Storage::Vhd::{
    AttachVirtualDisk, GetVirtualDiskInformation, GetVirtualDiskPhysicalPath, OpenVirtualDisk,
    ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER, ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
    ATTACH_VIRTUAL_DISK_PARAMETERS, ATTACH_VIRTUAL_DISK_VERSION_1, GET_VIRTUAL_DISK_INFO,
    GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE, GET_VIRTUAL_DISK_INFO_SIZE,
    OPEN_VIRTUAL_DISK_FLAG_NONE, VIRTUAL_DISK_ACCESS_ATTACH_RO, VIRTUAL_DISK_ACCESS_GET_INFO,
    VIRTUAL_DISK_ACCESS_READ, VIRTUAL_STORAGE_TYPE, VIRTUAL_STORAGE_TYPE_DEVICE_VHD,
    VIRTUAL_STORAGE_TYPE_DEVICE_VHDX, VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
};
use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_LENGTH_INFO;

use crate::HelperError;

/// Open the selected image, refusing links, and keep others from writing to
/// it while this job runs.
pub(crate) fn bind(source: &SourceSpec) -> Result<File, HelperError> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&source.path)
        .map_err(|error| {
            HelperError::Operation(format!(
                "could not open {} for reading (is another program writing to it?): {error}",
                source.path.display()
            ))
        })?;
    let metadata = file.metadata()?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(HelperError::Operation(
            "the source is a link; select the image file itself".into(),
        ));
    }
    if !metadata.is_file() {
        return Err(HelperError::Operation(
            "source is not a regular file".into(),
        ));
    }
    if metadata.len() != source.size_bytes {
        return Err(HelperError::Operation(
            "source image size changed since selection".into(),
        ));
    }
    Ok(file)
}

/// The volume (`\\?\Volume{GUID}\`) holding an open file, if it is local.
pub(crate) fn volume_of(file: &File) -> Option<String> {
    let mut buffer = vec![0u16; 1024];
    // SAFETY: the handle is live and the buffer writable for its length.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            VOLUME_NAME_GUID,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let path = String::from_utf16_lossy(&buffer[..length]);
    let end = path.find("}\\")?;
    Some(path[..end + 2].to_owned())
}

/// The full path of an open file, for APIs that take a path.
pub(crate) fn final_path(file: &File) -> Option<std::path::PathBuf> {
    let mut buffer = vec![0u16; 4096];
    // SAFETY: the handle is live and the buffer writable for its length.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    (length != 0 && length < buffer.len())
        .then(|| std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..length])))
}

/// Built-in decoder for a compressed image, chosen by extension as the
/// Linux helper chooses its external tool.
pub(crate) fn decoder_kind(path: &Path) -> Result<rufust_image::Compression, HelperError> {
    rufust_image::Compression::for_path(path)
        .filter(|kind| *kind != rufust_image::Compression::UnixCompress)
        .ok_or_else(|| {
            HelperError::Operation(
                "this compressed image format is not supported on Windows".into(),
            )
        })
}

/// A pull-based decoder over the bound source.
pub(crate) fn decoder(source: &File, path: &Path) -> Result<Box<dyn Read + Send>, HelperError> {
    let mut file = source.try_clone()?;
    file.seek(SeekFrom::Start(0))?;
    const LIMIT_KIB: u32 = 256 * 1024;
    let input = BufReader::with_capacity(1024 * 1024, file);
    use rufust_image::Compression;
    Ok(match decoder_kind(path)? {
        Compression::Gzip => Box::new(flate2::read::MultiGzDecoder::new(input)),
        Compression::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(input)),
        Compression::Xz => Box::new(lzma_rust2::XzReader::new_mem_limit(input, true, LIMIT_KIB)),
        Compression::Lzma => Box::new(
            lzma_rust2::LzmaReader::new_mem_limit(input, LIMIT_KIB, None)
                .map_err(|error| HelperError::Operation(format!("invalid LZMA image: {error}")))?,
        ),
        Compression::Zstd => Box::new(super::zstd::Frames::new(input)),
        Compression::Zip => crate::zip_image::decoder(source.try_clone()?)?,
        Compression::UnixCompress => {
            return Err(HelperError::Operation(
                "Unix compress is unsupported on Windows".into(),
            ))
        }
    })
}

/// A VHD or VHDX attached read-only for as long as this value lives.
pub(crate) struct AttachedVirtualDisk {
    _virtual_disk: Handle,
    pub disk: File,
    pub size: u64,
}

fn storage_type(kind: ImageSourceKind) -> Result<VIRTUAL_STORAGE_TYPE, HelperError> {
    let device = match kind {
        ImageSourceKind::Vhd => VIRTUAL_STORAGE_TYPE_DEVICE_VHD,
        ImageSourceKind::Vhdx => VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        _ => return Err(HelperError::Operation("not a virtual disk".into())),
    };
    Ok(VIRTUAL_STORAGE_TYPE {
        DeviceId: device,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    })
}

fn virtual_disk_error(action: &str, code: u32) -> HelperError {
    HelperError::Operation(format!(
        "could not {action} the virtual disk: {}",
        io::Error::from_raw_os_error(code as i32)
    ))
}

fn open_virtual_disk(
    path: &Path,
    kind: ImageSourceKind,
    access: i32,
) -> Result<Handle, HelperError> {
    let storage = storage_type(kind)?;
    let name = wide(path);
    let mut handle: HANDLE = ptr::null_mut();
    // SAFETY: all pointers are valid for the call; parameters may be null.
    let status = unsafe {
        OpenVirtualDisk(
            &storage,
            name.as_ptr(),
            access,
            OPEN_VIRTUAL_DISK_FLAG_NONE,
            ptr::null(),
            &mut handle,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(virtual_disk_error("open", status));
    }
    Ok(Handle::from_raw(handle))
}

fn info(handle: &Handle, version: i32) -> Result<GET_VIRTUAL_DISK_INFO, HelperError> {
    // SAFETY: zero is a valid starting value for this plain union.
    let mut info: GET_VIRTUAL_DISK_INFO = unsafe { std::mem::zeroed() };
    info.Version = version;
    let mut size = size_of::<GET_VIRTUAL_DISK_INFO>() as u32;
    // SAFETY: `info` is writable for `size` bytes.
    let status =
        unsafe { GetVirtualDiskInformation(handle.raw(), &mut size, &mut info, ptr::null_mut()) };
    if status != ERROR_SUCCESS {
        return Err(virtual_disk_error("inspect", status));
    }
    Ok(info)
}

/// Virtual capacity of a standalone, 512-byte-sector VHD/VHDX, the same
/// subset the Linux backend accepts.
pub(crate) fn virtual_size(path: &Path, kind: ImageSourceKind) -> Result<u64, HelperError> {
    let handle = open_virtual_disk(path, kind, VIRTUAL_DISK_ACCESS_GET_INFO)?;
    checked_size(&handle)
}

fn checked_size(handle: &Handle) -> Result<u64, HelperError> {
    // SAFETY: the union member matches the requested version.
    let subtype = unsafe {
        info(handle, GET_VIRTUAL_DISK_INFO_PROVIDER_SUBTYPE)?
            .Anonymous
            .ProviderSubtype
    };
    if subtype == 4 {
        return Err(HelperError::Operation(
            "differencing virtual disks depend on a parent and are not supported".into(),
        ));
    }
    // SAFETY: the union member matches the requested version.
    let size = unsafe { info(handle, GET_VIRTUAL_DISK_INFO_SIZE)?.Anonymous.Size };
    if size.SectorSize != 512 {
        return Err(HelperError::Operation(format!(
            "virtual disks with {}-byte sectors are not supported",
            size.SectorSize
        )));
    }
    if size.VirtualSize == 0 {
        return Err(HelperError::Operation("the virtual disk is empty".into()));
    }
    Ok(size.VirtualSize)
}

/// Attach the image read-only, without drive letters, and open its disk.
pub(crate) fn attach(
    path: &Path,
    kind: ImageSourceKind,
) -> Result<AttachedVirtualDisk, HelperError> {
    let handle = open_virtual_disk(
        path,
        kind,
        VIRTUAL_DISK_ACCESS_ATTACH_RO | VIRTUAL_DISK_ACCESS_READ | VIRTUAL_DISK_ACCESS_GET_INFO,
    )?;
    let size = checked_size(&handle)?;
    // SAFETY: zero is a valid starting value for this parameter block.
    let mut parameters: ATTACH_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
    parameters.Version = ATTACH_VIRTUAL_DISK_VERSION_1;
    // SAFETY: the handle is live and the parameters valid for the call.
    let status = unsafe {
        AttachVirtualDisk(
            handle.raw(),
            ptr::null_mut(),
            ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER,
            0,
            &parameters,
            ptr::null(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(virtual_disk_error("attach", status));
    }
    let mut path_buffer = vec![0u16; 512];
    let mut bytes = (path_buffer.len() * 2) as u32;
    // SAFETY: the buffer is writable for `bytes` bytes.
    let status =
        unsafe { GetVirtualDiskPhysicalPath(handle.raw(), &mut bytes, path_buffer.as_mut_ptr()) };
    if status != ERROR_SUCCESS {
        return Err(virtual_disk_error("locate", status));
    }
    let end = path_buffer
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(path_buffer.len());
    let physical = String::from_utf16_lossy(&path_buffer[..end]);
    let disk = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE)
        .open(&physical)
        .map_err(|error| HelperError::Operation(format!("could not read {physical}: {error}")))?;
    let mut length = [0u8; 8];
    ioctl(&disk, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut length)
        .map_err(|error| HelperError::Operation(format!("could not size {physical}: {error}")))?;
    if u64::from_le_bytes(length) != size {
        return Err(HelperError::Operation(
            "the attached virtual disk size differs from its metadata".into(),
        ));
    }
    Ok(AttachedVirtualDisk {
        _virtual_disk: handle,
        disk,
        size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct Temp(std::path::PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn temp(name: &str, bytes: &[u8]) -> Temp {
        let path =
            std::env::temp_dir().join(format!("rufust-source-{}-{name}", std::process::id()));
        std::fs::write(&path, bytes).expect("fixture");
        Temp(path)
    }

    fn read_all(mut reader: Box<dyn Read + Send>) -> Vec<u8> {
        let mut output = Vec::new();
        reader.read_to_end(&mut output).expect("decode");
        output
    }

    use crate::zip_image::stored_zip;

    #[test]
    fn decodes_gzip_and_zip_images() {
        let body = b"rufust image bytes".repeat(1000);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&body).expect("gzip fixture");
        let gz = temp("image.img.gz", &gzip.finish().expect("gzip fixture"));
        let file = File::open(&gz.0).expect("open");
        assert_eq!(read_all(decoder(&file, &gz.0).expect("gzip decoder")), body);

        let zip = temp("image.zip", &stored_zip("disk/image.img", &body, false));
        let file = File::open(&zip.0).expect("open");
        assert_eq!(read_all(decoder(&file, &zip.0).expect("zip decoder")), body);

        let two = temp("two.zip", &stored_zip("one.img", &body, true));
        let file = File::open(&two.0).expect("open");
        assert!(decoder(&file, &two.0).is_err());
    }

    #[test]
    fn xz_checks_the_dictionary_budget_on_later_streams_too() {
        // printf hello | xz
        let mut stream = [
            253, 55, 122, 88, 90, 0, 0, 4, 230, 214, 180, 70, 4, 192, 9, 5, 33, 1, 22, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 191, 121, 37, 103, 1, 0, 4, 104, 101, 108, 108, 111, 0, 0, 0, 0, 177,
            55, 185, 219, 229, 218, 30, 155, 0, 1, 37, 5, 67, 145, 31, 184, 31, 182, 243, 125, 1,
            0, 0, 0, 0, 4, 89, 90,
        ];
        let valid = temp("two.xz", &[stream, stream].concat());
        let file = File::open(&valid.0).expect("open");
        assert_eq!(
            read_all(decoder(&file, &valid.0).expect("XZ")),
            b"hellohello"
        );
        let mut input = stream.to_vec();
        stream[18] = 34; // LZMA2 dictionary size of 512 MiB.
        let crc = crc32fast::hash(&stream[12..28]);
        stream[28..32].copy_from_slice(&crc.to_le_bytes());
        input.extend(stream);
        let large = temp("large.xz", &input);
        let file = File::open(&large.0).expect("open");
        let mut reader = decoder(&file, &large.0).expect("first stream");
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn lzma_round_trip_and_memory_budget() {
        let mut bytes = [
            0x5D, 0, 0, 0x80, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0x34, 0x19,
            0x49, 0xEE, 0x8D, 0xE9, 0x17, 0x89, 0x3A, 0x33, 0x60, 0x05, 0xF7, 0xCF, 0x64, 0xFF,
            0xFB, 0x78, 0x20, 0,
        ];
        let image = temp("hello.LZMA", &bytes);
        assert_eq!(
            rufust_image::analyze(&image.0).expect("probe").kind,
            ImageSourceKind::CompressedRaw
        );
        let file = File::open(&image.0).expect("open");
        assert_eq!(
            read_all(decoder(&file, &image.0).expect("LZMA")),
            b"hello world"
        );
        bytes[1..5].copy_from_slice(&(512u32 << 20).to_le_bytes());
        let large = temp("large.lzma", &bytes);
        assert!(decoder(&File::open(&large.0).expect("open"), &large.0).is_err());
    }

    #[test]
    fn stored_zip_rejects_bad_crc_and_wrong_size() {
        let mut bytes = stored_zip("x", b"abcd", false);
        bytes[31] ^= 1;
        let bad = temp("bad-crc.zip", &bytes);
        let mut reader = decoder(&File::open(&bad.0).expect("open"), &bad.0).expect("ZIP");
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
        bytes[31] ^= 1;
        bytes[35 + 24] = 5;
        let wrong = temp("wrong-size.zip", &bytes);
        assert!(decoder(&File::open(&wrong.0).expect("open"), &wrong.0).is_err());
    }

    #[test]
    fn zip64_sizes_are_required_and_checked() {
        let mut bytes = stored_zip("x", b"abcd", false);
        let directory = 35;
        let data_end = directory + 47;
        bytes[directory + 20..directory + 28].fill(0xff);
        let broken = temp("missing-zip64.zip", &bytes);
        assert!(decoder(&File::open(&broken.0).expect("open"), &broken.0).is_err());
        bytes[directory + 30] = 20;
        let mut extra = vec![1, 0, 16, 0];
        extra.extend(4u64.to_le_bytes());
        extra.extend(4u64.to_le_bytes());
        bytes.splice(data_end..data_end, extra);
        bytes[data_end + 20 + 12] = 67;
        let valid = temp("zip64.zip", &bytes);
        assert_eq!(
            read_all(decoder(&File::open(&valid.0).expect("open"), &valid.0).expect("ZIP64")),
            b"abcd"
        );
    }

    #[test]
    fn deflated_zip_requires_complete_data_and_matching_metadata() {
        let body = b"disk image".repeat(10000);
        let mut deflate =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
        deflate.write_all(&body).expect("encode");
        let compressed = deflate.finish().expect("compress");
        let make = |payload: &[u8]| {
            let mut bytes = stored_zip("x", payload, false);
            let central = 31 + payload.len();
            bytes[8] = 8;
            bytes[central + 10] = 8;
            for offset in [14, central + 16] {
                bytes[offset..offset + 4].copy_from_slice(&crc32fast::hash(&body).to_le_bytes());
                bytes[offset + 8..offset + 12].copy_from_slice(&(body.len() as u32).to_le_bytes());
            }
            bytes
        };
        let valid = temp("compressed.zip", &make(&compressed));
        assert_eq!(
            read_all(decoder(&File::open(&valid.0).expect("open"), &valid.0).expect("ZIP")),
            body
        );
        let short = temp("short.zip", &make(&compressed[..compressed.len() - 1]));
        let mut reader = decoder(&File::open(&short.0).expect("open"), &short.0).expect("ZIP");
        assert!(reader.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn unknown_compression_is_refused() {
        assert!(decoder_kind(Path::new("image.img.Z")).is_err());
        assert_eq!(
            decoder_kind(Path::new("IMAGE.XZ")).ok(),
            Some(rufust_image::Compression::Xz)
        );
        assert_eq!(
            decoder_kind(Path::new("a.zstd")).ok(),
            Some(rufust_image::Compression::Zstd)
        );
    }

    #[test]
    fn binding_checks_the_selected_size() {
        let image = temp("bound.img", &[0u8; 4096]);
        let mut spec = SourceSpec {
            path: image.0.clone(),
            kind: ImageSourceKind::Raw,
            size_bytes: 4096,
            decompressed_size_bytes: None,
            expected_sha256: None,
        };
        let bound = bind(&spec).expect("bind");
        assert!(volume_of(&bound).is_some_and(|volume| volume.starts_with(r"\\?\Volume{")));
        drop(bound);
        spec.size_bytes = 512;
        assert!(bind(&spec).is_err());
    }
}
