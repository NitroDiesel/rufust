//! The DOS keyboard layout and code page, and the `CONFIG.SYS` and
//! `AUTOEXEC.BAT` that select them, ported from upstream Rufus
//! `src/dos_locale.c` (FreeDOS branch).
//!
//! Upstream picks the keyboard from the Windows keyboard layout identifier
//! (KLID), then from its language, then from the system language, and the
//! code page from the OEM code page. The desktop resolves the same inputs on
//! each platform and sends only the validated result to the helper, which
//! renders the files with [`DosLocale::config_sys`] and
//! [`DosLocale::autoexec_bat`].

use crate::BootError;

/// The FreeDOS keyboard layouts in each of `KEYBOARD.SYS`, `KEYBRD2.SYS`,
/// `KEYBRD3.SYS`, and `KEYBRD4.SYS` (upstream `fd_kb1`..`fd_kb4`).
const KEYBOARD_FILES: [(&str, u16, &[&str]); 4] = [
    (
        "keyboard.sys",
        437,
        &[
            "be", "br", "cf", "co", "cz", "dk", "dv", "fr", "gr", "hu", "it", "jp", "la", "lh",
            "nl", "no", "pl", "po", "rh", "sf", "sg", "sk", "sp", "su", "sv", "uk", "us", "yu",
        ],
    ),
    (
        "keybrd2.sys",
        850,
        &["bg", "ce", "gk", "is", "ro", "ru", "rx", "tr", "tt", "yc"],
    ),
    (
        "keybrd3.sys",
        850,
        &[
            "az", "bl", "et", "fo", "hy", "il", "ka", "kk", "ky", "lt", "lv", "mk", "mn", "mt",
            "ph", "sq", "tj", "tm", "ur", "uz", "vi",
        ],
    ),
    (
        "keybrd4.sys",
        853,
        &[
            "ar", "bn", "bx", "fx", "ix", "kx", "ne", "ng", "px", "sx", "ux",
        ],
    ),
];

