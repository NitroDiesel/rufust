//! Upstream Rufus's keyboard "cheat modes": the key chords its message loop
//! (`wWinMain` in `src/rufus.c`) handles before dispatching a message. Only
//! the chords whose feature Rufust has are bound. The rest stay unbound
//! until their feature exists, so a chord never appears to do something it
//! does not:
//!
//! | Chord        | Upstream                        | Rufust                         |
//! |--------------|---------------------------------|--------------------------------|
//! | Ctrl+L       | open or close the log           | the Log window                 |
//! | Ctrl+P       | persistent log                  | append the log to `rufust.log` |
//! | Alt+A        | use the Rufus MBR               | the Rufus MBR setting          |
//! | Alt+F        | list USB hard drives            | the Expert option of that name |
//! | Ctrl+Alt+E   | expert mode                     | S Mode in the Windows dialog   |
//! | Ctrl+Alt+D   | dark mode (restarts upstream)   | switches the theme at once     |
//!
//! Every other Alt+letter chord, Alt+comma, period, plus and minus, and
//! Ctrl+Alt+F/Y/Z belong to features Rufust does not have (fake drive detection,
//! port cycling, dual UEFI/BIOS mode, Joliet and Rock Ridge switches, zeroing the
//! drive, and so on).

use crate::settings::{Settings, ThemePreference};

/// Which modifier keys are held. Shift is not part of any chord, as upstream.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shortcut {
    /// Ctrl+L.
    ToggleLog,
    /// Ctrl+P.
    PersistentLog,
    /// Alt+A.
    RufusMbr,
    /// Alt+F.
    ListUsbHardDrives,
    /// Ctrl+Alt+E.
    ExpertMode,
    /// Ctrl+Alt+D.
    DarkMode,
}

/// The shortcut for a key typed with these modifiers. `key` is the key's
/// character as the layout prints it, ignoring modifiers.
pub fn lookup(key: &str, modifiers: Modifiers) -> Option<Shortcut> {
    let mut characters = key.chars();
    let letter = characters.next()?.to_ascii_lowercase();
    if characters.next().is_some() || modifiers.meta {
        return None;
    }
    match (letter, modifiers.ctrl, modifiers.alt) {
        ('l', true, false) => Some(Shortcut::ToggleLog),
        ('p', true, false) => Some(Shortcut::PersistentLog),
        ('a', false, true) => Some(Shortcut::RufusMbr),
        ('f', false, true) => Some(Shortcut::ListUsbHardDrives),
        ('e', true, true) => Some(Shortcut::ExpertMode),
        ('d', true, true) => Some(Shortcut::DarkMode),
        _ => None,
    }
}

/// What the window is doing when the chord arrives.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Context {
    /// A device operation is running.
    pub busy: bool,
    /// An image is being inspected.
    pub inspecting: bool,
    /// The Log window is open.
    pub log_open: bool,
    /// A confirmation, the Windows User Experience dialog, or About is open.
    pub other_modal_open: bool,
}

impl Shortcut {
    /// Whether the chord acts now. A modal blocks every chord, as it blocks
    /// the workbench. The log chords work during a write because the log is
    /// for reading it; the others change what the next operation would do,
    /// so they wait, as upstream's "not while an operation is in progress".
    pub fn allowed(self, context: Context) -> bool {
        if context.other_modal_open {
            return false;
        }
        match self {
            Self::ToggleLog | Self::PersistentLog => true,
            // Display only, like the Switch theme button.
            Self::DarkMode => !context.log_open,
            Self::RufusMbr | Self::ListUsbHardDrives | Self::ExpertMode => {
                !context.busy && !context.inspecting && !context.log_open
            }
        }
    }

    /// The name upstream gives the feature in its "enabled"/"disabled" line.
    pub fn name(self) -> &'static str {
        match self {
            Self::ToggleLog => "Log",
            Self::PersistentLog => "Persistent log",
            // `MSG_349`.
            Self::RufusMbr => "Use Rufus MBR",
            Self::ListUsbHardDrives => "Hard disk detection",
            Self::ExpertMode => "Expert Mode",
            Self::DarkMode => "Dark mode",
        }
    }
}

/// Upstream's `PrintStatusTimeout`: "<feature> enabled" or "<feature> disabled".
pub fn toggle_message(shortcut: Shortcut, enabled: bool) -> String {
    format!(
        "{} {}",
        shortcut.name(),
        if enabled { "enabled" } else { "disabled" }
    )
}

