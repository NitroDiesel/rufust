//! Desktop integration that differs by platform: the image file chooser, the
//! log's save dialog, the system's appearance preferences, and how tall the
//! window may be on this screen.

use std::path::PathBuf;

use i_slint_backend_winit::winit::event_loop::ActiveEventLoop;
use i_slint_backend_winit::WinitWindowAccessor;

/// The window's width, in logical pixels.
pub const WIDTH: f32 = 560.0;
/// The window's height where the screen has room for it, in logical pixels.
const FULL_HEIGHT: f32 = 720.0;
/// Below this the footer and a few rows no longer fit, so the window stops
/// shrinking.
const LEAST_HEIGHT: f32 = 400.0;

/// The window height for a screen with `available` logical pixels for its
/// contents. The controls scroll, so the footer stays in view.
fn height_for(available: f32) -> f32 {
    available.floor().clamp(LEAST_HEIGHT, FULL_HEIGHT)
}

/// The height the window opens with, before it is on any screen.
pub fn startup_height(event_loop: &ActiveEventLoop) -> f32 {
    let Some((pixels, screen_scale)) = startup_room(event_loop) else {
        return FULL_HEIGHT;
    };
    startup_height_for(pixels, forced_scale().unwrap_or(screen_scale))
}

fn startup_height_for(pixels: f32, scale: f32) -> f32 {
    whole_pixels(height_for(pixels / scale), scale)
}

/// The scale Slint uses instead of the screen's own.
fn forced_scale() -> Option<f32> {
    std::env::var("SLINT_SCALE_FACTOR")
        .ok()?
        .parse()
        .ok()
        .filter(|scale: &f32| *scale > 0.0)
}

/// The height for the screen the window is on now; `None` until it is on one.
pub fn fit_height(window: &slint::Window) -> Option<f32> {
    let scale = window.scale_factor();
    window
        .with_winit_window(screen_room)
        .flatten()
        .map(|pixels| whole_pixels(height_for(pixels / scale), scale))
}

/// The nearest height not above `height` that is a whole number of physical
/// pixels, so the size asked for is the size the window gets.
fn whole_pixels(height: f32, scale: f32) -> f32 {
    (0..32)
        .map(|less| height - less as f32)
        .find(|height| (height * scale).fract() < 0.001)
        .unwrap_or(height)
}

/// Give the window the size its constraints ask for. Slint resizes by the
/// screen's own scale, which is wrong under `SLINT_SCALE_FACTOR`.
pub fn settle_size(window: &slint::Window, height: f32) {
    let scale = window.scale_factor();
    let size = slint::PhysicalSize::new(
        (WIDTH * scale).round() as u32,
        (height * scale).round() as u32,
    );
    if window.size() != size {
        window.set_size(size);
    }
}

/// File name patterns offered as "Disk images".
const IMAGE_PATTERNS: &[&str] = &[
    "*.iso", "*.img", "*.raw", "*.dmg", "*.vhd", "*.vhdx", "*.gz", "*.xz", "*.lzma", "*.bz2",
    "*.zst", "*.zstd", "*.zip", "*.wim", "*.esd", "*.ffu",
];

/// Linux: the XDG desktop portal's file chooser.
#[cfg(target_os = "linux")]
pub fn pick_image_file() -> Result<Option<PathBuf>, String> {
    use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};

    let images = IMAGE_PATTERNS
        .iter()
        .fold(FileFilter::new("Disk images"), |filter, pattern| {
            filter.glob(pattern)
        });

    pollster::block_on(async {
        let request = SelectedFiles::open_file()
            .title("Select a disk image")
            .accept_label("Select")
            .modal(true)
            .filter(images)
            .filter(FileFilter::new("All files").glob("*"))
            .send()
            .await
            .map_err(|error| format!("Could not open the system file chooser: {error}"))?;
        first_chosen_path(&request, "image")
    })
}

/// Linux: the portal's save dialog, offering `name`. `Ok(None)` when the user
/// cancels. The chosen path is written by this process as the desktop user.
#[cfg(target_os = "linux")]
pub fn pick_log_save_path(name: &str) -> Result<Option<PathBuf>, String> {
    use ashpd::desktop::file_chooser::{FileFilter, SelectedFiles};

    pollster::block_on(async {
        let request = SelectedFiles::save_file()
            .title("Save the log")
            .accept_label("Save")
            .modal(true)
            .current_name(name)
            .filter(FileFilter::new("Log files").glob("*.log"))
            .filter(FileFilter::new("All files").glob("*"))
            .send()
            .await
            .map_err(|error| format!("Could not open the system save dialog: {error}"))?;
        first_chosen_path(&request, "log file")
    })
}

