//! Preferences kept across launches as `key=value` lines in
//! `$XDG_CONFIG_HOME/rufust/settings.conf` on Linux and
//! `%APPDATA%\Rufust\settings.conf` on Windows, or a `settings.conf` that already
//! sits beside `rufust.exe` (portable use).
//!
//! Only preferences that upstream Rufus also remembers (its `settings.h`
//! keys) are kept, plus the display units and a manual theme. Choices that
//! gate a safety confirmation or expose other disks (quick format, the
//! verification and bad-block checks, listing USB hard or fixed disks, the
//! silent install) always start from their defaults.

#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;

use crate::units::{SizeUnit, SpeedUnit};
use crate::wue::WueOption;

/// The theme the user picked by hand. Upstream's `DarkMode` setting: 0 follows
/// the system, 1 forces dark, anything else forces light.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThemePreference {
    System,
    Light,
    Dark,
}

impl ThemePreference {
    fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        [Self::System, Self::Light, Self::Dark]
            .into_iter()
            .find(|theme| key.eq_ignore_ascii_case(theme.key()))
    }

    /// The entry in the Theme list.
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        Self::from_key(label)
    }

    /// The preference to remember after Ctrl+Alt+D switches the theme.
    /// Switching to what the system already shows goes back to following it,
    /// so the chord reaches all three states.
    pub fn after_switch(dark: bool, system_dark: bool) -> Self {
        match (dark, system_dark) {
            (true, true) | (false, false) => Self::System,
            (true, false) => Self::Dark,
            (false, true) => Self::Light,
        }
    }

    /// Whether the window starts dark. A set `RUFUST_THEME` overrides the
    /// saved choice: anything but `light` means dark, as before it was saved.
    pub fn is_dark(self, environment: Option<&str>, system_dark: bool) -> bool {
        if let Some(value) = environment {
            return !value.eq_ignore_ascii_case("light");
        }
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub size_unit: SizeUnit,
    pub speed_unit: SpeedUnit,
    /// Windows User Experience choices, like upstream's `WUEOptions`.
    pub wue_options: Vec<WueOption>,
    /// "Enable runtime UEFI media validation", upstream's
    /// `EnableRuntimeValidation`. This is the user's choice; whether it
    /// applies to the selected image is decided separately, and an option that
    /// does not apply keeps its stored value.
    pub uefi_media_validation: bool,
    /// Upstream's `SETTING_DISABLE_RUFUS_MBR` (`DisableRufusMBR`), which its
    /// Alt-A chord toggles: write the Windows 7 MBR instead of the Rufus MBR.
    /// Off by default, as upstream's `use_rufus_mbr = TRUE`.
    pub disable_rufus_mbr: bool,
    /// The Advanced section is open, like upstream's
    /// `ShowAdvancedDriveProperties` and `ShowAdvancedFormatOptions`, which
    /// Rufust shows as one section.
    pub show_advanced: bool,
    /// Upstream's `ExpertMode` (Ctrl+Alt+E): offers the S Mode choice in the
    /// Windows User Experience dialog without opening Advanced.
    pub expert_mode: bool,
    /// Upstream's `PersistentLog` (Ctrl+P): append each session's log to
    /// `rufust.log` beside the settings file when the program closes.
    pub persistent_log: bool,
    pub theme: ThemePreference,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            size_unit: SizeUnit::Auto,
            speed_unit: SpeedUnit::MBps,
            wue_options: crate::wue::default_selection(),
            uefi_media_validation: false,
            disable_rufus_mbr: false,
            show_advanced: false,
            expert_mode: false,
            persistent_log: false,
            theme: ThemePreference::System,
        }
    }
}

