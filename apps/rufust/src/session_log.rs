//! The log written to a file: the Log window's Save button (upstream's
//! `IDC_LOG_SAVE`) and the opt-in persistent log (upstream's `PersistentLog`
//! setting, Ctrl+P).
//!
//! Upstream rewrites `rufus.log` on every exit and only appends in persistent
//! mode. Rufust writes nothing on its own: docs/SAFETY.md makes persistent
//! logging opt-in, so a session's log reaches the disk only through Save or
//! after the user turned the persistent log on. The log holds what the Log
//! window shows (the plan, stable device identity, stage changes, warnings
//! and errors). It never holds passwords, authorization tokens, or device
//! contents, because none of them are logged.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The default name offered by Save and the persistent log's file.
pub const FILE_NAME: &str = "rufust.log";

/// A longer persistent log moves to `rufust.log.old`, replacing any older
/// one, so the file cannot grow without bound.
const ROTATE_ABOVE: u64 = 1024 * 1024;

/// The lines as a file: one per line, with Windows line endings when
/// `crlf` is set, as upstream saves them.
pub fn text(lines: &[String], crlf: bool) -> String {
    let newline = if crlf { "\r\n" } else { "\n" };
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push_str(newline);
    }
    text
}

/// Save the log where the user chose in the native save dialog.
pub fn save(path: &Path, lines: &[String]) -> io::Result<()> {
    std::fs::write(path, text(lines, cfg!(windows)))
}

/// Append one session to `rufust.log` in `dir`: a timestamp and version line,
/// the session's log, and a blank line. `dropped` counts the oldest lines the
/// window's bounded log no longer holds.
pub fn append_session(
    dir: &Path,
    now: SystemTime,
    dropped: usize,
    lines: &[String],
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE_NAME);
    if std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > ROTATE_ABOVE) {
        std::fs::rename(&path, dir.join(format!("{FILE_NAME}.old")))?;
    }
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut session = vec![format!(
        "[{}] Rufust {}",
        utc_timestamp(seconds),
        env!("CARGO_PKG_VERSION")
    )];
    if dropped > 0 {
        session.push(format!(
            "({dropped} earlier line(s) were no longer kept in this session's log)"
        ));
    }
    session.extend(lines.iter().cloned());
    session.push(String::new());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(text(&session, cfg!(windows)).as_bytes())?;
    Ok(path)
}

/// `2026-12-04T12:34:56Z` for seconds since the Unix epoch.
fn utc_timestamp(seconds: u64) -> String {
    let days = i64::try_from(seconds / 86_400).unwrap_or(i64::MAX / 2);
    let (year, month, day) = civil_from_days(days);
    let in_day = seconds % 86_400;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        in_day / 3600,
        in_day % 3600 / 60,
        in_day % 60
    )
}

/// The proleptic Gregorian date of a day count from 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rufust-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn lines(items: &[&str]) -> Vec<String> {
        items.iter().map(|line| (*line).to_owned()).collect()
    }

    #[test]
    fn text_ends_every_line_with_the_platforms_newline() {
        let log = lines(&["one", "two"]);
        assert_eq!(text(&log, false), "one\ntwo\n");
        assert_eq!(text(&log, true), "one\r\ntwo\r\n");
        assert_eq!(text(&[], true), "");
    }

    #[test]
    fn timestamps_are_utc_dates() {
        assert_eq!(utc_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc_timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(utc_timestamp(1_785_196_799), "2026-07-27T23:59:59Z");
        assert_eq!(utc_timestamp(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn save_writes_the_log_as_shown() {
        let dir = temp_dir("save");
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("saved.log");
        save(
            &path,
            &lines(&["Rufust ready.", "Found 0 candidate device(s)."]),
        )
        .expect("save");
        let written = std::fs::read_to_string(&path).expect("read");
        let expected = if cfg!(windows) {
            "Rufust ready.\r\nFound 0 candidate device(s).\r\n"
        } else {
            "Rufust ready.\nFound 0 candidate device(s).\n"
        };
        assert_eq!(written, expected);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn sessions_append_with_a_header_and_a_blank_line() {
        let dir = temp_dir("append");
        let first = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let second = first + Duration::from_secs(3600);
        let path = append_session(&dir, first, 0, &lines(&["a", "b"])).expect("first");
        assert_eq!(path, dir.join(FILE_NAME));
        append_session(&dir, second, 7, &lines(&["c"])).expect("second");
        let written = std::fs::read_to_string(&path)
            .expect("read")
            .replace("\r\n", "\n");
        let version = env!("CARGO_PKG_VERSION");
        assert_eq!(
            written,
            format!(
                "[2023-11-14T22:13:20Z] Rufust {version}\na\nb\n\n\
                 [2023-11-14T23:13:20Z] Rufust {version}\n\
                 (7 earlier line(s) were no longer kept in this session's log)\nc\n\n"
            )
        );
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_large_log_rotates_instead_of_growing() {
        let dir = temp_dir("rotate");
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, vec![b'x'; ROTATE_ABOVE as usize + 1]).expect("large log");
        std::fs::write(dir.join("rufust.log.old"), "older").expect("old log");
        append_session(&dir, SystemTime::UNIX_EPOCH, 0, &lines(&["fresh"])).expect("append");
        assert_eq!(
            std::fs::metadata(dir.join("rufust.log.old"))
                .expect("old")
                .len(),
            ROTATE_ABOVE + 1
        );
        let fresh = std::fs::read_to_string(&path).expect("read");
        assert!(fresh.contains("fresh") && !fresh.contains('x'));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
