//! Minimal file logger: `logs/muhatap.log`, rotated by size into `muhatap.1.log` … `muhatap.4.log` (five files at
//! most, so the folder never grows without bound). Also prints to stderr in debug builds. No external logging
//! framework needed.
//!
//! The log is what a user sends when something goes wrong, so it must not carry their callers: phone numbers are
//! masked down to their last four digits ([`mask_numbers`]) and callers' names are not logged by the app.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// A log file larger than this is rotated.
const MAX_BYTES: u64 = 2_000_000;
/// `muhatap.log` plus this many older files.
const KEEP_OLD: u32 = 4;

struct Open {
    file: File,
    size: u64,
}

struct FileLogger {
    dir: PathBuf,
    max: u64,
    file: Mutex<Option<Open>>,
}

impl FileLogger {
    fn open(dir: &Path, max: u64) -> Self {
        let path = dir.join("muhatap.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > max) {
            rotate(dir);
        }
        Self { dir: dir.to_path_buf(), max, file: Mutex::new(open_log(dir)) }
    }
}

fn open_log(dir: &Path) -> Option<Open> {
    let file = OpenOptions::new().create(true).append(true).open(dir.join("muhatap.log")).ok()?;
    let size = file.metadata().map_or(0, |m| m.len());
    Some(Open { file, size })
}

/// The log file `n` steps old (`0` is the current one).
fn log_path(dir: &Path, n: u32) -> PathBuf {
    if n == 0 { dir.join("muhatap.log") } else { dir.join(format!("muhatap.{n}.log")) }
}

/// Shifts every log file one step older and drops the oldest. The single `muhatap.old.log` of earlier versions is
/// removed with it.
fn rotate(dir: &Path) {
    let _ = std::fs::remove_file(dir.join("muhatap.old.log"));
    let _ = std::fs::remove_file(log_path(dir, KEEP_OLD));
    for n in (0..KEEP_OLD).rev() {
        let _ = std::fs::rename(log_path(dir, n), log_path(dir, n + 1));
    }
}

impl log::Log for FileLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info || metadata.target().starts_with("muhatap")
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!(
            "{} {:<5} {}: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
            record.level(),
            record.target(),
            mask_numbers(&record.args().to_string())
        );
        if cfg!(debug_assertions) {
            eprint!("{line}");
        }
        let Ok(mut slot) = self.file.lock() else { return };
        if let Some(open) = slot.as_mut() {
            let _ = open.file.write_all(line.as_bytes());
            open.size += line.len() as u64;
            if open.size > self.max {
                *slot = None;
                rotate(&self.dir);
                *slot = open_log(&self.dir);
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock()
            && let Some(open) = f.as_mut()
        {
            let _ = open.file.flush();
        }
    }
}

/// Starts logging to `dir/muhatap.log`. Called once, by the instance that owns the app (a second start must not
/// rotate the running instance's log).
pub fn init(dir: &Path) {
    let logger = Box::leak(Box::new(FileLogger::open(dir, MAX_BYTES)));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
}

/// The current log file, for messages that tell the user where to look.
pub fn log_file(dir: &Path) -> PathBuf {
    log_path(dir, 0)
}

/// Phone-number-like runs: 10 to 15 digits, optionally after `+`, with single spaces allowed between digits
/// (`0555 000 00 01`). Dates and times (`2026-11-26 14:02`) do not match.
static NUMBER: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\+?\d(?: ?\d){9,14}").expect("valid number pattern"));

/// `text` with every phone number masked except its last four digits: `+905550000001` → `+90******0001` keeps
/// neither the subscriber nor the area code readable, but still lets two lines about the same call be matched.
pub fn mask_numbers(text: &str) -> String {
    NUMBER
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let run = &caps[0];
            let digits = run.chars().filter(char::is_ascii_digit).count();
            let mut seen = 0;
            run.chars()
                .map(|c| {
                    if !c.is_ascii_digit() {
                        return c;
                    }
                    seen += 1;
                    // The country code after `+` stays (it says nothing about the person).
                    if seen + 4 > digits || (run.starts_with('+') && seen <= 2) { c } else { '*' }
                })
                .collect::<String>()
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Log;

    #[test]
    fn numbers_are_masked_but_dates_and_short_numbers_are_not() {
        assert_eq!(mask_numbers("call from +905550000001 ended"), "call from +90******0001 ended");
        assert_eq!(mask_numbers("dial 0555 000 00 01"), "dial **** *** 00 01");
        assert_eq!(mask_numbers("05550000001"), "*******0001");
        let plain = "2026-11-26 14:02:03, 5 calls, 1234567 bytes, port 50123";
        assert_eq!(mask_numbers(plain), plain);
    }

    #[test]
    fn the_log_rotates_by_size_and_keeps_five_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("muhatap.old.log"), "from an older version").unwrap();
        let logger = FileLogger::open(dir.path(), 200);
        for i in 0..60 {
            logger.log(
                &log::Record::builder()
                    .level(log::Level::Info)
                    .target("muhatap::test")
                    .args(format_args!("line {i} about 0555 000 00 01 and some padding text"))
                    .build(),
            );
        }
        logger.flush();
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["muhatap.1.log", "muhatap.2.log", "muhatap.3.log", "muhatap.4.log", "muhatap.log"]);
        let all: String = names.iter().map(|n| std::fs::read_to_string(dir.path().join(n)).unwrap()).collect();
        assert!(!all.contains("0555 000"), "numbers are masked in the file");
        assert!(all.contains("00 01"));
    }
}
