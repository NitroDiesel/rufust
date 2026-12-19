//! Non-destructive visual fixture. No device discovery or helper callbacks.
//! `--format` shows a plain format, `--long` a path that scrolls, `--windows`
//! a Windows path, and `--short` the smallest supported window.
#[allow(dead_code)]
#[path = "../src/confirmation.rs"]
mod confirmation;
mod generated_ui {
    #![allow(clippy::todo, clippy::unwrap_used)]
    slint::include_modules!();
}
use slint::ComponentHandle;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let height = if std::env::args().any(|arg| arg == "--short") {
        400.0
    } else {
        720.0
    };
    let scale: f64 = std::env::var("SLINT_SCALE_FACTOR")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1.0);
    let backend = i_slint_backend_winit::Backend::builder()
        .with_window_attributes_hook(move |attributes| {
            attributes.with_resizable(false).with_inner_size(
                i_slint_backend_winit::winit::dpi::LogicalSize::new(560.0, height)
                    .to_physical::<f64>(scale),
            )
        })
        .build()?;
    slint::platform::set_platform(Box::new(backend))?;
    let ui = generated_ui::AppWindow::new()?;
    ui.set_fit_height(height as f32);
    let action = if std::env::args().any(|arg| arg == "--format") {
        "Format device"
    } else {
        "Write image"
    };
    let mut body = rufust_core::safety::confirmation_message(
        action,
        "Preview USB device (synthetic)",
        "/dev/preview-only",
        "32.0 GB",
        Some("PREVIEW-NOT-A-DEVICE"),
    );
    body.push_str("\n\n");
    body.push_str(&confirmation::existing_partitions(Some(2)));
    if action == "Write image" {
        body.push_str("\n\n");
        body.push_str(&confirmation::source_details(
            &rufust_core::plan::ImageSource {
                path: if std::env::args().any(|arg| arg == "--long") {
                    format!(
                        "/images/{}recovery-disk.vhdx",
                        "nested-directory-for-keyboard-scroll-check/".repeat(12)
                    )
                    .into()
                } else if std::env::args().any(|arg| arg == "--windows") {
                    r"C:\Users\Preview\Downloads\Operating system images\Win11_25H2_English_International_x64_with_a_long_name.vhdx".into()
                } else {
                    "/images/recovery-disk-with-a-long-descriptive-filename.vhdx".into()
                },
                kind: rufust_core::plan::ImageSourceKind::Vhdx,
                size_bytes: 8 * 1024 * 1024,
                decompressed_size_bytes: Some(16 * 1024 * 1024),
                sha256: None,
            },
        ));
        body.push_str("\n\nBad-block testing will overwrite all data and take a long time.\n\nEnd of preview details.");
    }
    ui.set_dark_mode(std::env::var("RUFUST_THEME").as_deref() == Ok("dark"));
    ui.set_confirm_title(action.into());
    let body: Vec<_> = confirmation::paragraphs(&body)
        .map(|(text, has_path)| generated_ui::ConfirmParagraph {
            text: text.into(),
            has_path,
        })
        .collect();
    ui.set_confirm_body(slint::ModelRc::new(slint::VecModel::from(body)));
    ui.set_show_confirm(true);
    ui.on_refresh_devices(|| {
        eprintln!("background refresh escaped the modal");
        std::process::exit(2);
    });
    ui.on_confirm_accepted(|| {
        println!("Preview accepted; no operation was run.");
        let _ = slint::quit_event_loop();
    });
    ui.on_confirm_rejected(|| {
        println!("Preview cancelled.");
        let _ = slint::quit_event_loop();
    });
    ui.run()?;
    Ok(())
}