/// Upstream `kb_hr_list`.
const KEYBOARD_NAMES: &[(&str, &str)] = &[
    ("ar", "Arabic"),
    ("bg", "Bulgarian"),
    ("ch", "Chinese"),
    ("cz", "Czech"),
    ("dk", "Danish"),
    ("gr", "German"),
    ("sg", "Swiss-German"),
    ("gk", "Greek"),
    ("us", "US-English"),
    ("uk", "UK-English"),
    ("cf", "CA-French"),
    ("dv", "US-Dvorak"),
    ("lh", "US-Dvorak (LH)"),
    ("rh", "US-Dvorak (RH)"),
    ("sp", "Spanish"),
    ("la", "Latin-American"),
    ("su", "Finnish"),
    ("fr", "French"),
    ("be", "Belgian-French"),
    ("sf", "Swiss-French"),
    ("il", "Hebrew"),
    ("hu", "Hungarian"),
    ("is", "Icelandic"),
    ("it", "Italian"),
    ("jp", "Japanese"),
    ("nl", "Dutch"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("br", "Brazilian"),
    ("po", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("yu", "YU-Latin"),
    ("yc", "YU-Cyrillic"),
    ("sl", "Slovak"),
    ("sq", "Albanian"),
    ("sv", "Swedish"),
    ("tr", "Turkish"),
    ("ur", "Ukrainian"),
    ("bl", "Belarusian"),
    ("et", "Estonian"),
    ("lv", "Latvian"),
    ("lt", "Lithuanian"),
    ("tj", "Tajik"),
    ("vi", "Vietnamese"),
    ("hy", "Armenian"),
    ("az", "Azeri"),
    ("mk", "Macedonian"),
    ("ka", "Georgian"),
    ("fo", "Faeroese"),
    ("mt", "Maltese"),
    ("kk", "Kazakh"),
    ("ky", "Kyrgyz"),
    ("uz", "Uzbek"),
    ("tm", "Turkmen"),
    ("tt", "Tatar"),
];

/// Upstream `cp_hr_list`.
const CODEPAGE_NAMES: &[(u16, &str)] = &[
    (113, "Lat-Yugoslavian"),
    (437, "US-English"),
    (667, "Polish"),
    (668, "Polish (Alt)"),
    (708, "Arabic (708)"),
    (709, "Arabic (709)"),
    (710, "Arabic (710)"),
    (720, "Arabic (DOS)"),
    (737, "Greek (DOS)"),
    (770, "Baltic"),
    (771, "Cyr-Russian (KBL)"),
    (772, "Cyr-Russian"),
    (773, "Baltic Rim (Old)"),
    (774, "Lithuanian"),
    (775, "Baltic Rim"),
    (777, "Acc-Lithuanian (Old)"),
    (778, "Acc-Lithuanian"),
    (790, "Mazovian-Polish"),
    (808, "Cyr-Russian (Euro)"),
    (848, "Cyr-Ukrainian (Euro)"),
    (849, "Cyr-Belarusian (Euro)"),
    (850, "Western-European"),
    (851, "Greek"),
    (852, "Central-European"),
    (853, "Southern-European"),
    (855, "Cyr-South-Slavic"),
    (856, "Hebrew II"),
    (857, "Turkish"),
    (858, "Western-European (Euro)"),
    (859, "Western-European (Alt)"),
    (860, "Portuguese"),
    (861, "Icelandic"),
    (862, "Hebrew"),
    (863, "Canadian-French"),
    (864, "Arabic"),
    (865, "Nordic"),
    (866, "Cyr-Russian"),
    (867, "Czech Kamenicky"),
    (869, "Modern Greek"),
    (872, "Cyr-South-Slavic (Euro)"),
    (874, "Thai"),
    (895, "Czech Kamenicky (Alt)"),
    (899, "Armenian"),
    (932, "Japanese"),
    (936, "Chinese (Simplified)"),
    (949, "Korean"),
    (950, "Chinese (Traditional)"),
    (991, "Mazovian-Polish (Zloty)"),
    (1116, "Estonian"),
    (1117, "Latvian"),
    (1118, "Lithuanian"),
    (1119, "Cyr-Russian (Alt)"),
    (1125, "Cyr-Ukrainian"),
    (1131, "Cyr-Belarusian"),
    (1250, "Central European"),
    (1251, "Cyrillic"),
    (1252, "Western European"),
    (1253, "Greek"),
    (1254, "Turkish"),
    (1255, "Hebrew"),
    (1256, "Arabic"),
    (1257, "Baltic"),
    (1258, "Vietnamese"),
    (1361, "Korean"),
    (3012, "Cyr-Latvian"),
    (3021, "Cyr-Bulgarian"),
    (3845, "Hungarian"),
    (3846, "Turkish"),
    (3848, "Brazilian (ABICOMP)"),
    (30000, "Saami"),
    (30001, "Celtic"),
    (30002, "Cyr-Tajik"),
    (30003, "Latin American"),
    (30004, "Greenlandic"),
    (30005, "Nigerian"),
    (30006, "Vietnamese"),
    (30007, "Latin"),
    (30008, "Cyr-Ossetian"),
    (30009, "Romani"),
    (30010, "Cyr-Moldovan"),
    (30011, "Cyr-Chechen"),
    (30012, "Cyr-Siberian"),
    (30013, "Cyr-Turkic"),
    (30014, "Cyr-Finno-Ugric"),
    (30015, "Cyr-Khanty"),
    (30016, "Cyr-Mansi"),
    (30017, "Cyr-Northwestern"),
    (30018, "Lat-Tatar"),
    (30019, "Lat-Chechen"),
    (30020, "Low-Saxon and Frisian"),
    (30021, "Oceanian"),
    (30022, "First Nations"),
    (30023, "Southern African"),
    (30024, "North & East African"),
    (30025, "Western African"),
    (30026, "Central African"),
    (30027, "Beninese"),
    (30028, "Nigerian (Alt)"),
    (30029, "Mexican"),
    (30030, "Mexican (Alt)"),
    (30031, "Northern-European"),
    (30032, "Nordic"),
    (30033, "Crimean-Tatar (Hryvnia)"),
    (30034, "Cherokee"),
    (30039, "Cyr-Ukrainian (Hryvnia)"),
    (30040, "Cyr-Russian (Hryvnia)"),
    (58152, "Cyr-Kazakh (Euro)"),
    (58210, "Cyr-Azeri"),
    (58335, "Kashubian"),
    (59234, "Cyr-Tatar"),
    (59829, "Georgian"),
    (60258, "Lat-Azeri"),
    (60853, "Georgian (Alt)"),
    (62306, "Cyr-Uzbek"),
    (65001, "Unicode (UTF-8)"),
];

/// The DOS keyboard for a Windows keyboard layout or language identifier
/// (upstream `get_kb`'s switch). Values below 0x400 are primary languages.
fn keyboard_for(id: u32) -> Option<&'static str> {
    Some(match id {
        0x0000_0001 | 0x0001_0401 | 0x0002_0401 => "ar",
        0x0000_0002 | 0x0000_0402 | 0x0001_0402 | 0x0002_0402 | 0x0003_0402 | 0x0004_0402 => "bg",
        0x0000_0004 | 0x0000_0404 | 0x0000_0804 | 0x0000_0c04 | 0x0000_1004 | 0x0000_1404 => "ch",
        0x0000_0005 | 0x0000_0405 | 0x0001_0405 | 0x0002_0405 => "cz",
        0x0000_0006 | 0x0000_0406 => "dk",
        0x0000_0007 | 0x0000_0407 | 0x0001_0407 => "gr",
        0x0000_0807 => "sg",
        0x0000_0008 | 0x0000_0408 | 0x0001_0408 | 0x0002_0408 | 0x0003_0408 | 0x0004_0408
        | 0x0005_0408 | 0x0006_0408 => "gk",
        0x0000_0009 | 0x0000_0409 | 0x0002_0409 | 0x0005_0409 => "us",
        0x0000_0809 | 0x0000_0452 | 0x0000_1809 | 0x0001_1809 => "uk",
        0x0000_0c0c | 0x0000_1009 | 0x0001_1009 => "cf",
        0x0001_0409 => "dv",
        0x0003_0409 => "lh",
        0x0004_0409 => "rh",
        0x0000_000a | 0x0000_040a | 0x0001_040a => "sp",
        0x0000_080a => "la",
        0x0000_000b | 0x0000_040b | 0x0001_083b => "su",
        0x0000_000c | 0x0000_040c | 0x0000_046e => "fr",
        0x0000_080c | 0x0001_080c => "be",
        0x0000_100c => "sf",
        0x0000_000d | 0x0000_040d => "il",
        0x0000_000e | 0x0000_040e | 0x0001_040e => "hu",
        0x0000_000f | 0x0000_040f => "is",
        0x0000_0010 | 0x0000_0410 | 0x0001_0410 => "it",
        0x0000_0011 | 0x0000_0411 => "jp",
        0x0000_0013 | 0x0000_0413 | 0x0000_0813 => "nl",
        0x0000_0014 | 0x0000_0414 | 0x0000_043b | 0x0001_043b => "no",
        0x0000_0015 | 0x0001_0415 | 0x0000_0415 => "pl",
        0x0000_0016 | 0x0000_0416 | 0x0001_0416 => "br",
        0x0000_0816 => "po",
        0x0000_0018 | 0x0000_0418 | 0x0001_0418 | 0x0002_0418 => "ro",
        0x0000_0019 | 0x0000_0419 | 0x0001_0419 => "ru",
        0x0000_001a | 0x0000_041a | 0x0000_081a | 0x0000_0024 | 0x0000_0424 => "yu",
        0x0000_0c1a | 0x0000_201a => "yc",
        0x0000_001b | 0x0000_041b | 0x0001_041b => "sl",
        0x0000_001c | 0x0000_041c => "sq",
        0x0000_001d | 0x0000_041d | 0x0000_083b => "sv",
        0x0000_001f | 0x0000_041f | 0x0001_041f => "tr",
        0x0000_0022 | 0x0000_0422 | 0x0002_0422 => "ur",
        0x0000_0023 | 0x0000_0423 => "bl",
        0x0000_0025 | 0x0000_0425 => "et",
        0x0000_0026 | 0x0000_0426 | 0x0001_0426 => "lv",
        0x0000_0027 | 0x0000_0427 | 0x0001_0427 | 0x0002_0427 => "lt",
        0x0000_0028 | 0x0000_0428 => "tj",
        0x0000_002a | 0x0000_042a => "vi",
        0x0000_002b | 0x0000_042b | 0x0001_042b => "hy",
        0x0000_002c | 0x0000_042c | 0x0000_082c => "az",
        0x0000_002f | 0x0000_042f | 0x0001_042f => "mk",
        0x0000_0037 | 0x0000_0437 | 0x0001_0437 | 0x0002_0437 => "ka",
        0x0000_0038 | 0x0000_0438 => "fo",
        0x0000_003a | 0x0000_043a | 0x0001_043a => "mt",
        0x0000_003f | 0x0000_043f => "kk",
        0x0000_0040 | 0x0000_0440 => "ky",
        0x0000_0043 | 0x0000_0843 => "uz",
        0x0000_0042 | 0x0000_0442 => "tm",
        0x0000_0044 | 0x0000_0444 => "tt",
        _ => return None,
    })
}

/// The EGA font file holding a code page (upstream `fd_get_ega`, from
/// CPIDOS' `Codepage.txt`).
fn ega_file(codepage: u16) -> Option<&'static str> {
    Some(match codepage {
        437 | 850 | 852 | 853 | 857 | 858 => "ega.cpx",
        775 | 859 | 1116 | 1117 | 1118 | 1119 => "ega2.cpx",
        771 | 772 | 808 | 855 | 866 | 872 => "ega3.cpx",
        848 | 849 | 1125 | 1131 | 3012 | 30010 => "ega4.cpx",
        113 | 737 | 851 | 869 => "ega5.cpx",
        899 | 30008 | 58210 | 59829 | 60258 | 60853 => "ega6.cpx",
        30011 | 30013 | 30014 | 30017 | 30018 | 30019 => "ega7.cpx",
        770 | 773 | 774 | 777 | 778 => "ega8.cpx",
        860 | 861 | 863 | 865 | 867 => "ega9.cpx",
        667 | 668 | 790 | 991 | 3845 => "ega10.cpx",
        30000 | 30001 | 30004 | 30007 | 30009 => "ega11.cpx",
        // Upstream returns "ega12" here, without the extension, so its
        // `mode` command names a file that does not exist.
        30003 | 30029 | 30030 | 58335 => "ega12.cpx",
        895 | 30002 | 58152 | 59234 | 62306 => "ega13.cpx",
        30006 | 30012 | 30015 | 30016 | 30020 | 30021 => "ega14.cpx",
        30023..=30028 => "ega15.cpx",
        3021 | 30005 | 30022 | 30031 | 30032 => "ega16.cpx",
        862 | 864 | 30033 | 30034 | 30039 | 30040 => "ega17.cpx",
        856 | 3846 | 3848 => "ega18.cpx",
        _ => return None,
    })
}