impl Settings {
    /// Falls back to the file Rufus Linux (this project's name up to 1.0.1)
    /// saved, until Rufust saves its own.
    pub fn load() -> Self {
        let read = |dir: &str| std::fs::read_to_string(path_in(dir)?).ok();
        read(CONFIG_DIR)
            .or_else(|| read(LEGACY_CONFIG_DIR))
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    /// Best effort: an unwritable config directory only loses the preference.
    pub fn save(&self) {
        // Unit tests must not touch the developer's own settings.
        if cfg!(test) {
            return;
        }
        let Some(path) = path_in(CONFIG_DIR) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, self.serialize());
    }

    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            match key.trim() {
                "size_unit" => {
                    if let Some(unit) = SizeUnit::from_label(value.trim()) {
                        settings.size_unit = unit;
                    }
                }
                "speed_unit" => {
                    if let Some(unit) = SpeedUnit::from_label(value.trim()) {
                        settings.speed_unit = unit;
                    }
                }
                "wue_options" => {
                    settings.wue_options = value
                        .split(',')
                        .filter_map(|key| WueOption::from_key(key.trim()))
                        .collect();
                }
                "uefi_media_validation" => set_flag(&mut settings.uefi_media_validation, value),
                "disable_rufus_mbr" => set_flag(&mut settings.disable_rufus_mbr, value),
                "show_advanced" => set_flag(&mut settings.show_advanced, value),
                "expert_mode" => set_flag(&mut settings.expert_mode, value),
                "persistent_log" => set_flag(&mut settings.persistent_log, value),
                "theme" => {
                    if let Some(theme) = ThemePreference::from_key(value.trim()) {
                        settings.theme = theme;
                    }
                }
                _ => {}
            }
        }
        settings
    }

    fn serialize(&self) -> String {
        let wue: Vec<_> = crate::wue::remembered(&self.wue_options)
            .into_iter()
            .map(WueOption::key)
            .collect();
        format!(
            "size_unit={}\nspeed_unit={}\nwue_options={}\nshow_advanced={}\nexpert_mode={}\n\
             persistent_log={}\ntheme={}\ndisable_rufus_mbr={}\nuefi_media_validation={}\n",
            self.size_unit.label(),
            self.speed_unit.label(),
            wue.join(","),
            u8::from(self.show_advanced),
            u8::from(self.expert_mode),
            u8::from(self.persistent_log),
            self.theme.key(),
            u8::from(self.disable_rufus_mbr),
            u8::from(self.uefi_media_validation),
        )
    }
}

/// An unreadable value keeps the default rather than guessing.
fn set_flag(flag: &mut bool, value: &str) {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => *flag = true,
        "0" | "false" | "no" | "off" => *flag = false,
        _ => {}
    }
}

/// The folder holding `settings.conf`. The persistent log goes beside it, so
/// a portable copy keeps its log with its settings.
pub fn directory() -> Option<PathBuf> {
    path_in(CONFIG_DIR)?.parent().map(PathBuf::from)
}

const CONFIG_DIR: &str = "rufust";
const LEGACY_CONFIG_DIR: &str = "rufus-linux";

#[cfg(windows)]
fn path_in(dir: &str) -> Option<PathBuf> {
    // Rufus Linux never ran on Windows, so there is nothing to migrate.
    if dir == LEGACY_CONFIG_DIR {
        return None;
    }
    windows_path(
        std::env::current_exe().ok().as_deref(),
        std::env::var_os("APPDATA").map(PathBuf::from),
    )
}

/// A `settings.conf` beside the executable makes that copy portable: it is
/// read and written there, so preferences travel with a USB stick. Without
/// one, settings live under `%APPDATA%`.
#[cfg(windows)]
fn windows_path(exe: Option<&Path>, appdata: Option<PathBuf>) -> Option<PathBuf> {
    let beside = exe
        .and_then(Path::parent)
        .map(|folder| folder.join("settings.conf"));
    if let Some(beside) = beside.filter(|path| path.is_file()) {
        return Some(beside);
    }
    let base = appdata.filter(|path| path.is_absolute())?;
    Some(base.join("Rufust").join("settings.conf"))
}