#[cfg(target_os = "linux")]
fn first_chosen_path(
    request: &ashpd::desktop::Request<ashpd::desktop::file_chooser::SelectedFiles>,
    what: &str,
) -> Result<Option<PathBuf>, String> {
    use ashpd::desktop::ResponseError;

    let selected = match request.response() {
        Ok(selected) => selected,
        Err(ashpd::Error::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(format!("System file chooser failed: {error}")),
    };
    selected
        .uris()
        .first()
        .map(|uri| {
            uri.to_file_path()
                .map_err(|_| format!("The selected {what} is not a local file."))
        })
        .transpose()
}

/// Linux: `GTK_THEME` names a dark variant.
#[cfg(target_os = "linux")]
pub fn prefers_dark() -> bool {
    std::env::var("GTK_THEME")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("dark")
}

/// Windows: the common Open dialog, owned by (and modal to) the workbench.
#[cfg(windows)]
pub fn pick_image_file() -> Result<Option<PathBuf>, String> {
    windows_dialog(&WindowsDialog {
        save: false,
        title: "Select a disk image",
        filters: &[
            ("Disk images", &IMAGE_PATTERNS.join(";")),
            ("All files", "*.*"),
        ],
        name: "",
        extension: None,
    })
}

/// Windows: the common Save dialog, offering `name` and asking before it
/// replaces a file. `Ok(None)` when the user cancels.
#[cfg(windows)]
pub fn pick_log_save_path(name: &str) -> Result<Option<PathBuf>, String> {
    windows_dialog(&WindowsDialog {
        save: true,
        title: "Save the log",
        filters: &[("Log files", "*.log"), ("All files", "*.*")],
        name,
        extension: Some("log"),
    })
}

#[cfg(windows)]
struct WindowsDialog<'a> {
    save: bool,
    title: &'a str,
    /// Display name and `;`-separated patterns.
    filters: &'a [(&'a str, &'a str)],
    /// The file name the dialog starts with.
    name: &'a str,
    /// Appended when the user types a name without one.
    extension: Option<&'a str>,
}

#[cfg(windows)]
fn windows_dialog(request: &WindowsDialog) -> Result<Option<PathBuf>, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_DONTADDTORECENT,
        OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;

    let wide = |text: &str| std::ffi::OsStr::new(text).encode_wide().collect::<Vec<_>>();
    // Pairs of NUL-terminated name and pattern, ending with an empty string.
    let mut filter = Vec::new();
    for (name, patterns) in request.filters {
        filter.extend(wide(name));
        filter.push(0);
        filter.extend(wide(patterns));
        filter.push(0);
    }
    filter.push(0);
    let mut title = wide(request.title);
    title.push(0);
    let mut extension = request.extension.map(wide);
    if let Some(extension) = extension.as_mut() {
        extension.push(0);
    }
    let mut path = wide(request.name);
    path.resize(32_768, 0);

    // SAFETY: zero is a valid starting value for this plain structure.
    let mut dialog: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    dialog.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    // SAFETY: returns this thread's active window (the workbench) or null.
    dialog.hwndOwner = unsafe { GetActiveWindow() };
    dialog.lpstrFilter = filter.as_ptr();
    dialog.nFilterIndex = 1;
    dialog.lpstrFile = path.as_mut_ptr();
    dialog.nMaxFile = path.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.lpstrDefExt = extension
        .as_ref()
        .map_or(std::ptr::null(), |text| text.as_ptr());
    dialog.Flags = OFN_EXPLORER
        | OFN_PATHMUSTEXIST
        | OFN_HIDEREADONLY
        | OFN_NOCHANGEDIR
        | OFN_DONTADDTORECENT
        | if request.save {
            OFN_OVERWRITEPROMPT
        } else {
            OFN_FILEMUSTEXIST
        };
    // SAFETY: every buffer outlives the modal call.
    let chosen = unsafe {
        if request.save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if chosen == 0 {
        // SAFETY: no arguments; zero means the user cancelled.
        return match unsafe { CommDlgExtendedError() } {
            0 => Ok(None),
            code => Err(format!("The file dialog failed (error 0x{code:x}).")),
        };
    }
    let end = path
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(path.len());
    Ok(Some(PathBuf::from(OsString::from_wide(&path[..end]))))
}