fn keyboard_name(keyboard: &str) -> Option<&'static str> {
    KEYBOARD_NAMES
        .iter()
        .find(|(code, _)| *code == keyboard)
        .map(|(_, name)| *name)
}

fn codepage_name(codepage: u16) -> Option<&'static str> {
    CODEPAGE_NAMES
        .iter()
        .find(|(code, _)| *code == codepage)
        .map(|(_, name)| *name)
}

/// The keyboard driver file holding a layout, and its default code page.
fn keyboard_file(keyboard: &str) -> Option<(&'static str, u16)> {
    KEYBOARD_FILES
        .iter()
        .find(|(_, _, layouts)| layouts.contains(&keyboard))
        .map(|(file, codepage, _)| (*file, *codepage))
}

/// The keyboard layout and code page FreeDOS media is set up for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DosLocale {
    keyboard: &'static str,
    codepage: u16,
}

/// What the desktop knows about this system's keyboard and language, in
/// Windows' terms (upstream reads them from Windows directly).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocaleInputs {
    /// The keyboard layout identifier, such as `0x00000407` (German).
    pub keyboard_layout: Option<u32>,
    /// The system default language identifier, such as `0x0407`.
    pub system_language: Option<u16>,
    /// The OEM code page, such as 850. Never 65001 (UTF-8).
    pub oem_codepage: Option<u32>,
}