#[cfg(not(windows))]
fn path_in(dir: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join(dir).join("settings.conf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_ignores_unknown_or_invalid_lines() {
        let settings = Settings {
            size_unit: SizeUnit::Gb,
            speed_unit: SpeedUnit::Mbps,
            wue_options: vec![WueOption::LocalAccount, WueOption::QualityOfLife],
            uefi_media_validation: true,
            disable_rufus_mbr: true,
            show_advanced: true,
            expert_mode: true,
            persistent_log: true,
            theme: ThemePreference::Dark,
        };
        assert_eq!(Settings::parse(&settings.serialize()), settings);
        // Off by default, and only an explicit 1 or true turns it on.
        assert!(!Settings::default().uefi_media_validation);
        assert!(!Settings::parse("uefi_media_validation=maybe\n").uefi_media_validation);
        assert!(Settings::parse("uefi_media_validation=true\n").uefi_media_validation);
        assert!(!Settings::parse("size_unit=GB\n").uefi_media_validation);
        assert_eq!(
            Settings::parse("speed_unit=furlongs\nfuture=1\nsize_unit = MB\n"),
            Settings {
                size_unit: SizeUnit::Mb,
                ..Settings::default()
            }
        );
        // An empty list is a choice; silent install is never restored.
        assert!(Settings::parse("wue_options=\n").wue_options.is_empty());
        assert_eq!(
            Settings::parse("wue_options=silent,regional,bogus\n").wue_options,
            [WueOption::Regional]
        );
    }

    #[test]
    fn the_rufus_mbr_is_on_until_the_setting_disables_it() {
        // Upstream: `use_rufus_mbr = !ReadSettingBool(SETTING_DISABLE_RUFUS_MBR)`.
        assert!(!Settings::default().disable_rufus_mbr);
        assert!(!Settings::parse("").disable_rufus_mbr);
        assert!(!Settings::parse("disable_rufus_mbr=false\n").disable_rufus_mbr);
        assert!(!Settings::parse("disable_rufus_mbr=maybe\n").disable_rufus_mbr);
        assert!(Settings::parse("disable_rufus_mbr=true\n").disable_rufus_mbr);
        assert!(Settings::parse("disable_rufus_mbr = 1\n").disable_rufus_mbr);
        // Saved settings from before the option keep the default.
        assert!(!Settings::parse("size_unit=MB\nspeed_unit=MB/s\n").disable_rufus_mbr);
        let disabled = Settings {
            disable_rufus_mbr: true,
            ..Settings::default()
        };
        assert!(disabled.serialize().contains("disable_rufus_mbr=1\n"));
        assert_eq!(Settings::parse(&disabled.serialize()), disabled);
    }

    #[test]
    fn the_new_preferences_default_off_and_follow_the_system_theme() {
        let defaults = Settings::default();
        assert!(!defaults.show_advanced && !defaults.expert_mode && !defaults.persistent_log);
        assert_eq!(defaults.theme, ThemePreference::System);
        // A file from before these keys existed reads as the defaults.
        let old = Settings::parse("size_unit=GB\nspeed_unit=Mb/s\nwue_options=regional\n");
        assert!(!old.show_advanced && !old.expert_mode && !old.persistent_log);
        assert_eq!(old.theme, ThemePreference::System);
        assert_eq!(old.size_unit, SizeUnit::Gb);
    }

    #[test]
    fn flags_and_theme_parse_leniently_and_keep_the_default_when_unreadable() {
        let parsed = Settings::parse(
            "show_advanced=true\nexpert_mode = 1\npersistent_log=YES\ntheme=LIGHT\n",
        );
        assert!(parsed.show_advanced && parsed.expert_mode && parsed.persistent_log);
        assert_eq!(parsed.theme, ThemePreference::Light);
        let off = Settings::parse("show_advanced=0\nexpert_mode=off\npersistent_log=no\n");
        assert!(!off.show_advanced && !off.expert_mode && !off.persistent_log);
        let unreadable = Settings::parse("show_advanced=maybe\ntheme=blue\npersistent_log=\n");
        assert!(!unreadable.show_advanced && !unreadable.persistent_log);
        assert_eq!(unreadable.theme, ThemePreference::System);
    }

    #[test]
    fn each_new_preference_survives_a_round_trip_alone() {
        for change in [
            |s: &mut Settings| s.show_advanced = true,
            |s: &mut Settings| s.expert_mode = true,
            |s: &mut Settings| s.persistent_log = true,
            |s: &mut Settings| s.theme = ThemePreference::Light,
            |s: &mut Settings| s.theme = ThemePreference::Dark,
            |s: &mut Settings| s.disable_rufus_mbr = true,
            |s: &mut Settings| s.uefi_media_validation = true,
        ] {
            let mut settings = Settings::default();
            change(&mut settings);
            assert_ne!(settings, Settings::default());
            assert_eq!(Settings::parse(&settings.serialize()), settings);
        }
    }

    #[test]
    fn nothing_that_gates_a_safety_confirmation_is_saved() {
        let text = Settings::default().serialize();
        let keys: Vec<_> = text
            .lines()
            .filter_map(|line| line.split_once('=').map(|(key, _)| key))
            .collect();
        assert_eq!(
            keys,
            [
                "size_unit",
                "speed_unit",
                "wue_options",
                "show_advanced",
                "expert_mode",
                "persistent_log",
                "theme",
                "disable_rufus_mbr",
                // Upstream remembers it (EnableRuntimeValidation) and it
                // gates no confirmation: it only adds files to the media.
                "uefi_media_validation"
            ]
        );
        // The Windows silent install is never written, even when chosen.
        let settings = Settings {
            wue_options: vec![WueOption::SilentInstall, WueOption::Regional],
            ..Settings::default()
        };
        assert!(!settings.serialize().contains("silent"));
    }

    #[test]
    fn the_theme_follows_the_saved_choice_unless_the_environment_says_otherwise() {
        use ThemePreference::{Dark, Light, System};
        assert!(System.is_dark(None, true));
        assert!(!System.is_dark(None, false));
        assert!(Dark.is_dark(None, false));
        assert!(!Light.is_dark(None, true));
        // RUFUST_THEME wins: only `light` (any case) means light.
        assert!(!Dark.is_dark(Some("Light"), true));
        assert!(Light.is_dark(Some("dark"), false));
        assert!(System.is_dark(Some("anything"), false));
    }

    #[test]
    fn switching_by_hand_returns_to_the_system_theme_when_it_matches() {
        use ThemePreference::{Dark, Light, System};
        assert_eq!(ThemePreference::after_switch(true, false), Dark);
        assert_eq!(ThemePreference::after_switch(false, true), Light);
        assert_eq!(ThemePreference::after_switch(true, true), System);
        assert_eq!(ThemePreference::after_switch(false, false), System);
    }

    #[cfg(windows)]
    #[test]
    fn a_settings_file_beside_the_executable_is_portable() {
        let folder = std::env::temp_dir().join(format!("rufust-portable-{}", std::process::id()));
        std::fs::create_dir_all(&folder).expect("folder");
        let exe = folder.join("rufust.exe");
        let appdata = PathBuf::from(r"C:\Users\someone\AppData\Roaming");
        assert_eq!(
            windows_path(Some(&exe), Some(appdata.clone())),
            Some(appdata.join("Rufust").join("settings.conf"))
        );
        let beside = folder.join("settings.conf");
        std::fs::write(&beside, "").expect("marker");
        assert_eq!(
            windows_path(Some(&exe), Some(appdata)),
            Some(beside.clone())
        );
        assert_eq!(windows_path(Some(&exe), None), Some(beside));
        std::fs::remove_dir_all(&folder).expect("cleanup");
    }

    #[test]
    fn the_theme_list_offers_each_preference_by_name() {
        for theme in [
            ThemePreference::System,
            ThemePreference::Light,
            ThemePreference::Dark,
        ] {
            assert_eq!(ThemePreference::from_label(theme.label()), Some(theme));
            // An explicit choice holds whatever the system shows.
            let follows = theme.is_dark(None, true) != theme.is_dark(None, false);
            assert_eq!(follows, theme == ThemePreference::System);
        }
        assert_eq!(ThemePreference::from_label("Sepia"), None);
    }
}