/// Windows: the "Choose your app mode" setting.
#[cfg(windows)]
pub fn prefers_dark() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};

    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "AppsUseLightTheme\0".encode_utf16().collect();
    let mut light = 1u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the strings are NUL-terminated and `light` holds one DWORD.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut light as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && light == 0
}

/// Linux cannot ask a desktop for its panels through winit, so leave room for
/// a typical panel and title bar.
#[cfg(not(windows))]
const LINUX_DESKTOP_PARTS: f32 = 88.0;

/// Physical pixels for the window's contents on the main screen, and that
/// screen's scale.
#[cfg(not(windows))]
fn startup_room(event_loop: &ActiveEventLoop) -> Option<(f32, f32)> {
    let monitor = event_loop
        .primary_monitor()
        .or_else(|| event_loop.available_monitors().next())?;
    Some((monitor_room(&monitor)?, monitor.scale_factor() as f32))
}

#[cfg(not(windows))]
fn monitor_room(monitor: &i_slint_backend_winit::winit::monitor::MonitorHandle) -> Option<f32> {
    let height = monitor.size().height as f32;
    (height > 0.0).then(|| height - LINUX_DESKTOP_PARTS * monitor.scale_factor() as f32)
}

/// Physical pixels for the window's contents on its screen.
#[cfg(not(windows))]
fn screen_room(window: &i_slint_backend_winit::winit::window::Window) -> Option<f32> {
    let monitor = window
        .current_monitor()
        .or_else(|| window.available_monitors().next())?;
    monitor_room(&monitor)
}

/// Linux: the window manager places windows.
#[cfg(not(windows))]
pub fn keep_on_screen(_window: &slint::Window, _height: f32) {}

/// Linux: a high-contrast `GTK_THEME`.
#[cfg(not(windows))]
pub fn prefers_high_contrast() -> bool {
    std::env::var("GTK_THEME")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("highcontrast")
}

/// Linux: no setting is readable without a desktop-specific service.
#[cfg(not(windows))]
pub fn prefers_reduced_motion() -> bool {
    false
}

/// Physical pixels for the window's contents on the primary screen, from its
/// work area less a title bar and borders, and that screen's scale.
#[cfg(windows)]
fn startup_room(_event_loop: &ActiveEventLoop) -> Option<(f32, f32)> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SM_CXPADDEDBORDER, SM_CYCAPTION, SM_CYSIZEFRAME, SPI_GETWORKAREA,
    };

    let mut area = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `area` is the writable RECT this query fills.
    if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) } == 0
    {
        return None;
    }
    // SAFETY: these take and return plain integers.
    let (dpi, frame) = unsafe {
        let dpi = GetDpiForSystem();
        let metric = |index| GetSystemMetricsForDpi(index, dpi);
        (
            dpi,
            metric(SM_CYCAPTION) + 2 * (metric(SM_CYSIZEFRAME) + metric(SM_CXPADDEDBORDER)),
        )
    };
    let pixels = area.bottom - area.top - frame;
    (pixels > 0 && dpi > 0).then(|| (pixels as f32, dpi as f32 / 96.0))
}

#[cfg(windows)]
fn window_handle(
    window: &i_slint_backend_winit::winit::window::Window,
) -> Option<windows_sys::Win32::Foundation::HWND> {
    use i_slint_backend_winit::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as _),
        _ => None,
    }
}

/// The work area of the window's screen: all of it but the taskbar.
#[cfg(windows)]
fn work_area(
    handle: windows_sys::Win32::Foundation::HWND,
) -> Option<windows_sys::Win32::Foundation::RECT> {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    // SAFETY: zero is a valid starting value for this plain structure.
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    // SAFETY: `handle` is this process's live window and `info` is writable.
    let found = unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
    };
    (found != 0).then_some(info.rcWork)
}

