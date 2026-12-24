//! Keyboard focus and clicks in the real window, on Slint's headless testing
//! backend. No desktop window opens, so nothing outside a test can activate or
//! deactivate it; a test that needs that sends the event itself.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};

use crate::state::AppState;
use crate::{apply_state_to_ui, apply_status, AppWindow};

struct Workbench {
    ui: AppWindow,
    state: Rc<RefCell<AppState>>,
    pointer: Cell<LogicalPosition>,
    cancelled: Rc<Cell<u32>>,
    closed: Rc<Cell<u32>>,
}

impl Workbench {
    /// The window with the confirmation's and Cancel's effect on the state,
    /// but no worker behind them.
    fn open() -> Self {
        i_slint_backend_testing::init_no_event_loop();
        let ui = AppWindow::new().expect("window");
        let state = Rc::new(RefCell::new(AppState::new()));
        let (cancelled, closed) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        {
            let (ui_weak, state) = (ui.as_weak(), Rc::clone(&state));
            ui.on_confirm_accepted(move || {
                let ui = ui_weak.unwrap();
                ui.set_show_confirm(false);
                state.borrow_mut().begin_operation();
                apply_state_to_ui(&ui, &state.borrow());
            });
        }
        {
            let (ui_weak, state) = (ui.as_weak(), Rc::clone(&state));
            let cancelled = Rc::clone(&cancelled);
            ui.on_cancel_clicked(move || {
                cancelled.set(cancelled.get() + 1);
                state.borrow_mut().request_cancel();
                apply_status(&ui_weak.unwrap(), &state.borrow());
            });
        }
        {
            let closed = Rc::clone(&closed);
            ui.on_close_clicked(move || closed.set(closed.get() + 1));
        }
        apply_state_to_ui(&ui, &state.borrow());
        ui.show().expect("show");
        let workbench = Self {
            ui,
            state,
            pointer: Cell::new(LogicalPosition::new(1.0, 1.0)),
            cancelled,
            closed,
        };
        workbench.settle();
        workbench
    }

    /// What the event loop does between events: create the parts that became
    /// visible, then run the change handlers.
    fn settle(&self) {
        for _ in 0..2 {
            self.ui.window().dispatch_event(WindowEvent::PointerMoved {
                position: self.pointer.get(),
            });
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(40));
        }
    }

    fn press_key(&self, key: impl Into<SharedString>) {
        let text = key.into();
        let window = self.ui.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }

    fn pointer_down(&self) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::PointerPressed {
                position: self.pointer.get(),
                button: PointerEventButton::Left,
            });
        self.settle();
    }

    fn pointer_up(&self) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::PointerReleased {
                position: self.pointer.get(),
                button: PointerEventButton::Left,
            });
        self.settle();
    }

    fn set_active(&self, active: bool) {
        self.ui
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(active));
        self.settle();
    }

    /// Accept the confirmation from the keyboard: its Cancel has the focus.
    fn start_operation(&self) {
        self.ui.set_show_confirm(true);
        self.settle();
        self.press_key(Key::Tab);
        self.press_key(" ");
        assert!(self.ui.get_is_busy(), "the confirmation was not accepted");
    }

    fn finish_operation(&self) {
        self.state.borrow_mut().finish_ok();
        apply_state_to_ui(&self.ui, &self.state.borrow());
        self.settle();
    }

    /// How often Cancel and Close were pressed.
    fn presses(&self) -> (u32, u32) {
        (self.cancelled.get(), self.closed.get())
    }

    /// Leave the pointer on Close: the first button from the right that takes
    /// a click, since nothing can start.
    fn point_at_close(&self) {
        let window = self.ui.window();
        let size = window.size().to_logical(window.scale_factor());
        let mut position = LogicalPosition::new(size.width, size.height - 30.0);
        while self.closed.get() == 0 {
            position.x -= 10.0;
            assert!(position.x > 0.0, "no Close button");
            self.pointer.set(position);
            self.pointer_down();
            self.pointer_up();
        }
        self.closed.set(0);
    }
}

/// Issue #49: Cancel took the focus while Slint measured the footer, which
/// panicked with "Recursion detected".
#[test]
fn a_started_operation_focuses_cancel() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (1, 0));
}

#[test]
fn focus_moves_from_cancel_to_close_when_the_operation_ends() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.finish_operation();
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (0, 1));
}

#[test]
fn focus_stays_in_the_footer_through_a_cancellation() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.press_key(" ");
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (1, 0), "Cancelling… takes no press");
    workbench.finish_operation();
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (1, 1));
}

#[test]
fn a_finished_operation_leaves_focus_the_user_moved() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.press_key(Key::Backtab);
    workbench.finish_operation();
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (0, 0), "the focus moved to Close");
    // The theme list, just before Close, still has it.
    workbench.press_key(Key::Escape);
    workbench.press_key(Key::Tab);
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (0, 1));
}

/// A write often ends while the user is in another window. Slint reports no
/// focused control then, and restores the last one when the window returns.
#[test]
fn focus_moves_to_close_when_the_operation_ends_in_the_background() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.set_active(false);
    workbench.finish_operation();
    workbench.set_active(true);
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (0, 1));
}

/// On X11 the modifiers held on return, such as Alt after Alt+Tab, arrive before
/// any change handler runs. Slint drops the focus when a key arrives while a
/// hidden control has it, so Close must have it before the window returns.
#[test]
fn a_modifier_held_on_return_keeps_the_focus_on_close() {
    let workbench = Workbench::open();
    workbench.start_operation();
    workbench.set_active(false);
    workbench.finish_operation();
    let window = workbench.ui.window();
    let alt = SharedString::from(Key::Alt);
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.dispatch_event(WindowEvent::KeyPressed { text: alt.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text: alt });
    workbench.settle();
    workbench.press_key(" ");
    assert_eq!(workbench.presses(), (0, 1));
}

/// Issue #50: Cancel and Close share a place, so the release landed on Close
/// and quit Rufust.
#[test]
fn releasing_a_press_on_cancel_after_the_operation_ends_does_not_close() {
    let workbench = Workbench::open();
    workbench.point_at_close();
    workbench.start_operation();
    workbench.pointer_down();
    workbench.pointer_up();
    assert_eq!(workbench.presses(), (1, 0), "the pointer is on Cancel");
    workbench.finish_operation();

    workbench.start_operation();
    workbench.pointer_down();
    workbench.finish_operation();
    workbench.pointer_up();
    assert_eq!(workbench.presses(), (1, 0));

    // A press of its own still closes.
    workbench.pointer_down();
    workbench.pointer_up();
    assert_eq!(workbench.presses(), (1, 1));
}
