//! File system creation through Windows' own providers (`fmifs.dll`
//! `FormatEx`), as upstream Rufus does when VDS is not used.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

use rufust_core::plan::FileSystem;
use rufust_core::progress::CancellationToken;
use rufust_platform::windows::wide;
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use crate::HelperError;

/// FormatEx callback commands (`FILE_SYSTEM_CALLBACK_COMMAND`).
const FCC_PROGRESS: u32 = 0x00;
const FCC_INCOMPATIBLE_FILE_SYSTEM: u32 = 0x03;
const FCC_ACCESS_DENIED: u32 = 0x06;
const FCC_MEDIA_WRITE_PROTECTED: u32 = 0x07;
const FCC_VOLUME_IN_USE: u32 = 0x08;
const FCC_CANT_QUICK_FORMAT: u32 = 0x09;
const FCC_DONE: u32 = 0x0B;
const FCC_BAD_LABEL: u32 = 0x0C;
const FCC_OUTPUT: u32 = 0x0E;
const FCC_CLUSTER_SIZE_TOO_SMALL: u32 = 0x10;
const FCC_CLUSTER_SIZE_TOO_BIG: u32 = 0x11;
const FCC_VOLUME_TOO_SMALL: u32 = 0x12;
const FCC_VOLUME_TOO_BIG: u32 = 0x13;
const FCC_NO_MEDIA_IN_DRIVE: u32 = 0x14;
const FCC_DEVICE_NOT_READY: u32 = 0x18;
/// Upstream `format.h`: after `FCC_UNKNOWN24`, so 0x25.
const FCC_ALIGNMENT_VIOLATION: u32 = 0x25;

/// `MEDIA_TYPE` values FormatEx accepts.
const REMOVABLE_MEDIA: u32 = 11;
const FIXED_MEDIA: u32 = 12;

type Callback = unsafe extern "system" fn(command: u32, action: u32, data: *mut u8) -> u8;
type FormatEx = unsafe extern "system" fn(
    root: *const u16,
    media: u32,
    file_system: *const u16,
    label: *const u16,
    quick: i32,
    cluster_size: u32,
    callback: Callback,
);

// FormatEx's callback has no context argument, so one format runs at a time.
static FORMAT_LOCK: Mutex<()> = Mutex::new(());
static CANCELLED: AtomicBool = AtomicBool::new(false);
static SUCCEEDED: AtomicBool = AtomicBool::new(false);
static FAILURE: AtomicU32 = AtomicU32::new(0);
static PERCENT: AtomicU32 = AtomicU32::new(0);
/// What the provider printed (`FCC_OUTPUT`), kept for the error message.
static OUTPUT: Mutex<String> = Mutex::new(String::new());
/// The most output kept; providers print a handful of short lines.
const OUTPUT_LIMIT: usize = 1024;
static CANCEL_TOKEN: Mutex<Option<CancellationToken>> = Mutex::new(None);