impl DosLocale {
    pub const US: Self = Self {
        keyboard: "us",
        codepage: 437,
    };

    /// A keyboard and code page from a request; only combinations the
    /// bundled FreeDOS files can load are accepted.
    pub fn new(keyboard: &str, codepage: u16) -> Result<Self, BootError> {
        let keyboard = KEYBOARD_FILES
            .iter()
            .flat_map(|(_, _, layouts)| layouts.iter())
            .find(|layout| **layout == keyboard)
            .copied()
            .filter(|layout| keyboard_name(layout).is_some())
            .ok_or_else(|| {
                BootError::Invalid(format!("{keyboard} is not a FreeDOS keyboard layout"))
            })?;
        if ega_file(codepage).is_none() || codepage_name(codepage).is_none() {
            return Err(BootError::Invalid(format!(
                "code page {codepage} has no FreeDOS font"
            )));
        }
        Ok(Self { keyboard, codepage })
    }

    /// Upstream `SetDOSLocale`'s choice: the keyboard from the layout, its
    /// language, or the system language (else US), and the OEM code page
    /// when FreeDOS has a font for it (850 becomes 858, with the euro sign),
    /// else the keyboard driver's default.
    pub fn detect(inputs: LocaleInputs) -> Self {
        let candidates = [
            inputs.keyboard_layout,
            inputs.keyboard_layout.map(|layout| layout & 0x3ff),
            inputs
                .system_language
                .map(|language| u32::from(language & 0x3ff)),
        ];
        let keyboard = candidates
            .into_iter()
            .flatten()
            .find_map(keyboard_for)
            .unwrap_or("us");
        // A layout FreeDOS lacks (Chinese, for one) falls back to US.
        let keyboard = if keyboard_file(keyboard).is_some() {
            keyboard
        } else {
            "us"
        };
        let (_, default_codepage) = keyboard_file(keyboard).unwrap_or(("keyboard.sys", 437));
        let codepage = inputs
            .oem_codepage
            .and_then(|codepage| u16::try_from(codepage).ok())
            .unwrap_or(437);
        let codepage = match (ega_file(codepage), codepage) {
            (None, _) => default_codepage,
            (Some(_), 850) => 858,
            (Some(_), codepage) => codepage,
        };
        Self { keyboard, codepage }
    }