impl Settings {
    /// Alt+A, upstream's `use_rufus_mbr = !use_rufus_mbr` saved as
    /// `SETTING_DISABLE_RUFUS_MBR`. Returns whether the Rufus MBR is now used.
    pub fn toggle_rufus_mbr(&mut self) -> bool {
        self.disable_rufus_mbr = !self.disable_rufus_mbr;
        !self.disable_rufus_mbr
    }

    /// Ctrl+Alt+E. Returns the new state.
    pub fn toggle_expert_mode(&mut self) -> bool {
        self.expert_mode = !self.expert_mode;
        self.expert_mode
    }

    /// Ctrl+P. Returns the new state.
    pub fn toggle_persistent_log(&mut self) -> bool {
        self.persistent_log = !self.persistent_log;
        self.persistent_log
    }

    /// Ctrl+Alt+D and the Switch theme button, after the window has switched
    /// to `dark`.
    pub fn remember_theme(&mut self, dark: bool, system_dark: bool) {
        self.theme = ThemePreference::after_switch(dark, system_dark);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: Modifiers = Modifiers {
        ctrl: true,
        alt: false,
        meta: false,
    };
    const ALT: Modifiers = Modifiers {
        ctrl: false,
        alt: true,
        meta: false,
    };
    const CTRL_ALT: Modifiers = Modifiers {
        ctrl: true,
        alt: true,
        meta: false,
    };

    const ALL: [Shortcut; 6] = [
        Shortcut::ToggleLog,
        Shortcut::PersistentLog,
        Shortcut::RufusMbr,
        Shortcut::ListUsbHardDrives,
        Shortcut::ExpertMode,
        Shortcut::DarkMode,
    ];

    #[test]
    fn chords_map_to_the_features_rufust_has() {
        assert_eq!(lookup("l", CTRL), Some(Shortcut::ToggleLog));
        assert_eq!(lookup("L", CTRL), Some(Shortcut::ToggleLog));
        assert_eq!(lookup("p", CTRL), Some(Shortcut::PersistentLog));
        assert_eq!(lookup("a", ALT), Some(Shortcut::RufusMbr));
        assert_eq!(lookup("A", ALT), Some(Shortcut::RufusMbr));
        assert_eq!(lookup("f", ALT), Some(Shortcut::ListUsbHardDrives));
        assert_eq!(lookup("e", CTRL_ALT), Some(Shortcut::ExpertMode));
        assert_eq!(lookup("d", CTRL_ALT), Some(Shortcut::DarkMode));
    }

    #[test]
    fn a_chord_needs_exactly_its_modifiers() {
        // Plain letters type; they are never shortcuts.
        assert_eq!(lookup("l", Modifiers::default()), None);
        assert_eq!(lookup("f", Modifiers::default()), None);
        // Ctrl+Alt+F is upstream's "list non-USB removable drives", which
        // Rufust does not have, and Alt+L is the unbound "force large FAT32".
        assert_eq!(lookup("f", CTRL_ALT), None);
        assert_eq!(lookup("l", ALT), None);
        assert_eq!(lookup("p", ALT), None);
        assert_eq!(lookup("d", ALT), None);
        assert_eq!(lookup("e", ALT), None);
        assert_eq!(lookup("d", CTRL), None);
        assert_eq!(lookup("e", CTRL), None);
        // The Windows or Super key is another shortcut's.
        let meta = Modifiers { meta: true, ..CTRL };
        assert_eq!(lookup("l", meta), None);
    }

    #[test]
    fn only_single_letters_are_looked_up() {
        assert_eq!(lookup("", CTRL), None);
        assert_eq!(lookup("ll", CTRL), None);
        assert_eq!(lookup("Escape", CTRL), None);
        assert_eq!(lookup("1", CTRL), None);
    }

    #[test]
    fn upstream_chords_without_a_rufust_feature_stay_unbound() {
        for letter in 'a'..='z' {
            let key = letter.to_string();
            // Alt+A and Alt+F are the only bare Alt letters bound.
            assert_eq!(
                lookup(&key, ALT).is_some(),
                letter == 'a' || letter == 'f',
                "Alt+{letter}"
            );
            // Only D and E are bound with Ctrl+Alt.
            assert_eq!(
                lookup(&key, CTRL_ALT).is_some(),
                letter == 'd' || letter == 'e',
                "Ctrl+Alt+{letter}"
            );
            // Only L and P are bound with Ctrl.
            assert_eq!(
                lookup(&key, CTRL).is_some(),
                letter == 'l' || letter == 'p',
                "Ctrl+{letter}"
            );
        }
    }

    #[test]
    fn modals_block_every_chord() {
        let modal = Context {
            other_modal_open: true,
            ..Context::default()
        };
        for shortcut in ALL {
            assert!(!shortcut.allowed(modal), "{shortcut:?}");
        }
    }

    #[test]
    fn a_running_operation_only_leaves_the_log_and_theme_chords() {
        let busy = Context {
            busy: true,
            ..Context::default()
        };
        assert!(Shortcut::ToggleLog.allowed(busy));
        assert!(Shortcut::PersistentLog.allowed(busy));
        assert!(Shortcut::DarkMode.allowed(busy));
        assert!(!Shortcut::RufusMbr.allowed(busy));
        assert!(!Shortcut::ListUsbHardDrives.allowed(busy));
        assert!(!Shortcut::ExpertMode.allowed(busy));
        let inspecting = Context {
            inspecting: true,
            ..Context::default()
        };
        assert!(!Shortcut::ListUsbHardDrives.allowed(inspecting));
        assert!(!Shortcut::ExpertMode.allowed(inspecting));
    }

    #[test]
    fn the_open_log_is_a_modal_for_everything_but_its_own_chords() {
        let log = Context {
            log_open: true,
            ..Context::default()
        };
        assert!(Shortcut::ToggleLog.allowed(log));
        assert!(Shortcut::PersistentLog.allowed(log));
        assert!(!Shortcut::DarkMode.allowed(log));
        assert!(!Shortcut::ListUsbHardDrives.allowed(log));
        assert!(!Shortcut::ExpertMode.allowed(log));
        for shortcut in ALL {
            assert!(shortcut.allowed(Context::default()), "{shortcut:?}");
        }
    }

    #[test]
    fn toggles_flip_their_setting_and_report_the_new_state() {
        let mut settings = Settings::default();
        assert!(!settings.expert_mode && !settings.persistent_log);
        assert!(settings.toggle_expert_mode());
        assert!(settings.expert_mode);
        assert!(!settings.toggle_expert_mode());
        assert!(settings.toggle_persistent_log());
        assert!(settings.persistent_log);
        assert!(!settings.toggle_persistent_log());
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn switching_the_theme_remembers_a_manual_choice_only_when_it_differs() {
        let mut settings = Settings::default();
        // The system is light: dark is a choice, light is following it.
        settings.remember_theme(true, false);
        assert_eq!(settings.theme, ThemePreference::Dark);
        settings.remember_theme(false, false);
        assert_eq!(settings.theme, ThemePreference::System);
        // The system is dark: light is a choice, dark is following it.
        settings.remember_theme(false, true);
        assert_eq!(settings.theme, ThemePreference::Light);
        settings.remember_theme(true, true);
        assert_eq!(settings.theme, ThemePreference::System);
    }

    #[test]
    fn the_status_line_names_the_feature_like_upstream() {
        assert_eq!(
            toggle_message(Shortcut::ListUsbHardDrives, true),
            "Hard disk detection enabled"
        );
        assert_eq!(
            toggle_message(Shortcut::PersistentLog, false),
            "Persistent log disabled"
        );
        assert_eq!(
            toggle_message(Shortcut::ExpertMode, true),
            "Expert Mode enabled"
        );
        assert_eq!(
            toggle_message(Shortcut::DarkMode, false),
            "Dark mode disabled"
        );
        // `MSG_349`, "Use Rufus MBR", with upstream's enabled/disabled word.
        assert_eq!(
            toggle_message(Shortcut::RufusMbr, true),
            "Use Rufus MBR enabled"
        );
        assert_eq!(
            toggle_message(Shortcut::RufusMbr, false),
            "Use Rufus MBR disabled"
        );
    }

    #[test]
    fn alt_a_flips_the_disable_setting_and_reports_whether_the_rufus_mbr_is_used() {
        // Upstream: `use_rufus_mbr = !use_rufus_mbr; WriteSettingBool(
        // SETTING_DISABLE_RUFUS_MBR, !use_rufus_mbr)`, with the Rufus MBR on at first.
        let mut settings = Settings::default();
        assert!(!settings.disable_rufus_mbr);
        assert!(!settings.toggle_rufus_mbr(), "now off");
        assert!(settings.disable_rufus_mbr);
        assert!(settings.toggle_rufus_mbr(), "on again");
        assert!(!settings.disable_rufus_mbr);
    }
}