unsafe extern "system" fn callback(command: u32, _action: u32, data: *mut u8) -> u8 {
    let cancelled = CANCEL_TOKEN
        .lock()
        .ok()
        .and_then(|token| token.as_ref().map(CancellationToken::is_requested))
        .unwrap_or(false);
    match command {
        FCC_PROGRESS if !data.is_null() => {
            // SAFETY: FormatEx passes a pointer to the percentage.
            PERCENT.store(
                unsafe { data.cast::<u32>().read_unaligned() },
                Ordering::Relaxed,
            );
        }
        FCC_DONE if !data.is_null() => {
            // SAFETY: FormatEx passes a pointer to a BOOLEAN result.
            SUCCEEDED.store(unsafe { *data } != 0, Ordering::Relaxed);
        }
        FCC_OUTPUT if !data.is_null() => {
            // SAFETY: FormatEx passes a `TEXTOUTPUT { DWORD Lines; PCHAR Output; }`.
            if let Some(text) = unsafe { provider_text(data) } {
                if let Ok(mut output) = OUTPUT.lock() {
                    if output.len() < OUTPUT_LIMIT {
                        output.push_str(text.trim_end());
                        output.push('\n');
                    }
                }
            }
        }
        FCC_INCOMPATIBLE_FILE_SYSTEM
        | FCC_ACCESS_DENIED
        | FCC_MEDIA_WRITE_PROTECTED
        | FCC_VOLUME_IN_USE
        | FCC_CANT_QUICK_FORMAT
        | FCC_BAD_LABEL
        | FCC_CLUSTER_SIZE_TOO_SMALL
        | FCC_CLUSTER_SIZE_TOO_BIG
        | FCC_VOLUME_TOO_SMALL
        | FCC_VOLUME_TOO_BIG
        | FCC_NO_MEDIA_IN_DRIVE
        | FCC_DEVICE_NOT_READY
        | FCC_ALIGNMENT_VIOLATION => {
            FAILURE.store(command, Ordering::Relaxed);
            // Upstream's callback returns `!IS_ERROR(ErrorStatus)`: stop here.
            return 0;
        }
        _ => {}
    }
    if cancelled {
        CANCELLED.store(true, Ordering::Relaxed);
        return 0;
    }
    1
}

/// The text of an `FCC_OUTPUT` callback.
///
/// # Safety
/// `data` must point to the provider's `TEXTOUTPUT`, which holds a `DWORD`
/// line count, padding to pointer alignment, and a `PCHAR` to a NUL-terminated
/// string.
unsafe fn provider_text(data: *mut u8) -> Option<String> {
    // SAFETY: per the contract, the pointer sits at the next 8-byte boundary.
    let text = unsafe {
        data.add(std::mem::size_of::<usize>())
            .cast::<*const u8>()
            .read_unaligned()
    };
    if text.is_null() {
        return None;
    }
    let mut bytes = Vec::new();
    for offset in 0..OUTPUT_LIMIT {
        // SAFETY: the string is NUL-terminated; reading stops at the NUL or
        // after the limit, whichever comes first.
        let byte = unsafe { *text.add(offset) };
        if byte == 0 {
            break;
        }
        bytes.push(byte);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn failure_reason(command: u32) -> &'static str {
    match command {
        FCC_INCOMPATIBLE_FILE_SYSTEM => "Windows cannot create this file system here",
        FCC_ACCESS_DENIED => "access was denied",
        FCC_MEDIA_WRITE_PROTECTED => "the media is write-protected",
        FCC_VOLUME_IN_USE => "the volume is in use",
        FCC_CANT_QUICK_FORMAT => "this volume cannot be quick formatted",
        FCC_BAD_LABEL => "the volume label is not valid for this file system",
        FCC_CLUSTER_SIZE_TOO_SMALL => "the cluster size is too small",
        FCC_CLUSTER_SIZE_TOO_BIG => "the cluster size is too large",
        FCC_VOLUME_TOO_SMALL => "the volume is too small for this file system",
        FCC_VOLUME_TOO_BIG => "the volume is too large for this file system",
        FCC_NO_MEDIA_IN_DRIVE => "there is no media in the drive",
        FCC_DEVICE_NOT_READY => "the device is not ready",
        FCC_ALIGNMENT_VIOLATION => "the partition start offset is not aligned to the cluster size",
        _ => "the format provider reported an error",
    }
}

/// The name `FormatEx` knows a file system by.
pub(crate) fn provider_name(filesystem: FileSystem) -> Result<&'static str, HelperError> {
    Ok(match filesystem {
        FileSystem::Fat => "FAT",
        FileSystem::Fat32 => "FAT32",
        FileSystem::ExFat => "exFAT",
        FileSystem::Ntfs => "NTFS",
        FileSystem::Udf => "UDF",
        FileSystem::Ext2 | FileSystem::Ext3 | FileSystem::Ext4 => {
            return Err(HelperError::Operation(
                "ext2/3/4 creation is not available on Windows yet".into(),
            ))
        }
        FileSystem::Refs => {
            return Err(HelperError::Operation(
                "ReFS creation is not available".into(),
            ))
        }
    })
}