    pub fn keyboard(&self) -> &'static str {
        self.keyboard
    }

    pub fn codepage(&self) -> u16 {
        self.codepage
    }

    fn keyboard_name(&self) -> &'static str {
        keyboard_name(self.keyboard).unwrap_or("US-English")
    }

    fn codepage_name(&self) -> &'static str {
        codepage_name(self.codepage).unwrap_or("US-English")
    }

    /// "German keyboard with Western-European (Euro) codepage [858]".
    pub fn describe(&self) -> String {
        format!(
            "{} keyboard with {} codepage [{}]",
            self.keyboard_name(),
            self.codepage_name(),
            self.codepage
        )
    }

    fn is_us(&self) -> bool {
        *self == Self::US
    }

    /// `CONFIG.SYS`: a menu offering this locale or plain US, as upstream
    /// writes it (CP437 box drawing, CRLF lines). US media has none.
    pub fn config_sys(&self) -> Option<Vec<u8>> {
        if self.is_us() {
            return None;
        }
        let mut out = Vec::new();
        out.extend_from_slice(
            b"!MENUCOLOR=7,0\r\nMENU\r\nMENU   FreeDOS Language Selection Menu\r\n",
        );
        out.extend_from_slice(b"MENU   ");
        out.extend_from_slice(&[0xcd; 31]);
        out.extend_from_slice(b"\r\nMENU\r\n");
        out.extend_from_slice(b"MENUDEFAULT=1,5\r\n");
        out.extend_from_slice(format!("MENU 1) Use {}\r\n", self.describe()).as_bytes());
        out.extend_from_slice(format!("MENU 2) Use {}\r\n", Self::US.describe()).as_bytes());
        out.extend_from_slice(b"MENU\r\n12?\r\n");
        Some(out)
    }

    /// `AUTOEXEC.BAT`: loads the font, code page, and keyboard for menu
    /// choice 1; US media only says what it uses.
    pub fn autoexec_bat(&self) -> Vec<u8> {
        let mut text = String::from("@echo off\r\nset PATH=.;\\;\\LOCALE\r\n");
        if self.is_us() {
            text.push_str(&format!("echo Using {}\r\n", Self::US.describe()));
            return text.into_bytes();
        }
        let (driver, _) = keyboard_file(self.keyboard).unwrap_or(("keyboard.sys", 437));
        let ega = ega_file(self.codepage).unwrap_or("ega.cpx");
        text.push_str("display con=(ega,,1)\r\n");
        text.push_str("GOTO %CONFIG%\r\n:1\r\n");
        text.push_str(&format!(
            "mode con codepage prepare=(({}) \\locale\\{ega}) > NUL\r\n",
            self.codepage
        ));
        text.push_str(&format!(
            "mode con codepage select={} > NUL\r\n",
            self.codepage
        ));
        text.push_str(&format!("keyb {},,\\locale\\{driver}\r\n", self.keyboard));
        text.push_str(":2\r\n");
        text.into_bytes()
    }
}

