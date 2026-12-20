//! Native window events that Slint does not deliver itself: files dropped on
//! the window (upstream's `WM_DROPFILES`), the cheat-mode key chords that
//! upstream's message loop handles before any control sees the key, and
//! changes to the system theme or the screen the window is on.
//!
//! The winit backend reports a drop as `WindowEvent::DroppedFile` on Windows
//! (OLE) and on X11 (XDND). winit has no drag-and-drop on Wayland, so a window
//! running natively on Wayland never sees a drop and the Select button stays
//! the way to choose an image there. Events are queued on a channel and
//! handled from a timer, so no application state is touched from inside
//! winit's event dispatch.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use i_slint_backend_winit::winit::event::{ElementState, WindowEvent};
use i_slint_backend_winit::winit::keyboard::Key;
use i_slint_backend_winit::winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use i_slint_backend_winit::{EventResult, WinitWindowAccessor};

use crate::shortcuts::{self, Context, Modifiers, Shortcut};

/// What the window reported.
#[derive(Debug, Eq, PartialEq)]
pub enum WindowAction {
    /// One file of a drop. A drop of several files arrives as several events.
    DroppedFile(PathBuf),
    Shortcut(Shortcut),
    /// The system theme, the scale, or the screen may have changed.
    DisplayChanged,
}

/// Watch `window`'s native events. Does nothing when the window is not backed
/// by winit.
pub fn install(window: &slint::Window, sender: Sender<WindowAction>) {
    let modifiers = Cell::new(Modifiers::default());
    let monitor = RefCell::new(None);
    window.on_winit_window_event(move |window, event| match event {
        // Taskbar, resolution, and contrast changes have no event of their
        // own; coming back from Settings brings focus with it.
        WindowEvent::ThemeChanged(_)
        | WindowEvent::ScaleFactorChanged { .. }
        | WindowEvent::Focused(true) => {
            let _ = sender.send(WindowAction::DisplayChanged);
            EventResult::Propagate
        }
        WindowEvent::Moved(_) => {
            let current = window.with_winit_window(|window| window.current_monitor());
            if monitor.replace(current.clone()) != current {
                let _ = sender.send(WindowAction::DisplayChanged);
            }
            EventResult::Propagate
        }
        WindowEvent::ModifiersChanged(state) => {
            let state = state.state();
            modifiers.set(Modifiers {
                ctrl: state.control_key(),
                alt: state.alt_key(),
                meta: state.super_key(),
            });
            EventResult::Propagate
        }
        WindowEvent::DroppedFile(path) => {
            let _ = sender.send(WindowAction::DroppedFile(path.clone()));
            EventResult::PreventDefault
        }
        WindowEvent::KeyboardInput { event, .. } => {
            let Key::Character(key) = event.key_without_modifiers() else {
                return EventResult::Propagate;
            };
            let Some(shortcut) = shortcuts::lookup(key.as_str(), modifiers.get()) else {
                return EventResult::Propagate;
            };
            if event.state == ElementState::Pressed && !event.repeat {
                let _ = sender.send(WindowAction::Shortcut(shortcut));
            }
            // A chord is never also typed into a field or pressed on a button.
            EventResult::PreventDefault
        }
        _ => EventResult::Propagate,
    });
}

/// Whether a dropped file is taken as the image. Like the Select button, it is
/// ignored while an operation or an image inspection runs, and behind any
/// dialog, so it never changes what a confirmation is asking about.
pub fn accepts_drop(context: Context) -> bool {
    !context.busy && !context.inspecting && !context.log_open && !context.other_modal_open
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_is_taken_only_when_the_select_button_would_work() {
        assert!(accepts_drop(Context::default()));
        for blocked in [
            Context {
                busy: true,
                ..Context::default()
            },
            Context {
                inspecting: true,
                ..Context::default()
            },
            Context {
                log_open: true,
                ..Context::default()
            },
            Context {
                other_modal_open: true,
                ..Context::default()
            },
        ] {
            assert!(!accepts_drop(blocked), "{blocked:?}");
        }
    }
}