/// Format `volume` (`\\?\Volume{GUID}\`), reporting percent done.
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_volume(
    disk: &super::disk::Disk,
    volume: &str,
    filesystem: FileSystem,
    label: &str,
    cluster_size: Option<u32>,
    quick: bool,
    removable: bool,
    cancel: &CancellationToken,
    progress: &mut dyn FnMut(u32),
) -> Result<(), HelperError> {
    let name = provider_name(filesystem)?;
    let _guard = FORMAT_LOCK
        .lock()
        .map_err(|_| HelperError::Operation("format state was poisoned".into()))?;
    let library = wide("fmifs.dll");
    // SAFETY: loads fmifs.dll from System32 only. The flag also covers the
    // providers it imports (ulib.dll, IfsUtil.dll), so a copy beside the
    // executable is ignored. The module stays loaded for the process.
    let module = unsafe {
        LoadLibraryExW(
            library.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return Err(HelperError::MissingTool("fmifs.dll".into()));
    }
    // SAFETY: looks up an exported function by a NUL-terminated name.
    let Some(address) = (unsafe { GetProcAddress(module, c"FormatEx".as_ptr().cast()) }) else {
        return Err(HelperError::MissingTool("fmifs.dll FormatEx".into()));
    };
    // SAFETY: FormatEx has this signature on every supported Windows version.
    let format_ex: FormatEx = unsafe { std::mem::transmute(address) };

    // FormatEx rejects a trailing backslash on the volume name.
    let root = wide(volume.trim_end_matches('\\'));
    let file_system = wide(name);
    let label = wide(label);
    let mut attempt = 1;
    loop {
        if cancel.is_requested() {
            return Err(HelperError::Cancelled);
        }
        disk.confirm()?;
        CANCELLED.store(false, Ordering::Relaxed);
        SUCCEEDED.store(false, Ordering::Relaxed);
        FAILURE.store(0, Ordering::Relaxed);
        PERCENT.store(0, Ordering::Relaxed);
        if let Ok(mut output) = OUTPUT.lock() {
            output.clear();
        }
        if let Ok(mut token) = CANCEL_TOKEN.lock() {
            *token = Some(cancel.clone());
        }

        let worker = std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                // SAFETY: all strings are NUL-terminated and outlive the call.
                unsafe {
                    format_ex(
                        root.as_ptr(),
                        if removable {
                            REMOVABLE_MEDIA
                        } else {
                            FIXED_MEDIA
                        },
                        file_system.as_ptr(),
                        label.as_ptr(),
                        i32::from(quick),
                        // 0 asks for the default cluster size, which UDF requires.
                        match filesystem {
                            FileSystem::Udf => 0,
                            _ => cluster_size.unwrap_or(0),
                        },
                        callback,
                    )
                }
            });
            let mut last = u32::MAX;
            while !handle.is_finished() {
                let percent = PERCENT.load(Ordering::Relaxed);
                if percent != last {
                    progress(percent);
                    last = percent;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            handle.join()
        });
        if let Ok(mut token) = CANCEL_TOKEN.lock() {
            *token = None;
        }
        if worker.is_err() {
            return Err(HelperError::Operation("the format provider crashed".into()));
        }
        if CANCELLED.load(Ordering::Relaxed) {
            return Err(HelperError::Cancelled);
        }
        if SUCCEEDED.load(Ordering::Relaxed) {
            break;
        }
        let failure = FAILURE.load(Ordering::Relaxed);
        if should_retry(attempt, failure) {
            attempt += 1;
            wait_before_retry(cancel)?;
            continue;
        }
        let printed = OUTPUT
            .lock()
            .map(|output| output.trim().replace('\n', "; "))
            .unwrap_or_default();
        return Err(HelperError::Operation(format!(
            "{name} formatting failed: {}{}",
            failure_reason(failure),
            if printed.is_empty() {
                String::new()
            } else {
                format!(" ({printed})")
            }
        )));
    }
    progress(100);
    Ok(())
}