/// The Windows primary language identifier for an ISO 639-1 language, for
/// the languages upstream's keyboard fallback knows.
pub fn primary_language(tag: &str) -> Option<u16> {
    let language = tag.split(['-', '_']).next()?.to_ascii_lowercase();
    Some(match language.as_str() {
        "ar" => 0x01,
        "bg" => 0x02,
        "zh" => 0x04,
        "cs" => 0x05,
        "da" => 0x06,
        "de" => 0x07,
        "el" => 0x08,
        "en" => 0x09,
        "es" => 0x0a,
        "fi" => 0x0b,
        "fr" => 0x0c,
        "he" => 0x0d,
        "hu" => 0x0e,
        "is" => 0x0f,
        "it" => 0x10,
        "ja" => 0x11,
        "ko" => 0x12,
        "nl" => 0x13,
        "nb" | "nn" | "no" => 0x14,
        "pl" => 0x15,
        "pt" => 0x16,
        "ro" => 0x18,
        "ru" => 0x19,
        "hr" | "sr" | "bs" => 0x1a,
        "sk" => 0x1b,
        "sq" => 0x1c,
        "sv" => 0x1d,
        "tr" => 0x1f,
        "uk" => 0x22,
        "be" => 0x23,
        "sl" => 0x24,
        "et" => 0x25,
        "lv" => 0x26,
        "lt" => 0x27,
        "tg" => 0x28,
        "fa" => 0x29,
        "vi" => 0x2a,
        "hy" => 0x2b,
        "az" => 0x2c,
        "mk" => 0x2f,
        "ka" => 0x37,
        "fo" => 0x38,
        "mt" => 0x3a,
        "kk" => 0x3f,
        "ky" => 0x40,
        "tk" => 0x42,
        "uz" => 0x43,
        "tt" => 0x44,
        _ => return None,
    })
}

