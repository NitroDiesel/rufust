//! Opens the window at the height its screen has room for.
//!
//! The screen is known only once the event loop runs, and the window must have
//! its final size when it is created: a GLX drawable keeps the first size it
//! is given, so a window that shrinks right after it opens shows a black strip
//! and loses its footer. The backend therefore shows the window from the event
//! loop's first callback, which comes before any native window exists.

use std::cell::RefCell;
use std::rc::Rc;

use i_slint_backend_winit::winit::event_loop::ActiveEventLoop;
use i_slint_backend_winit::{CustomApplicationHandler, EventResult};
use slint::{ComponentHandle, PlatformError};

use crate::{desktop, AppWindow};

/// Shared by `main` and the backend, which is built before the window.
#[derive(Clone, Default)]
pub struct Opening(Rc<RefCell<Pending>>);

#[derive(Default)]
struct Pending {
    window: Option<slint::Weak<AppWindow>>,
    error: Option<PlatformError>,
}

impl Opening {
    /// Show `ui` and run the event loop until it closes.
    pub fn run(&self, ui: &AppWindow) -> Result<(), PlatformError> {
        self.0.borrow_mut().window = Some(ui.as_weak());
        slint::run_event_loop()?;
        if let Some(error) = self.0.borrow_mut().error.take() {
            return Err(error);
        }
        ui.hide()
    }
}

impl CustomApplicationHandler for Opening {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        let window = self.0.borrow_mut().window.take();
        if let Some(ui) = window.and_then(|window| window.upgrade()) {
            let height = desktop::startup_height(event_loop);
            ui.set_fit_height(height);
            ui.window()
                .set_size(slint::LogicalSize::new(desktop::WIDTH, height));
            if let Err(error) = ui.show() {
                self.0.borrow_mut().error = Some(error);
                event_loop.exit();
            }
        }
        EventResult::Propagate
    }
}