/// How many times a format is tried, and the pause between tries: upstream's
/// `WRITE_RETRIES` and `WRITE_TIMEOUT`.
const FORMAT_ATTEMPTS: u32 = 4;
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_secs(5);

/// Failures that pass once Windows lets go of a new volume, which another
/// program (Explorer, an indexer, antivirus) can briefly hold open. Upstream
/// retries every failure; the others here would fail again the same way.
fn should_retry(attempt: u32, failure: u32) -> bool {
    attempt < FORMAT_ATTEMPTS && matches!(failure, FCC_VOLUME_IN_USE | FCC_DEVICE_NOT_READY)
}

fn wait_before_retry(cancel: &CancellationToken) -> Result<(), HelperError> {
    let deadline = std::time::Instant::now() + RETRY_PAUSE;
    while std::time::Instant::now() < deadline {
        if cancel.is_requested() {
            return Err(HelperError::Cancelled);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alignment_violation_is_upstreams_0x25_and_stops_the_format() {
        // `FILE_SYSTEM_CALLBACK_COMMAND` in upstream `format.h`: OUTPUT is the
        // 15th entry, and ALIGNMENT_VIOLATION follows FCC_UNKNOWN24.
        assert_eq!(FCC_OUTPUT, 0x0e);
        assert_eq!(FCC_ALIGNMENT_VIOLATION, 0x25);
        assert_eq!(FCC_DEVICE_NOT_READY, 0x18);

        FAILURE.store(0, Ordering::Relaxed);
        // SAFETY: the alignment command carries no data pointer.
        let answer = unsafe { callback(FCC_ALIGNMENT_VIOLATION, 0, std::ptr::null_mut()) };
        assert_eq!(answer, 0, "an error stops FormatEx, as upstream's callback");
        assert_eq!(FAILURE.load(Ordering::Relaxed), FCC_ALIGNMENT_VIOLATION);
        assert!(failure_reason(FCC_ALIGNMENT_VIOLATION).contains("not aligned"));
        // Progress and unknown commands carry on.
        assert_eq!(
            unsafe { callback(0x24, 0, std::ptr::null_mut()) },
            1,
            "FCC_UNKNOWN24 is not the alignment violation"
        );
        FAILURE.store(0, Ordering::Relaxed);
    }

    #[test]
    fn only_a_busy_or_unready_volume_is_formatted_again() {
        assert!(should_retry(1, FCC_VOLUME_IN_USE));
        assert!(should_retry(1, FCC_DEVICE_NOT_READY));
        for failure in [FCC_VOLUME_IN_USE, FCC_DEVICE_NOT_READY] {
            assert_eq!(
                (1..=5)
                    .filter(|&n| should_retry(n, failure))
                    .collect::<Vec<_>>(),
                [1, 2, 3]
            );
        }
        for lasting in [
            FCC_ACCESS_DENIED,
            FCC_MEDIA_WRITE_PROTECTED,
            FCC_BAD_LABEL,
            FCC_VOLUME_TOO_SMALL,
            FCC_ALIGNMENT_VIOLATION,
            0,
        ] {
            assert!(
                !should_retry(1, lasting),
                "{lasting:#x} fails the same way again"
            );
        }
    }

    #[test]
    fn provider_output_is_read_from_its_textoutput() {
        #[repr(C)]
        struct TextOutput {
            lines: u32,
            output: *const u8,
        }
        let message = b"The specified partition is not aligned.\0";
        let mut text = TextOutput {
            lines: 1,
            output: message.as_ptr(),
        };
        // SAFETY: `text` has the layout of `TEXTOUTPUT` and the string ends in NUL.
        let read = unsafe { provider_text((&mut text as *mut TextOutput).cast()) };
        assert_eq!(
            read.as_deref(),
            Some("The specified partition is not aligned.")
        );
        text.output = std::ptr::null();
        // SAFETY: as above, with no string.
        assert_eq!(
            unsafe { provider_text((&mut text as *mut TextOutput).cast()) },
            None
        );
    }
}