/// The OEM code page Windows uses for a locale such as `de-DE`, which is
/// what upstream's `GetOEMCP()` returns there. Linux has no OEM code page,
/// so the desktop derives it from the session locale.
pub fn oem_codepage(tag: &str) -> Option<u32> {
    let mut parts = tag.split(['-', '_']);
    let language = parts.next()?.to_ascii_lowercase();
    let rest: Vec<String> = parts.map(str::to_ascii_uppercase).collect();
    let has = |part: &str| rest.iter().any(|value| value == part);
    Some(match language.as_str() {
        "en" if ["GB", "AU", "NZ", "IE", "CA", "JM", "BZ", "TT"]
            .iter()
            .any(|region| has(region)) =>
        {
            850
        }
        "en" | "id" | "ms" | "fil" => 437,
        "af" | "ca" | "da" | "de" | "es" | "eu" | "fi" | "fo" | "fr" | "ga" | "gl" | "is"
        | "it" | "nb" | "nl" | "nn" | "no" | "pt" | "sv" | "sw" | "cy" | "lb" | "rm" => 850,
        "cs" | "hr" | "hu" | "pl" | "ro" | "sk" | "sl" | "sq" | "bs" => 852,
        "sr" if has("LATN") => 852,
        "sr" => 855,
        "ru" | "be" | "uk" | "bg" | "kk" | "ky" | "tt" | "mn" | "mk" | "tg" => 866,
        "uz" if has("CYRL") => 866,
        "uz" => 857,
        "el" => 737,
        "tr" | "az" => 857,
        "he" => 862,
        "ar" | "fa" => 720,
        "et" | "lt" | "lv" => 775,
        "ja" => 932,
        "zh" if has("TW") || has("HK") || has("MO") || has("HANT") => 950,
        "zh" => 936,
        "ko" => 949,
        "th" => 874,
        "vi" => 1258,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(layout: u32, language: u16, codepage: u32) -> DosLocale {
        DosLocale::detect(LocaleInputs {
            keyboard_layout: Some(layout),
            system_language: Some(language),
            oem_codepage: Some(codepage),
        })
    }

    #[test]
    fn keyboards_follow_the_layout_then_its_language_then_the_system() {
        assert_eq!(
            detect(0x0000_0407, 0x0407, 850),
            DosLocale::new("gr", 858).expect("valid")
        );
        assert_eq!(detect(0x0001_0409, 0x0409, 437).keyboard(), "dv");
        // An unlisted German variant falls back to the language.
        assert_eq!(detect(0x0003_0407, 0x0409, 437).keyboard(), "gr");
        // An unknown layout and language falls back to the system language.
        assert_eq!(detect(0x0000_0453, 0x040c, 850).keyboard(), "fr");
        // Chinese has no FreeDOS layout.
        assert_eq!(detect(0x0000_0804, 0x0804, 936).keyboard(), "us");
        assert_eq!(DosLocale::detect(LocaleInputs::default()), DosLocale::US);
    }

    #[test]
    fn code_pages_need_a_font_and_850_gains_the_euro() {
        assert_eq!(detect(0x0409, 0x0409, 437), DosLocale::US);
        assert_eq!(detect(0x040c, 0x040c, 850).codepage(), 858);
        assert_eq!(detect(0x0419, 0x0419, 866).codepage(), 866);
        // No FreeDOS font for 932: the keyboard driver's default instead.
        assert_eq!(detect(0x0411, 0x0411, 932).codepage(), 437);
        assert_eq!(detect(0x0419, 0x0419, 1251).codepage(), 850);
        assert_eq!(detect(0x0401, 0x0401, 1256).codepage(), 853);
    }

    #[test]
    fn requests_accept_only_loadable_combinations() {
        assert!(DosLocale::new("gr", 858).is_ok());
        assert!(DosLocale::new("ch", 437).is_err());
        assert!(DosLocale::new("zz", 437).is_err());
        assert!(DosLocale::new("us", 932).is_err());
        assert!(DosLocale::new("us", 65001).is_err());
    }

    #[test]
    fn every_font_code_page_and_keyboard_has_a_name() {
        for codepage in 1..=u16::MAX {
            if ega_file(codepage).is_some() {
                assert!(codepage_name(codepage).is_some(), "{codepage}");
            }
        }
        for code in 0..=0x0006_ffffu32 {
            if let Some(keyboard) = keyboard_for(code) {
                assert!(keyboard_name(keyboard).is_some(), "{keyboard}");
            }
        }
    }

    #[test]
    fn us_media_has_only_a_short_autoexec() {
        assert_eq!(DosLocale::US.config_sys(), None);
        assert_eq!(
            DosLocale::US.autoexec_bat(),
            b"@echo off\r\nset PATH=.;\\;\\LOCALE\r\necho Using US-English keyboard with US-English codepage [437]\r\n"
        );
    }

    #[test]
    fn german_media_gets_upstreams_menu_and_autoexec() {
        let german = DosLocale::new("gr", 858).expect("valid");
        let mut config =
            b"!MENUCOLOR=7,0\r\nMENU\r\nMENU   FreeDOS Language Selection Menu\r\nMENU   ".to_vec();
        config.extend_from_slice(&[0xcd; 31]);
        config.extend_from_slice(
            b"\r\nMENU\r\nMENUDEFAULT=1,5\r\n\
MENU 1) Use German keyboard with Western-European (Euro) codepage [858]\r\n\
MENU 2) Use US-English keyboard with US-English codepage [437]\r\n\
MENU\r\n12?\r\n",
        );
        assert_eq!(german.config_sys(), Some(config));
        assert_eq!(
            String::from_utf8(german.autoexec_bat()).expect("ASCII"),
            "@echo off\r\nset PATH=.;\\;\\LOCALE\r\ndisplay con=(ega,,1)\r\nGOTO %CONFIG%\r\n:1\r\n\
mode con codepage prepare=((858) \\locale\\ega.cpx) > NUL\r\n\
mode con codepage select=858 > NUL\r\n\
keyb gr,,\\locale\\keyboard.sys\r\n:2\r\n"
        );
    }

    #[test]
    fn other_layouts_load_their_own_driver_and_font() {
        let russian = String::from_utf8(DosLocale::new("ru", 866).expect("valid").autoexec_bat())
            .expect("ASCII");
        assert!(russian.contains("prepare=((866) \\locale\\ega3.cpx)"));
        assert!(russian.contains("keyb ru,,\\locale\\keybrd2.sys"));
        let latin = String::from_utf8(DosLocale::new("la", 30003).expect("valid").autoexec_bat())
            .expect("ASCII");
        assert!(latin.contains("\\locale\\ega12.cpx"));
        let lithuanian = DosLocale::new("lt", 775).expect("valid");
        assert!(String::from_utf8(lithuanian.autoexec_bat())
            .expect("ASCII")
            .contains("keyb lt,,\\locale\\keybrd3.sys"));
    }

    #[test]
    fn linux_locales_map_to_windows_oem_code_pages() {
        assert_eq!(oem_codepage("en-US"), Some(437));
        assert_eq!(oem_codepage("en_GB"), Some(850));
        assert_eq!(oem_codepage("de-DE"), Some(850));
        assert_eq!(oem_codepage("pl-PL"), Some(852));
        assert_eq!(oem_codepage("ru-RU"), Some(866));
        assert_eq!(oem_codepage("sr-Latn-RS"), Some(852));
        assert_eq!(oem_codepage("zh-TW"), Some(950));
        assert_eq!(oem_codepage("xx"), None);
        assert_eq!(primary_language("de-AT"), Some(0x07));
        assert_eq!(primary_language("pt_BR"), Some(0x16));
    }
}