#[cfg(windows)]
fn screen_room(window: &i_slint_backend_winit::winit::window::Window) -> Option<f32> {
    // A minimized window has no frame to measure.
    if window.is_minimized() == Some(true) {
        return None;
    }
    let area = work_area(window_handle(window)?)?;
    let frame = window
        .outer_size()
        .height
        .saturating_sub(window.inner_size().height);
    Some((area.bottom - area.top) as f32 - frame as f32)
}

/// Windows places a new window by cascading, which can leave the footer of a
/// tall one under the taskbar. Move it up just far enough for `height` logical
/// pixels of contents.
#[cfg(windows)]
pub fn keep_on_screen(window: &slint::Window, height: f32) {
    use i_slint_backend_winit::winit::dpi::PhysicalPosition;

    let contents = (height * window.scale_factor()).ceil() as i32;
    window.with_winit_window(|window| {
        let Some(area) = window_handle(window).and_then(work_area) else {
            return;
        };
        let Ok(position) = window.outer_position() else {
            return;
        };
        let frame = window
            .outer_size()
            .height
            .saturating_sub(window.inner_size().height) as i32;
        let top = (area.bottom - contents - frame)
            .min(position.y)
            .max(area.top);
        if top != position.y {
            window.set_outer_position(PhysicalPosition::new(position.x, top));
        }
    });
}

/// Windows: the "Contrast themes" setting.
#[cfg(windows)]
pub fn prefers_high_contrast() -> bool {
    use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST};

    // SAFETY: zero is a valid starting value for this plain structure.
    let mut contrast: HIGHCONTRASTW = unsafe { std::mem::zeroed() };
    contrast.cbSize = size_of::<HIGHCONTRASTW>() as u32;
    // SAFETY: `contrast` is writable for the size it states.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        )
    };
    read != 0 && contrast.dwFlags & HCF_HIGHCONTRASTON != 0
}

/// Windows: "Animation effects" turned off.
#[cfg(windows)]
pub fn prefers_reduced_motion() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
    };

    let mut animations = 1i32;
    // SAFETY: `animations` is the writable BOOL this query fills.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&mut animations as *mut i32).cast(),
            0,
        )
    };
    read != 0 && animations == 0
}

/// Say why the window will not open with administrator rights.
#[cfg(windows)]
pub fn refuse_elevated_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
    };

    const MESSAGE: &str = "Rufust does not open as administrator.\n\n\
        Start it normally. After you confirm a write, Rufust asks Windows for administrator \
        approval for that one operation.\n\n\
        If this account runs every program as administrator, turn on User Account Control or \
        use a standard account.";
    eprintln!("{MESSAGE}");
    let text: Vec<u16> = MESSAGE.encode_utf16().chain([0]).collect();
    let title: Vec<u16> = "Rufust\0".encode_utf16().collect();
    // SAFETY: both strings are NUL-terminated and outlive the modal call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_shrinks_only_where_the_screen_is_short() {
        // 1920x1080 and larger at 100%.
        assert_eq!(height_for(1000.0), FULL_HEIGHT);
        // 1920x1080 at 150% with a 48-pixel taskbar and title bar.
        assert_eq!(height_for(1080.0 / 1.5 - 48.0 - 39.0), 633.0);
        // 1366x768 at 100%.
        assert_eq!(height_for(768.0 - 48.0 - 39.0), 681.0);
        // Never too short to hold the footer and some controls.
        assert_eq!(height_for(120.0), LEAST_HEIGHT);
        // CI's 800x488 screen, and 1080 rows under a forced scale of 2.
        assert_eq!(startup_height_for(488.0 - 88.0, 1.0), LEAST_HEIGHT);
        assert_eq!(startup_height_for(1080.0 - 88.0, 2.0), 496.0);
        assert_eq!(startup_height_for(1800.0 - 88.0, 1.25), FULL_HEIGHT);
        // 1366x768: 680 rows either way.
        assert_eq!(startup_height_for(768.0 - 88.0, 1.0), 680.0);
        assert_eq!(startup_height_for(768.0 - 88.0, 1.25) * 1.25, 680.0);
        // A whole number of physical pixels at every scale.
        assert_eq!(whole_pixels(633.0, 1.0), 633.0);
        assert_eq!(whole_pixels(633.0, 1.5), 632.0);
        assert_eq!(whole_pixels(FULL_HEIGHT, 1.25), FULL_HEIGHT);
        assert_eq!(whole_pixels(567.0, 1.75), 564.0);
    }
}
