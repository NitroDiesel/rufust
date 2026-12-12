//! Rufust desktop — presentation only; destructive I/O stays in the helper.
//!
//! On Windows the same program, started elevated with `--elevated-worker`,
//! is that helper: it serves one request over the window's private pipes.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod confirmation;
mod desktop;
mod helper_client;
mod hotplug;
mod image_inspection;
mod regional;
mod session_log;
mod settings;
mod shortcuts;
mod state;
mod units;
mod window_events;
mod wue;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use helper_client::{RunningHelper, WorkerMessage};
use hotplug::BlockDeviceWatcher;
use rufust_core::plan::BadBlockPasses;
use rufust_helper_protocol::{HelperEvent, HelperResult};
use shortcuts::Shortcut;
use slint::{
    CloseRequestResponse, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel,
};
use window_events::WindowAction;

use state::{AppState, BootSelection, DeviceListLabel};

/// An image inspection's result, tagged with the generation that asked for it.
type InspectionResult = (
    u64,
    Result<rufust_image::ImageReport, rufust_image::ImageError>,
);

mod generated_ui {
    #![allow(clippy::todo, clippy::unwrap_used)]
    slint::include_modules!();
}
use generated_ui::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(windows)]
    if !rufust_platform::windows::restrict_dll_search() {
        return Err("could not restrict DLL search to System32".into());
    }
    #[cfg(windows)]
    {
        let arguments = std::env::args().collect::<Vec<_>>();
        if arguments.len() == 3 && arguments[1] == helper_client::WORKER_FLAG {
            std::process::exit(i32::from(rufust_helper::serve_pipe(&arguments[2])));
        }
    }
    if std::env::args_os().len() == 2
        && std::env::args_os()
            .nth(1)
            .is_some_and(|argument| argument == "--version" || argument == "-V")
    {
        println!("rufust {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // Match AppWindow's fixed size before Slint creates the GLX drawable. Like
    // upstream Rufus, the window can be minimized but not resized or maximized.
    // Other explicit backend selections retain Slint's normal selection behavior.
    let backend = std::env::var("SLINT_BACKEND").unwrap_or_default();
    if matches!(
        backend.to_ascii_lowercase().as_str(),
        "" | "winit" | "gl" | "femtovg" | "winit-gl" | "winit-femtovg"
    ) {
        let backend = i_slint_backend_winit::Backend::builder()
            .with_window_attributes_hook(|attributes| {
                use i_slint_backend_winit::winit::window::WindowButtons;
                let attributes = attributes
                    .with_resizable(false)
                    .with_enabled_buttons(WindowButtons::CLOSE | WindowButtons::MINIMIZE);
                let size = i_slint_backend_winit::winit::dpi::LogicalSize::new(560.0, 720.0);
                let scale = std::env::var("SLINT_SCALE_FACTOR")
                    .ok()
                    .and_then(|value| value.parse::<f32>().ok())
                    .filter(|scale| *scale > 0.0);
                if let Some(scale) = scale {
                    attributes.with_inner_size(size.to_physical::<u32>(f64::from(scale)))
                } else {
                    attributes.with_inner_size(size)
                }
            })
            .build()?;
        slint::platform::set_platform(Box::new(backend))?;
    }

    let ui = AppWindow::new()?;
    let state = Rc::new(RefCell::new(AppState::new()));
    let running_helper = Rc::new(RefCell::new(None::<RunningHelper>));
    let wue_session = Rc::new(RefCell::new(None::<WueSession>));
    let (helper_sender, helper_receiver) = mpsc::channel::<WorkerMessage>();
    let (checksum_sender, checksum_receiver) = mpsc::channel::<Result<String, String>>();
    let (image_sender, image_receiver) = mpsc::channel::<InspectionResult>();
    let (device_change_sender, device_change_receiver) = mpsc::sync_channel::<()>(1);
    let _device_watcher = match BlockDeviceWatcher::spawn(device_change_sender) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            state
                .borrow_mut()
                .push_log(format!("Automatic device detection unavailable: {error}"));
            None
        }
    };

    // Initial static lists
    ui.set_boot_choices(string_model(&[
        "Disk or ISO image",
        "Non bootable",
        "FreeDOS",
        "Windows To Go",
    ]));
    ui.set_cluster_choices(string_model(&[
        "Default",
        "512 bytes",
        "1024 bytes",
        "2048 bytes",
        "4096 bytes",
        "8192 bytes",
        "16 KB",
        "32 KB",
        "64 KB",
    ]));
    ui.set_bad_block_pass_choices(ModelRc::new(VecModel::from(
        BadBlockPasses::ALL
            .iter()
            .map(|passes| SharedString::from(passes.label()))
            .collect::<Vec<_>>(),
    )));
    ui.set_size_unit_choices(ModelRc::new(VecModel::from(
        units::SizeUnit::ALL
            .iter()
            .map(|unit| SharedString::from(unit.label()))
            .collect::<Vec<_>>(),
    )));
    ui.set_speed_unit_choices(ModelRc::new(VecModel::from(
        units::SpeedUnit::ALL
            .iter()
            .map(|unit| SharedString::from(unit.label()))
            .collect::<Vec<_>>(),
    )));
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    if cfg!(windows) {
        ui.set_privilege_note(
            "Destructive writes run in a separate worker that Windows elevates only after you approve it. The window itself never runs as administrator.".into(),
        );
    }
    // A saved choice yields to RUFUST_THEME, which a launcher or test sets.
    ui.set_dark_mode(state.borrow().settings.theme.is_dark(
        std::env::var("RUFUST_THEME").ok().as_deref(),
        desktop::prefers_dark(),
    ));
    ui.set_show_advanced(state.borrow().settings.show_advanced);
    let (action_sender, action_receiver) = mpsc::channel::<WindowAction>();
    window_events::install(ui.window(), action_sender);

    refresh_filesystems(&ui, &state.borrow());
    apply_state_to_ui(&ui, &state.borrow());
    refresh_devices_ui(&ui, &mut state.borrow_mut());

    let helper_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        let running_helper = Rc::clone(&running_helper);
        helper_timer.start(TimerMode::Repeated, Duration::from_millis(40), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            while let Ok(message) = helper_receiver.try_recv() {
                let mut st = state.borrow_mut();
                match message {
                    WorkerMessage::Event(event) => {
                        let terminal = match &event {
                            HelperEvent::Finished { result, .. } => Some(result.clone()),
                            _ => None,
                        };
                        st.handle_helper_event(&event);
                        if let Some(result) = terminal {
                            match result {
                                HelperResult::Success => st.finish_ok(),
                                HelperResult::Cancelled { .. } => st.cancel_operation(),
                                HelperResult::Failed { message, .. } => st.fail_operation(message),
                            }
                            running_helper.borrow_mut().take();
                        }
                    }
                    WorkerMessage::Failed(error) => {
                        if st.is_busy {
                            st.fail_operation(error);
                        }
                        running_helper.borrow_mut().take();
                    }
                    WorkerMessage::Cancelled => {
                        if st.is_busy {
                            st.cancel_operation();
                        }
                        running_helper.borrow_mut().take();
                    }
                }
                apply_state_to_ui(&ui, &st);
            }
        });
    }

    let checksum_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        checksum_timer.start(TimerMode::Repeated, Duration::from_millis(60), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            while let Ok(result) = checksum_receiver.try_recv() {
                let mut st = state.borrow_mut();
                match result {
                    Ok(message) => {
                        st.push_log(message.clone());
                        st.status_phase = "HASH".into();
                        st.status_operation = "Checksums ready".into();
                        st.status_line = message;
                        st.status_tone = "neutral".into();
                    }
                    Err(error) => {
                        st.push_log(format!("Checksum error: {error}"));
                        st.status_phase = "ERROR".into();
                        st.status_operation = "Checksum failed".into();
                        st.status_line = error;
                        st.status_tone = "error".into();
                    }
                }
                apply_state_to_ui(&ui, &st);
            }
        });
    }

    let image_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        image_timer.start(TimerMode::Repeated, Duration::from_millis(40), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            while let Ok((generation, result)) = image_receiver.try_recv() {
                let mut st = state.borrow_mut();
                if st.finish_image_inspection(generation, result) {
                    apply_state_to_ui(&ui, &st);
                    if st.close_after_inspection {
                        let _ = ui.hide();
                    }
                }
            }
        });
    }

    // Dropped files and cheat-mode chords, queued by the window's event filter.
    let window_action_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        let image_sender = image_sender.clone();
        window_action_timer.start(TimerMode::Repeated, Duration::from_millis(40), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut dropped = Vec::new();
            while let Ok(action) = action_receiver.try_recv() {
                match action {
                    WindowAction::DroppedFile(path) => dropped.push(path),
                    WindowAction::Shortcut(shortcut) => run_shortcut(&ui, &state, shortcut),
                }
            }
            // One image at a time, as upstream takes the first file of a drop.
            if let Some(path) = dropped.first() {
                accept_dropped_image(&ui, &state, &image_sender, path, dropped.len() - 1);
            }
        });
    }

    let device_change_timer = Timer::default();
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        let mut refresh_pending = false;
        device_change_timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            while device_change_receiver.try_recv().is_ok() {
                refresh_pending = true;
            }
            let mut st = state.borrow_mut();
            // Keep the exact device shown in a destructive confirmation stable;
            // the queued refresh runs as soon as the dialog or operation ends.
            if refresh_pending
                && !st.is_busy
                && !ui.get_show_confirm()
                && !ui.get_show_wue()
                && !ui.get_show_silent_warning()
                && !ui.get_show_iso_mode()
            {
                refresh_devices_ui(&ui, &mut st);
                refresh_pending = false;
            }
        });
    }

    // —— Callbacks ——
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_refresh_devices(move || {
            if let Some(ui) = ui_weak.upgrade() {
                refresh_devices_ui(&ui, &mut state.borrow_mut());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_device_selected(move |label| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if let Some(idx) = st
                    .devices
                    .iter()
                    .position(|d| d.list_label() == label.as_str())
                {
                    let had_placeholder = st.selected_device.is_none();
                    st.select_device(idx);
                    ui.set_selected_device(
                        i32::try_from(idx).unwrap_or(i32::MAX) + i32::from(had_placeholder),
                    );
                }
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_boot_selected(move |value| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.select_boot(BootSelection::from_label(&value));
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let image_sender = image_sender.clone();
        ui.on_select_image(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if state.borrow().is_busy || state.borrow().image_inspecting {
                    return;
                }
                match desktop::pick_image_file() {
                    Ok(Some(path)) => {
                        begin_inspection(&ui, &mut state.borrow_mut(), &image_sender, path);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let mut st = state.borrow_mut();
                        st.status_phase = "ERROR".into();
                        st.status_operation = "File chooser failed".into();
                        st.status_line = error.clone();
                        st.status_tone = "error".into();
                        st.push_log(error);
                        apply_state_to_ui(&ui, &st);
                    }
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_partition_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.select_partition_scheme(&v);
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_target_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.target_system_label = v.to_string();
                st.recompute();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_filesystem_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.filesystem_label = v.to_string();
                st.recompute();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_cluster_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                state.borrow_mut().cluster_label = v.to_string();
                apply_state_to_ui(&ui, &state.borrow());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_bad_block_passes_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                state.borrow_mut().bad_block_passes =
                    BadBlockPasses::from_label(&v).unwrap_or_default();
                apply_state_to_ui(&ui, &state.borrow());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_size_unit_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                state
                    .borrow_mut()
                    .set_display_units(units::SizeUnit::from_label(&v), None);
                apply_state_to_ui(&ui, &state.borrow());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_speed_unit_selected(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                state
                    .borrow_mut()
                    .set_display_units(None, units::SpeedUnit::from_label(&v));
                apply_state_to_ui(&ui, &state.borrow());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_option_changed(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.quick_format = ui.get_quick_format();
                st.check_bad_blocks = ui.get_check_bad_blocks();
                st.read_extended_label(ui.get_extended_label());
                st.verify_write = ui.get_verify_write();
                // Upstream reports this checkbox like its Alt+F chord.
                let hdd_changed = st.list_usb_hdd != ui.get_list_usb_hdd();
                st.list_usb_hdd = ui.get_list_usb_hdd();
                if hdd_changed {
                    let message =
                        shortcuts::toggle_message(Shortcut::ListUsbHardDrives, st.list_usb_hdd);
                    st.push_log(message);
                }
                st.list_fixed_disks = ui.get_list_fixed_disks();
                sync_bios_options(&ui, &mut st);
                st.volume_label = ui.get_volume_label().to_string();
                st.recompute();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_uefi_validation_changed(move |enabled| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.set_uefi_validation(enabled);
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        // Sync every keystroke so later UI refreshes cannot restore an old label.
        // Only the note is refreshed here; resetting the text would move the caret.
        ui.on_volume_label_edited(move |text| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.edit_volume_label(&text);
                ui.set_volume_label_note(st.volume_label_note().into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_persistence_changed(move |v| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.persistence_gb = v as f64;
                st.recompute();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let wue_session = Rc::clone(&wue_session);
        ui.on_start_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                st.volume_label = ui.get_volume_label().to_string();
                st.quick_format = ui.get_quick_format();
                st.check_bad_blocks = ui.get_check_bad_blocks();
                st.read_extended_label(ui.get_extended_label());
                st.verify_write = ui.get_verify_write();
                sync_bios_options(&ui, &mut st);
                st.windows_customization = None;
                st.hybrid_iso_mode = false;
                st.recompute();
                if st.build_confirm().is_ok() {
                    // Upstream asks how to write an ISOHybrid first.
                    if let Some(iso) = st.hybrid_prompt() {
                        ui.set_iso_mode_available(iso.is_ok());
                        ui.set_iso_mode_reason(iso.err().unwrap_or_default().into());
                        ui.set_show_iso_mode(true);
                        return;
                    }
                }
                continue_start(&ui, &mut st, &mut wue_session.borrow_mut());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let wue_session = Rc::clone(&wue_session);
        ui.on_iso_mode_accepted(move |iso| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_iso_mode(false);
                let mut st = state.borrow_mut();
                st.hybrid_iso_mode = iso;
                st.push_log(format!(
                    "Writing the ISOHybrid in {} mode",
                    if iso { "ISO Image" } else { "DD Image" }
                ));
                st.recompute();
                continue_start(&ui, &mut st, &mut wue_session.borrow_mut());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_iso_mode_rejected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_iso_mode(false);
                let mut st = state.borrow_mut();
                st.hybrid_iso_mode = false;
                st.recompute();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let wue_session = Rc::clone(&wue_session);
        ui.on_wue_toggled(move |index, on| {
            if let Some(ui) = ui_weak.upgrade() {
                let mut session = wue_session.borrow_mut();
                let Some(session) = session.as_mut() else {
                    return;
                };
                let Some(&option) = session.prompt.options.get(index as usize) else {
                    return;
                };
                session.selection.retain(|selected| *selected != option);
                if on {
                    session.selection.push(option);
                }
                if !wue::silent_allowed(&session.selection) {
                    session
                        .selection
                        .retain(|selected| *selected != wue::WueOption::SilentInstall);
                }
                set_wue_rows(&ui, session);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let wue_session = Rc::clone(&wue_session);
        ui.on_wue_accepted(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let silent = wue_session.borrow().as_ref().is_some_and(|session| {
                    session.selection.contains(&wue::WueOption::SilentInstall)
                });
                if silent {
                    ui.set_show_silent_warning(true);
                } else {
                    finish_wue(&ui, &mut state.borrow_mut(), &mut wue_session.borrow_mut());
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let wue_session = Rc::clone(&wue_session);
        ui.on_silent_accepted(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_silent_warning(false);
                finish_wue(&ui, &mut state.borrow_mut(), &mut wue_session.borrow_mut());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_silent_rejected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                // Back to the options, as upstream returns to its dialog.
                ui.set_show_silent_warning(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let wue_session = Rc::clone(&wue_session);
        ui.on_wue_rejected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_wue(false);
                wue_session.borrow_mut().take();
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_confirm_rejected(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_confirm(false);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let helper_sender = helper_sender.clone();
        let running_helper = Rc::clone(&running_helper);
        ui.on_confirm_accepted(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_confirm(false);
                let mut st = state.borrow_mut();
                let request = match st.build_helper_request() {
                    Ok(r) => r,
                    Err(e) => {
                        st.fail_operation(e);
                        apply_state_to_ui(&ui, &st);
                        return;
                    }
                };
                let launched = match &st.backend {
                    Ok(backend) => helper_client::launch(backend, &request, helper_sender.clone()),
                    Err(reason) => Err(reason.clone()),
                };
                match launched {
                    Ok(process) => {
                        st.begin_operation();
                        running_helper.borrow_mut().replace(process);
                    }
                    Err(error) => st.fail_operation(error),
                }
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let running_helper = Rc::clone(&running_helper);
        ui.on_cancel_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if let Some(process) = running_helper.borrow().as_ref() {
                    if let Err(error) = process.cancel() {
                        st.push_log(error);
                    }
                }
                st.push_log("Cancel requested.".into());
                st.status_line = "Stopping at the current I/O boundary…".into();
                apply_state_to_ui(&ui, &st);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_log(move || {
            if let Some(ui) = ui_weak.upgrade() {
                toggle_log(&ui, &state.borrow());
            }
        });
    }
    {
        // Upstream's IDC_LOG_SAVE: write the log to a file the user chooses.
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_save_log(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let lines = state.borrow().log.clone();
                if lines.is_empty() {
                    return;
                }
                let note = match desktop::pick_log_save_path(session_log::FILE_NAME) {
                    Ok(Some(path)) => match session_log::save(&path, &lines) {
                        Ok(()) => format!("Saved to {}", path.display()),
                        Err(error) => format!("Could not save the log: {error}"),
                    },
                    Ok(None) => return,
                    Err(error) => error,
                };
                ui.set_log_note(note.into());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_toggle_about(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_show_about(!ui.get_show_about());
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_advanced(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let show = !ui.get_show_advanced();
                ui.set_show_advanced(show);
                state.borrow_mut().set_show_advanced(show);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        let checksum_sender = checksum_sender.clone();
        ui.on_compute_checksums(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if st.image_inspecting || st.is_busy {
                    return;
                }
                let Some(path) = st.image_path.clone() else {
                    st.status_line = "Select an image before computing checksums.".into();
                    apply_state_to_ui(&ui, &st);
                    return;
                };
                st.status_phase = "HASH".into();
                st.status_operation = "Computing checksums…".into();
                st.status_line = format!("Reading {}…", path.display());
                apply_state_to_ui(&ui, &st);
                let sender = checksum_sender.clone();
                std::thread::spawn(move || {
                    let result = rufust_image::compute_checksums(&path, true, true, true, true)
                        .map(|sums| {
                            format!(
                                "MD5 {}\nSHA-1 {}\nSHA-256 {}\nSHA-512 {}",
                                sums.md5.unwrap_or_default(),
                                sums.sha1.unwrap_or_default(),
                                sums.sha256.unwrap_or_default(),
                                sums.sha512.unwrap_or_default()
                            )
                        })
                        .map_err(|error| error.to_string());
                    if sender.send(result).is_err() {
                        // The UI has already closed.
                    }
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = state.clone();
        ui.on_toggle_theme(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let dark = !ui.get_dark_mode();
                ui.set_dark_mode(dark);
                state.borrow_mut().remember_theme(dark);
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.on_close_clicked(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let mut st = state.borrow_mut();
                if st.image_inspecting {
                    st.close_after_inspection = true;
                    st.cancel_image_inspection();
                } else if !st.is_busy {
                    let _ = ui.hide();
                }
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        let state = Rc::clone(&state);
        ui.window().on_close_requested(move || {
            let mut st = state.borrow_mut();
            if st.is_busy {
                st.status_line =
                    "A device operation is active. Cancel it safely before closing Rufust.".into();
                if let Some(ui) = ui_weak.upgrade() {
                    apply_state_to_ui(&ui, &st);
                }
                CloseRequestResponse::KeepWindowShown
            } else if st.image_inspecting {
                st.close_after_inspection = true;
                st.cancel_image_inspection();
                CloseRequestResponse::KeepWindowShown
            } else {
                CloseRequestResponse::HideWindow
            }
        });
    }

    let result = ui.run();
    // The window is closed; with the persistent log on, keep this session's.
    state.borrow().persist_session_log();
    result?;
    Ok(())
}

/// Start inspecting a chosen or dropped image on its own thread. The result
/// comes back through `image_sender` and the image timer.
fn begin_inspection(
    ui: &AppWindow,
    st: &mut AppState,
    image_sender: &mpsc::Sender<InspectionResult>,
    path: PathBuf,
) {
    let Some((generation, cancel)) = st.begin_image_inspection(path.clone()) else {
        return;
    };
    apply_state_to_ui(ui, st);
    let sender = image_sender.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("image-inspection".into())
        .spawn(move || {
            let result = image_inspection::inspect(&path, &cancel);
            let _ = sender.send((generation, result));
        })
    {
        st.finish_image_inspection(generation, Err(rufust_image::ImageError::Io(error)));
        apply_state_to_ui(ui, st);
    }
}

/// What the window is doing, for the shortcut and drop guards.
fn window_context(ui: &AppWindow, st: &AppState) -> shortcuts::Context {
    shortcuts::Context {
        busy: st.is_busy,
        inspecting: st.image_inspecting,
        log_open: ui.get_show_log(),
        other_modal_open: ui.get_show_confirm()
            || ui.get_show_about()
            || ui.get_show_wue()
            || ui.get_show_silent_warning(),
    }
}

/// A file dropped on the window (upstream's `WM_DROPFILES`) goes through the
/// same inspection as one chosen with Select, and is ignored whenever Select
/// would be unavailable.
fn accept_dropped_image(
    ui: &AppWindow,
    state: &Rc<RefCell<AppState>>,
    image_sender: &mpsc::Sender<InspectionResult>,
    path: &Path,
    ignored_files: usize,
) {
    let mut st = state.borrow_mut();
    if !window_events::accepts_drop(window_context(ui, &st)) {
        st.push_log("Dropped file ignored: an operation or dialog is open.".into());
        return;
    }
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        st.push_log(format!(
            "Dropped item ignored: '{}' is not a file.",
            path.display()
        ));
        apply_state_to_ui(ui, &st);
        return;
    }
    if ignored_files > 0 {
        st.push_log(format!(
            "Only one image can be selected: ignoring {ignored_files} more dropped file(s)."
        ));
    }
    // Upstream's "Image provided" line, then the same steps as Select.
    st.push_log(format!("Image provided: '{}'", path.display()));
    st.prepare_for_dropped_image();
    begin_inspection(ui, &mut st, image_sender, path.to_path_buf());
}

/// Open or close the Log window. It shows a note when the persistent log is
/// on, so the user can see their log will be written to disk.
fn toggle_log(ui: &AppWindow, st: &AppState) {
    ui.set_log_note(log_note(st).into());
    ui.set_show_log(!ui.get_show_log());
}

fn log_note(st: &AppState) -> String {
    if st.settings.persistent_log {
        format!(
            "Persistent log on: appended to {} on exit",
            session_log::FILE_NAME
        )
    } else {
        String::new()
    }
}

/// Run a cheat-mode chord (see `shortcuts`), unless the window is in a state
/// where it must not act. Each toggle writes upstream's "<feature> enabled"
/// or "<feature> disabled" line to the log and the status line.
fn run_shortcut(ui: &AppWindow, state: &Rc<RefCell<AppState>>, shortcut: Shortcut) {
    let mut st = state.borrow_mut();
    if !shortcut.allowed(window_context(ui, &st)) {
        return;
    }
    let toggled = match shortcut {
        Shortcut::ToggleLog => {
            toggle_log(ui, &st);
            return;
        }
        Shortcut::PersistentLog => {
            let on = st.toggle_persistent_log();
            ui.set_log_note(log_note(&st).into());
            on
        }
        Shortcut::ListUsbHardDrives => {
            let on = !ui.get_list_usb_hdd();
            ui.set_list_usb_hdd(on);
            st.list_usb_hdd = on;
            on
        }
        Shortcut::RufusMbr => st.toggle_rufus_mbr(),
        Shortcut::ExpertMode => st.toggle_expert_mode(),
        Shortcut::DarkMode => {
            let dark = !ui.get_dark_mode();
            ui.set_dark_mode(dark);
            st.remember_theme(dark);
            dark
        }
    };
    let message = shortcuts::toggle_message(shortcut, toggled);
    st.push_log(message.clone());
    if !st.is_busy {
        st.status_line = message;
    }
    if shortcut == Shortcut::ListUsbHardDrives {
        // Rescans, then shows the status line and log with the new list.
        refresh_devices_ui(ui, &mut st);
    } else {
        apply_state_to_ui(ui, &st);
    }
}

/// The open Windows User Experience dialog.
struct WueSession {
    prompt: state::WuePrompt,
    selection: Vec<wue::WueOption>,
}

fn open_wue(ui: &AppWindow, slot: &mut Option<WueSession>, prompt: state::WuePrompt) {
    ui.set_wue_username(prompt.username.as_str().into());
    let editions: Vec<&str> = prompt.editions.iter().map(String::as_str).collect();
    ui.set_wue_editions(string_model(&editions));
    ui.set_wue_edition(
        prompt
            .editions
            .get(prompt.edition)
            .map(String::as_str)
            .unwrap_or_default()
            .into(),
    );
    let mut session = WueSession {
        selection: prompt.selected.clone(),
        prompt,
    };
    if !wue::silent_allowed(&session.selection) {
        session
            .selection
            .retain(|selected| *selected != wue::WueOption::SilentInstall);
    }
    set_wue_rows(ui, &session);
    *slot = Some(session);
    ui.set_show_wue(true);
}

/// Rows in upstream's order; Tab visits each enabled checkbox and the
/// field that follows it, then Cancel and OK.
fn set_wue_rows(ui: &AppWindow, session: &WueSession) {
    use wue::WueOption;
    let silent_allowed = wue::silent_allowed(&session.selection);
    let mut next_slot = 0;
    let mut take_slot = |focusable: bool| {
        if focusable {
            next_slot += 1;
            next_slot - 1
        } else {
            -1
        }
    };
    let rows: Vec<WueRow> = session
        .prompt
        .options
        .iter()
        .map(|&option| {
            let (label, detail) = option.text();
            let enabled = option != WueOption::SilentInstall || silent_allowed;
            let kind = match option {
                WueOption::LocalAccount => "username",
                WueOption::SilentInstall => "edition",
                _ => "",
            };
            let slot = take_slot(enabled);
            let control_slot = take_slot(enabled && !kind.is_empty());
            WueRow {
                label: label.into(),
                detail: detail.into(),
                checked: session.selection.contains(&option),
                enabled,
                kind: kind.into(),
                slot,
                control_slot,
            }
        })
        .collect();
    ui.set_wue_slot_count(next_slot + 2);
    update_rows(ui, rows);
}

/// Update the shown rows in place: replacing the model would recreate them
/// and drop keyboard focus from the option just toggled.
fn update_rows(ui: &AppWindow, rows: Vec<WueRow>) {
    let current = ui.get_wue_rows();
    if let Some(model) = current.as_any().downcast_ref::<VecModel<WueRow>>() {
        if model.row_count() == rows.len() {
            for (index, row) in rows.into_iter().enumerate() {
                if model.row_data(index).as_ref() != Some(&row) {
                    model.set_row_data(index, row);
                }
            }
            return;
        }
    }
    ui.set_wue_rows(ModelRc::new(VecModel::from(rows)));
}

fn finish_wue(ui: &AppWindow, st: &mut AppState, slot: &mut Option<WueSession>) {
    ui.set_show_wue(false);
    let Some(session) = slot.take() else {
        return;
    };
    let edition = ui.get_wue_edition();
    let edition = session
        .prompt
        .editions
        .iter()
        .position(|name| name.as_str() == edition.as_str())
        .unwrap_or(session.prompt.edition);
    st.accept_wue(
        &session.prompt,
        &session.selection,
        &ui.get_wue_username(),
        edition,
    );
    match &st.windows_customization {
        Some(customization) => {
            let lines = wue::summary(customization);
            for line in lines.lines() {
                st.push_log(line.to_owned());
            }
        }
        None => st.push_log("Note: No Windows User Experience options selected".into()),
    }
    show_confirm(ui, st);
}

/// After the write mode is settled: the Windows User Experience dialog
/// where upstream shows one, then the destructive confirmation.
fn continue_start(ui: &AppWindow, st: &mut AppState, wue_session: &mut Option<WueSession>) {
    if st.build_confirm().is_ok() {
        // Upstream asks before the destructive confirmation.
        let expert = st.expert(ui.get_show_advanced());
        if let Some(prompt) = st.wue_prompt(expert) {
            open_wue(ui, wue_session, prompt);
            return;
        }
    }
    show_confirm(ui, st);
}

/// The destructive confirmation, or why Start cannot proceed.
fn show_confirm(ui: &AppWindow, st: &mut AppState) {
    match st.build_confirm() {
        Ok(body) => {
            ui.set_confirm_title(st.action_name().into());
            ui.set_confirm_body(body.into());
            ui.set_show_confirm(true);
        }
        Err(msg) => {
            st.push_log(format!("Cannot start: {msg}"));
            ui.set_status_line(msg.into());
            ui.set_status_tone("error".into());
            apply_state_to_ui(ui, st);
        }
    }
}

fn string_model(items: &[&str]) -> ModelRc<SharedString> {
    let v: Vec<SharedString> = items.iter().map(|s| SharedString::from(*s)).collect();
    ModelRc::new(VecModel::from(v))
}

fn refresh_filesystems(ui: &AppWindow, state: &AppState) {
    let labels: Vec<SharedString> = state
        .available_filesystems()
        .into_iter()
        .map(SharedString::from)
        .collect();
    ui.set_filesystem_choices(ModelRc::new(VecModel::from(labels)));
}

fn refresh_devices_ui(ui: &AppWindow, state: &mut AppState) {
    state.list_usb_hdd = ui.get_list_usb_hdd();
    state.list_fixed_disks = ui.get_list_fixed_disks();
    state.refresh_devices();
    let mut labels: Vec<SharedString> = state
        .devices
        .iter()
        .map(|d| SharedString::from(d.list_label()))
        .collect();
    if labels.is_empty() {
        ui.set_device_labels(ModelRc::new(VecModel::from(vec![SharedString::from(
            "No removable devices",
        )])));
        ui.set_selected_device(0);
    } else {
        if state.selected_device.is_none() {
            labels.insert(0, SharedString::from("Select a device"));
        }
        ui.set_device_labels(ModelRc::new(VecModel::from(labels)));
        ui.set_selected_device(
            state
                .selected_device
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(0),
        );
    }
    apply_state_to_ui(ui, state);
}

/// Take "Add fixes for old BIOSes" from its control. While it is disabled the
/// control shows unchecked and the user's earlier choice is kept, as upstream
/// does, so only an enabled control is read.
fn sync_bios_options(ui: &AppWindow, state: &mut AppState) {
    if state.old_bios_fixes_available() {
        state.old_bios_fixes = ui.get_old_bios_fixes();
    }
}

fn apply_state_to_ui(ui: &AppWindow, state: &AppState) {
    refresh_filesystems(ui, state);
    ui.set_partition_choices(string_model(&state.partition_choices()));
    ui.set_target_choices(string_model(&state.target_choices()));
    if let Some(dev) = state.selected() {
        ui.set_device_name(dev.display_name.clone().into());
        ui.set_device_path(dev.node.display().to_string().into());
        ui.set_device_capacity(rufust_image::format_size(dev.fingerprint.size_bytes).into());
        ui.set_device_warning(state::device_warning(dev).unwrap_or_default().into());
    } else {
        ui.set_device_name("No device selected".into());
        ui.set_device_path("—".into());
        ui.set_device_capacity("—".into());
        ui.set_device_warning("".into());
    }

    ui.set_boot_selection(state.boot_selection.label().into());
    ui.set_image_path(
        state
            .image_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_image_summary(state.image_summary.clone().into());
    ui.set_image_notes(state.image_notes.clone().into());
    ui.set_partition_scheme(state.partition_scheme_label.clone().into());
    ui.set_target_system(state.target_system_label.clone().into());
    ui.set_filesystem(state.filesystem_label.clone().into());
    ui.set_cluster_size(state.cluster_label.clone().into());
    ui.set_volume_label(state.volume_label.clone().into());
    ui.set_volume_label_note(state.volume_label_note().into());
    ui.set_uefi_validation_available(state.uefi_validation_available());
    ui.set_uefi_media_validation(state.uefi_validation_checked());
    ui.set_bad_block_passes(state.bad_block_passes.label().into());
    ui.set_extended_label_enabled(state.extended_label_applies());
    ui.set_extended_label(state.extended_label && state.extended_label_applies());
    ui.set_persistence_enabled(state.persistence_enabled);
    ui.set_persistence_max_gb(state.persistence_max_gb as f32);
    ui.set_persistence_gb(state.persistence_gb as f32);
    ui.set_can_start(state.can_start);
    ui.set_image_inspecting(state.image_inspecting);
    ui.set_is_busy(state.is_busy);
    ui.set_status_phase(state.status_phase.clone().into());
    ui.set_status_operation(state.status_operation.clone().into());
    ui.set_status_progress(state.status_progress as f32);
    ui.set_status_telemetry(state.status_telemetry.clone().into());
    ui.set_size_unit(state.settings.size_unit.label().into());
    ui.set_speed_unit(state.settings.speed_unit.label().into());
    ui.set_status_tone(state.status_tone.clone().into());
    ui.set_status_active(state.status_active);
    ui.set_status_line(state.status_line.clone().into());
    ui.set_log_text(state.log.join("\n").into());
    ui.set_capability_hint(state.capability_hint.clone().into());
    let fixes = state.old_bios_fixes_available();
    ui.set_old_bios_fixes_enabled(fixes);
    ui.set_old_bios_fixes(fixes && state.old_bios_fixes);
    ui.set_old_bios_fixes_note(state.old_bios_fixes_note().into());
}
