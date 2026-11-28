//! The call archive: one folder per processed call holding the full audio and the full text.
//!
//! Layout: `<data_dir>/calls/<YYYY-MM>/<YYYY-MM-DD_HHMMSS>_<digits|hidden>/` with
//! - `call.wav`: the phone's stereo recording, pulled via `call.wav.part` and renamed, never deleted;
//! - `transcript.txt`: header plus `[mm:ss] Speaker: text`, the full after-call transcript;
//! - `live.txt`: the live lines, written when the live session ends;
//! - `summary.txt`: the summary command's output;
//! - `call.json`: the call's facts and the processing state ([`CallMeta`]), written atomically.
//!
//! The folder name is derived from the call's start and number, so a second run (another PC sharing the data folder,
//! or a retry) lands in the same folder and skips what is finished. A `.claim` file keeps two workers from
//! processing one folder at once.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};

use super::calllog::{CallRecord, Direction};
use crate::phone::device::CallLogRow;
use crate::phone::number;

pub const AUDIO_FILE: &str = "call.wav";
pub const TRANSCRIPT_FILE: &str = "transcript.txt";
pub const LIVE_FILE: &str = "live.txt";
pub const SUMMARY_FILE: &str = "summary.txt";
pub const META_FILE: &str = "call.json";
const CLAIM_FILE: &str = ".claim";
/// A claim older than this belongs to a crashed worker (workers refresh it between steps).
const CLAIM_STALE: Duration = Duration::from_secs(30 * 60);
/// Pending folders older than this are not looked at on connection.
const PENDING_HORIZON_DAYS: i64 = 60;
/// A call-log row and an archived call or a `calls.csv` record are "the same call" within this many seconds.
pub const SAME_CALL_SECS: i64 = 90;
/// The sweep always looks this far back in the phone's call log.
pub const SWEEP_MIN_DAYS: i64 = 7;
/// The sweep looks further back, up to this, as long as the phone still holds recordings from then: calls made while
/// the phone was away from the PC for weeks are still fetched. Equal to the pending horizon, so every folder the sweep
/// creates is processed.
pub const SWEEP_MAX_DAYS: i64 = PENDING_HORIZON_DAYS;
const FOLDER_TIME: &str = "%Y-%m-%d_%H%M%S";

/// Failed searches for the recording before a pending call is closed as [`ArchiveState::NoRecording`].
pub const MAX_ATTEMPTS: u32 = 3;
/// A call this old is closed as [`ArchiveState::NoRecording`] at its first failed search: the recorder finishes a
/// call's WAV within seconds, so a recording that is still missing a day later will not appear.
pub const NO_RECORDING_AFTER: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// Serialises read-modify-write cycles of `call.json` inside this process.
static META_LOCK: Mutex<()> = Mutex::new(());

fn meta_lock() -> std::sync::MutexGuard<'static, ()> {
    META_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Processing state of an archived call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveState {
    /// Audio or text still to be fetched or made.
    Pending,
    Done,
    /// The phone has no recording of the call; it is not searched for again. Outcome and note stay.
    NoRecording,
    /// Gave up; the reason is shown on the card.
    Failed(String),
}

impl From<ArchiveState> for String {
    fn from(s: ArchiveState) -> Self {
        match s {
            ArchiveState::Pending => "pending".into(),
            ArchiveState::Done => "done".into(),
            ArchiveState::NoRecording => "no-recording".into(),
            ArchiveState::Failed(why) => format!("failed: {why}"),
        }
    }
}

impl From<String> for ArchiveState {
    fn from(s: String) -> Self {
        match s.as_str() {
            "done" => Self::Done,
            "pending" => Self::Pending,
            "no-recording" => Self::NoRecording,
            other => Self::Failed(other.strip_prefix("failed:").unwrap_or(other).trim().to_string()),
        }
    }
}

impl Serialize for ArchiveState {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        String::from(self.clone()).serialize(s)
    }
}

impl<'de> Deserialize<'de> for ArchiveState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d).map(Self::from)
    }
}

/// `call.json`: the call's facts and its processing state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallMeta {
    /// E.164 when known, otherwise as the phone reported it; empty for hidden numbers.
    pub number: String,
    #[serde(default)]
    pub name: String,
    pub direction: Direction,
    /// RFC 3339 local time of the first ring or dial.
    pub start: String,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub duration_sec: Option<u32>,
    #[serde(default)]
    pub reached: Option<bool>,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub next_call: String,
    /// Where the recording lay on the phone.
    #[serde(default)]
    pub phone_recording: Option<String>,
    /// The phone still holds `phone_recording`: set when it is pulled, cleared just before Muhatap deletes the
    /// phone's copy. A folder written before this was kept reads `false`. See [`CallMeta::only_copy`].
    #[serde(default)]
    pub on_phone: bool,
    /// The speech engine that made the transcript.
    #[serde(default)]
    pub engine: String,
    pub state: ArchiveState,
    /// How often the phone had no matching recording; see [`CallMeta::recording_missing`].
    #[serde(default)]
    pub attempts: u32,
}

impl CallMeta {
    pub fn new(number: &str, name: &str, direction: Direction, start: DateTime<Local>) -> Self {
        Self {
            number: number.to_string(),
            name: name.to_string(),
            direction,
            start: start.to_rfc3339(),
            answer: None,
            end: None,
            duration_sec: None,
            reached: None,
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            phone_recording: None,
            on_phone: false,
            engine: String::new(),
            state: ArchiveState::Pending,
            attempts: 0,
        }
    }

    pub fn started(&self) -> Option<DateTime<Local>> {
        DateTime::parse_from_rfc3339(&self.start).ok().map(|t| t.with_timezone(&Local))
    }

    /// Counts one search that found no recording. After [`MAX_ATTEMPTS`] searches, or once the call is
    /// [`NO_RECORDING_AFTER`] old, the call is closed as [`ArchiveState::NoRecording`]; returns `true` then.
    /// Outcome, note and the other facts are kept.
    pub fn recording_missing(&mut self, now: DateTime<Local>) -> bool {
        self.attempts += 1;
        let old = self.started().is_none_or(|t| now - t >= NO_RECORDING_AFTER);
        let closed = self.attempts >= MAX_ATTEMPTS || old;
        if closed {
            self.state = ArchiveState::NoRecording;
        }
        closed
    }

    /// `call.wav` may be the only copy of the recording: it came from the phone and the phone's copy is (or may be)
    /// gone. Such audio is kept when the number turns out personal, because deleting it would lose the recording
    /// everywhere; while the phone still has its copy (or nothing names one yet, a pull just finished) the archived
    /// audio of a personal call goes.
    pub fn only_copy(&self) -> bool {
        self.phone_recording.is_some() && !self.on_phone
    }
}

/// `2026-11-25_140503_905321234567`; `hidden` replaces the digits for withheld numbers.
pub fn folder_name(started: DateTime<Local>, number: &str) -> String {
    let digits = number::digits(number);
    let who = if digits.is_empty() { "hidden" } else { digits.as_str() };
    format!("{}_{who}", started.format(FOLDER_TIME))
}

/// `<data_dir>/calls/<YYYY-MM>/<folder name>`.
pub fn folder_path(data_dir: &Path, started: DateTime<Local>, number: &str) -> PathBuf {
    data_dir.join("calls").join(started.format("%Y-%m").to_string()).join(folder_name(started, number))
}

/// The folder path relative to the data folder, with forward slashes (the `calls.csv` `archive` column).
pub fn relative_path(data_dir: &Path, folder: &Path) -> String {
    let rel = folder.strip_prefix(data_dir).unwrap_or(folder);
    rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/")
}

/// Writes `bytes` to `path` through a temp file that is flushed to disk and renamed over it (retried while another
/// program holds the file), so readers never see half a file and a power cut never leaves an empty one. See
/// [`super::write_replace`].
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    super::write_replace(path, bytes)
}

/// One call's folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFolder {
    path: PathBuf,
}

impl CallFolder {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The folder this call belongs to (not created).
    pub fn locate(data_dir: &Path, started: DateTime<Local>, number: &str) -> Self {
        Self::at(folder_path(data_dir, started, number))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Creates the folder (and its parents) when missing.
    pub fn ensure_dir(&self) -> Result<()> {
        std::fs::create_dir_all(&self.path).with_context(|| format!("creating {}", self.path.display()))
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    pub fn audio(&self) -> PathBuf {
        self.file(AUDIO_FILE)
    }

    /// The finished recording exists (a pull in progress is `call.wav.part` and does not count).
    pub fn has_audio(&self) -> bool {
        self.audio().is_file()
    }

    pub fn has(&self, name: &str) -> bool {
        self.file(name).is_file()
    }

    /// Creates the folder and `call.json` from `meta`. When `call.json` exists already (second run, another PC) the
    /// existing one is kept and returned.
    pub fn create(&self, meta: &CallMeta) -> Result<CallMeta> {
        std::fs::create_dir_all(&self.path).with_context(|| format!("creating {}", self.path.display()))?;
        let _g = meta_lock();
        if let Ok(existing) = self.read_meta() {
            return Ok(existing);
        }
        self.write_meta_unlocked(meta)?;
        Ok(meta.clone())
    }

    pub fn read_meta(&self) -> Result<CallMeta> {
        let path = self.file(META_FILE);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn write_meta(&self, meta: &CallMeta) -> Result<()> {
        let _g = meta_lock();
        self.write_meta_unlocked(meta)
    }

    fn write_meta_unlocked(&self, meta: &CallMeta) -> Result<()> {
        let json = serde_json::to_string_pretty(meta).context("serialising call.json")?;
        write_atomic(&self.file(META_FILE), json.as_bytes())
    }

    /// Read-modify-write of `call.json`; returns the new content.
    pub fn update_meta(&self, f: impl FnOnce(&mut CallMeta)) -> Result<CallMeta> {
        let _g = meta_lock();
        let mut meta = self.read_meta()?;
        f(&mut meta);
        self.write_meta_unlocked(&meta)?;
        Ok(meta)
    }

    /// Stores the processing fields of the worker's copy `meta` (state, searches, engine, phone recording) on a fresh
    /// read of `call.json`. The worker holds its copy through the recorder wait, the pull and the transcription, and
    /// the user's outcome, note and next call may be saved into the file meanwhile: those stay. So does `on_phone`,
    /// which only the pull and the phone cleanup write.
    pub fn write_progress(&self, meta: &CallMeta) -> Result<CallMeta> {
        self.update_meta(|m| {
            m.state = meta.state.clone();
            m.attempts = meta.attempts;
            m.engine.clone_from(&meta.engine);
            m.phone_recording.clone_from(&meta.phone_recording);
        })
    }

    /// Writes a text file of the folder atomically.
    pub fn write_text(&self, name: &str, text: &str) -> Result<()> {
        let mut text = text.to_string();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        write_atomic(&self.file(name), text.as_bytes())
    }

    /// Takes the right to process this folder; `None` when another worker (here or on another PC) holds it.
    pub fn claim(&self) -> Result<Option<Claim>> {
        let path = self.file(CLAIM_FILE);
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Some(Claim { path })),
                Err(e)
                    if matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied) =>
                {
                    let stale = std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| SystemTime::now().duration_since(t).ok())
                        .is_some_and(|age| age > CLAIM_STALE);
                    if !stale {
                        return Ok(None);
                    }
                    let _ = std::fs::remove_file(&path);
                }
                Err(e) => return Err(e).with_context(|| format!("claiming {}", self.path.display())),
            }
        }
        Ok(None)
    }
}

/// Held while a worker processes a folder; removed on drop.
#[derive(Debug)]
pub struct Claim {
    path: PathBuf,
}

impl Claim {
    /// Keeps the claim from going stale during a long job.
    pub fn refresh(&self) {
        let _ = std::fs::write(&self.path, std::process::id().to_string());
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A folder found by name: its start and the digits of its number (`hidden` gives an empty string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub folder: CallFolder,
    pub start: DateTime<Local>,
    pub digits: String,
}

/// Parses `YYYY-MM-DD_HHMMSS_<digits|hidden>`.
pub fn parse_folder_name(name: &str) -> Option<(DateTime<Local>, String)> {
    let (stamp, who) = (name.get(..17)?, name.get(18..)?);
    let naive = NaiveDateTime::parse_from_str(stamp, FOLDER_TIME).ok()?;
    let start = Local.from_local_datetime(&naive).earliest()?;
    let digits = if who == "hidden" { String::new() } else { who.to_string() };
    digits.chars().all(|c| c.is_ascii_digit()).then_some((start, digits))
}

/// Every archive folder whose start is at or after `since`, oldest first. Only month folders that can contain such
/// a start are opened. A folder that cannot be read is left out; see [`list_folders_strict`].
pub fn list_folders(data_dir: &Path, since: DateTime<Local>) -> Vec<Listed> {
    scan_folders(data_dir, since, false).unwrap_or_default()
}

/// [`list_folders`] for a caller that must see every folder or none: an error when the archive (`calls`), one of
/// its month folders or an entry cannot be read, or the data folder itself is not there (a drive that is not
/// mounted yet). A data folder without `calls` is an empty archive. The phone cleanup must not act on a listing with
/// folders missing: it would take their recordings for no one's.
pub fn list_folders_strict(data_dir: &Path, since: DateTime<Local>) -> std::io::Result<Vec<Listed>> {
    scan_folders(data_dir, since, true)
}

fn scan_folders(data_dir: &Path, since: DateTime<Local>, strict: bool) -> std::io::Result<Vec<Listed>> {
    // Lenient: what cannot be read is skipped. Strict: the first error ends the listing.
    fn entries(dir: &Path, strict: bool) -> std::io::Result<Vec<std::fs::DirEntry>> {
        match std::fs::read_dir(dir) {
            Ok(it) if strict => it.collect(),
            Ok(it) => Ok(it.flatten().collect()),
            Err(e) if strict => Err(std::io::Error::new(e.kind(), format!("{}: {e}", dir.display()))),
            Err(_) => Ok(Vec::new()),
        }
    }
    let root = data_dir.join("calls");
    // A data folder with no call archived yet: an empty archive, not an unreadable one.
    if strict
        && std::fs::metadata(&root).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        && std::fs::metadata(data_dir).is_ok_and(|m| m.is_dir())
    {
        return Ok(Vec::new());
    }
    let first_month = since.format("%Y-%m").to_string();
    let mut months: Vec<PathBuf> = entries(&root, strict)?
        .into_iter()
        .filter(|e| e.file_name().to_string_lossy().as_ref() >= first_month.as_str())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    months.sort();
    let mut out = Vec::new();
    for month in months {
        for entry in entries(&month, strict)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((start, digits)) = parse_folder_name(&name) else { continue };
            if start >= since && entry.path().is_dir() {
                out.push(Listed { folder: CallFolder::at(entry.path()), start, digits });
            }
        }
    }
    out.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.folder.path.cmp(&b.folder.path)));
    Ok(out)
}

/// Every archive folder, oldest first.
pub fn list_all(data_dir: &Path) -> Vec<Listed> {
    list_folders(data_dir, DateTime::<Local>::from(SystemTime::UNIX_EPOCH))
}

/// How far back the sweep reads the call log: [`SWEEP_MIN_DAYS`], or back to a day before the oldest recording still
/// on the phone (`oldest_recording`, Unix seconds of its last change), but never more than [`SWEEP_MAX_DAYS`].
pub fn sweep_horizon(now: DateTime<Local>, oldest_recording: Option<i64>) -> DateTime<Local> {
    let min = now - chrono::Duration::days(SWEEP_MIN_DAYS);
    let max = now - chrono::Duration::days(SWEEP_MAX_DAYS);
    let Some(at) = oldest_recording.and_then(|t| Local.timestamp_opt(t, 0).single()) else { return min };
    (at - chrono::Duration::days(1)).clamp(max, min)
}

/// Folders whose `call.json` says `pending`, oldest first (look-back of 60 days).
pub fn list_pending(data_dir: &Path, now: DateTime<Local>) -> Vec<(CallFolder, CallMeta)> {
    list_folders(data_dir, now - chrono::Duration::days(PENDING_HORIZON_DAYS))
        .into_iter()
        .filter_map(|l| {
            let meta = l.folder.read_meta().ok()?;
            (meta.state == ArchiveState::Pending).then_some((l.folder, meta))
        })
        .collect()
}

/// A call we already have: the call-log row counts as the same call when its start lies within
/// [`SAME_CALL_SECS`] of `[from_ts, to_ts]` and the number keys are equal. A known call without a number (hidden,
/// or a call joined midway whose number was never read) covers any row in that window: archiving the row again
/// would transcribe the same recording a second time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub key: String,
    pub from_ts: i64,
    pub to_ts: i64,
}

impl Known {
    fn covers(&self, key: &str, ts: i64) -> bool {
        (self.key.is_empty() || self.key == key)
            && ts >= self.from_ts - SAME_CALL_SECS
            && ts <= self.to_ts + SAME_CALL_SECS
    }
}

/// Archive folders as known calls.
pub fn known_from_folders(folders: &[Listed], cc: &str) -> Vec<Known> {
    folders
        .iter()
        .map(|l| {
            let key = if l.digits.is_empty() { String::new() } else { number::key(&format!("+{}", l.digits), cc) };
            Known { key, from_ts: l.start.timestamp(), to_ts: l.start.timestamp() }
        })
        .collect()
}

/// `calls.csv` records as known calls. Their time has minute resolution, so they cover a whole minute.
pub fn known_from_records(records: &[CallRecord], cc: &str) -> Vec<Known> {
    records
        .iter()
        .filter_map(|r| {
            let naive = NaiveDateTime::parse_from_str(&r.time, "%Y-%m-%d %H:%M").ok()?;
            let ts = Local.from_local_datetime(&naive).earliest()?.timestamp();
            Some(Known { key: number::key(&r.number, cc), from_ts: ts, to_ts: ts + 59 })
        })
        .collect()
}

/// A reached call from the phone's call log that still has to be archived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepCall {
    /// As the call log has it (empty for hidden numbers).
    pub number: String,
    pub started: DateTime<Local>,
    pub duration_sec: u32,
    pub direction: Direction,
}

/// Picks the call-log rows to archive: reached (duration > 0), not older than `since_ms`, not already known and
/// accepted by `eligible` (the transcription rule: not personal, a contact when `contacts_only`). Oldest first.
pub fn select_sweep(
    rows: &[CallLogRow],
    known: &[Known],
    since_ms: i64,
    cc: &str,
    mut eligible: impl FnMut(&str) -> bool,
) -> Vec<SweepCall> {
    let mut seen: HashSet<(String, i64)> = HashSet::new();
    let mut picked: Vec<SweepCall> = rows
        .iter()
        .filter(|r| r.duration > 0 && r.date_ms >= since_ms)
        .filter_map(|r| {
            let started = Local.timestamp_millis_opt(r.date_ms).single()?;
            let key = number::key(&r.number, cc);
            if known.iter().any(|k| k.covers(&key, started.timestamp())) || !seen.insert((key, r.date_ms)) {
                return None;
            }
            eligible(&r.number).then(|| SweepCall {
                number: r.number.clone(),
                started,
                duration_sec: r.duration,
                direction: if r.kind == Some(2) { Direction::Outgoing } else { Direction::Incoming },
            })
        })
        .collect();
    picked.sort_by_key(|c| c.started);
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(h: u32, m: u32, s: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 25, h, m, s).unwrap()
    }

    fn meta(start: DateTime<Local>, number: &str) -> CallMeta {
        CallMeta::new(number, "Ali", Direction::Incoming, start)
    }

    fn row(number: &str, start: DateTime<Local>, duration: u32, kind: u8) -> CallLogRow {
        CallLogRow { number: number.into(), date_ms: start.timestamp_millis(), duration, kind: Some(kind) }
    }

    #[test]
    fn folder_naming() {
        let t = at(14, 5, 3);
        assert_eq!(folder_name(t, "+90 532 123 45 67"), "2026-11-25_140503_905321234567");
        assert_eq!(folder_name(t, ""), "2026-11-25_140503_hidden");
        let p = folder_path(Path::new("D:/data"), t, "+905321234567");
        assert_eq!(relative_path(Path::new("D:/data"), &p), "calls/2026-11/2026-11-25_140503_905321234567");
        let (start, digits) = parse_folder_name("2026-11-25_140503_905321234567").unwrap();
        assert_eq!((start, digits.as_str()), (t, "905321234567"));
        assert_eq!(parse_folder_name("2026-11-25_140503_hidden").unwrap().1, "");
        assert!(parse_folder_name("notes").is_none());
    }

    #[test]
    fn meta_round_trip_and_state_strings() {
        let dir = tempfile::tempdir().unwrap();
        let folder = CallFolder::locate(dir.path(), at(9, 0, 0), "+905321234567");
        let mut m = meta(at(9, 0, 0), "+905321234567");
        m.duration_sec = Some(61);
        m.reached = Some(true);
        assert_eq!(folder.create(&m).unwrap(), m);
        assert_eq!(folder.read_meta().unwrap(), m);
        let json = std::fs::read_to_string(folder.file(META_FILE)).unwrap();
        assert!(json.contains("\"state\": \"pending\""), "{json}");
        folder.update_meta(|m| m.state = ArchiveState::Failed("no recording".into())).unwrap();
        let json = std::fs::read_to_string(folder.file(META_FILE)).unwrap();
        assert!(json.contains("\"state\": \"failed: no recording\""), "{json}");
        assert_eq!(folder.read_meta().unwrap().state, ArchiveState::Failed("no recording".into()));
        assert!(!folder.file("call.json.tmp").exists());
        assert_eq!(folder.read_meta().unwrap().started(), Some(at(9, 0, 0)));
    }

    #[test]
    fn missing_recording_closes_the_call_after_three_searches_or_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let t = at(9, 0, 0);
        let folder = CallFolder::locate(dir.path(), t, "+905321234567");
        let mut m = meta(t, "+905321234567");
        m.outcome = "Görüşüldü".into();
        m.note = "teklif istedi".into();
        folder.create(&m).unwrap();
        // A fresh call: two misses keep it pending, the third closes it.
        assert!(!m.recording_missing(at(9, 5, 0)));
        assert!(!m.recording_missing(at(10, 0, 0)));
        assert_eq!(m.state, ArchiveState::Pending);
        assert!(m.recording_missing(at(11, 0, 0)));
        assert_eq!((m.state.clone(), m.attempts), (ArchiveState::NoRecording, 3));
        folder.write_meta(&m).unwrap();
        // Closed for good: not pending any more, outcome and note kept, the state string survives a round trip.
        assert!(list_pending(dir.path(), at(12, 0, 0)).is_empty());
        let back = folder.read_meta().unwrap();
        assert_eq!(
            (back.state, back.outcome.as_str(), back.note.as_str()),
            (ArchiveState::NoRecording, "Görüşüldü", "teklif istedi")
        );
        let json = std::fs::read_to_string(folder.file(META_FILE)).unwrap();
        assert!(json.contains("\"state\": \"no-recording\""), "{json}");

        // A call older than a day is closed at its first miss.
        let mut old = meta(t, "+905321234567");
        assert!(old.recording_missing(t + NO_RECORDING_AFTER));
        assert_eq!((old.state, old.attempts), (ArchiveState::NoRecording, 1));
        let mut young = meta(t, "+905321234567");
        assert!(!young.recording_missing(t + NO_RECORDING_AFTER - chrono::TimeDelta::minutes(1)));
    }

    #[test]
    fn second_run_finds_the_existing_folder_and_keeps_its_state() {
        let dir = tempfile::tempdir().unwrap();
        let t = at(9, 0, 0);
        let first = CallFolder::locate(dir.path(), t, "+905321234567");
        first.create(&meta(t, "+905321234567")).unwrap();
        first.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        // Another PC or a retry derives the same folder and gets the finished state back.
        let second = CallFolder::locate(dir.path(), t, "+905321234567");
        assert_eq!(second, first);
        let got = second.create(&meta(t, "+905321234567")).unwrap();
        assert_eq!(got.state, ArchiveState::Done);
    }

    /// The phone cleanup lists strictly: a data folder that is not there (a drive not mounted yet) is an error, not
    /// an empty archive whose recordings no one claims.
    #[test]
    fn a_strict_listing_fails_when_the_archive_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let since = at(0, 0, 0) - chrono::Duration::days(1);
        let missing = dir.path().join("not-mounted");
        assert!(list_folders(&missing, since).is_empty());
        assert!(list_folders_strict(&missing, since).is_err());
        // No call archived yet: the data folder is there, `calls` is not.
        assert_eq!(list_folders_strict(dir.path(), since).unwrap(), Vec::new());
        // `calls` is a file, not a folder: it cannot be listed.
        let odd = dir.path().join("odd");
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("calls"), b"").unwrap();
        assert!(list_folders_strict(&odd, since).is_err());
        let t = at(9, 0, 0);
        CallFolder::locate(dir.path(), t, "+905321234567").create(&meta(t, "+905321234567")).unwrap();
        let strict = list_folders_strict(dir.path(), since).unwrap();
        assert_eq!(strict.len(), 1);
        assert_eq!(strict, list_folders(dir.path(), since));
    }

    /// core-store.3: the worker's progress does not wipe the note the user saved while it pulled and transcribed.
    #[test]
    fn progress_keeps_the_note_saved_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let t = at(9, 0, 0);
        let folder = CallFolder::locate(dir.path(), t, "+905550000001");
        let mut worker = folder.create(&meta(t, "+905550000001")).unwrap();
        folder
            .update_meta(|m| {
                m.outcome = "Görüştük".into();
                m.note = "salı tekrar ara".into();
                m.next_call = "2026-12-01".into();
            })
            .unwrap();
        worker.phone_recording = Some("/sdcard/rec.wav".into());
        worker.engine = "whisper base".into();
        worker.state = ArchiveState::Done;
        folder.write_progress(&worker).unwrap();
        let got = folder.read_meta().unwrap();
        assert_eq!((got.outcome.as_str(), got.note.as_str()), ("Görüştük", "salı tekrar ara"));
        assert_eq!(got.next_call, "2026-12-01");
        assert_eq!((got.state, got.engine.as_str()), (ArchiveState::Done, "whisper base"));
        assert_eq!(got.phone_recording.as_deref(), Some("/sdcard/rec.wav"));
    }

    /// core note 4: whether `call.wav` may be the only copy. A folder written before `on_phone` existed counts as
    /// such, and the worker's progress never brings back a phone copy the cleanup deleted.
    #[test]
    fn the_phone_copy_is_tracked_apart_from_the_progress() {
        let dir = tempfile::tempdir().unwrap();
        let t = at(9, 0, 0);
        let folder = CallFolder::locate(dir.path(), t, "+905550000001");
        let mut worker = folder.create(&meta(t, "+905550000001")).unwrap();
        assert!(!worker.only_copy(), "nothing pulled yet");
        worker = folder
            .update_meta(|m| {
                m.phone_recording = Some("/sdcard/rec.wav".into());
                m.on_phone = true;
            })
            .unwrap();
        assert!(!worker.only_copy());
        folder.update_meta(|m| m.on_phone = false).unwrap();
        worker.state = ArchiveState::Done;
        assert!(folder.write_progress(&worker).unwrap().only_copy());
        let old: CallMeta = serde_json::from_str(
            r#"{"number":"+905550000001","direction":"incoming","start":"2026-11-25T09:00:00+03:00",
                "phone_recording":"/sdcard/rec.wav","state":"done"}"#,
        )
        .unwrap();
        assert!(old.only_copy());
    }

    #[test]
    fn claim_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let folder = CallFolder::at(dir.path().to_path_buf());
        let claim = folder.claim().unwrap().expect("first claim");
        assert!(folder.claim().unwrap().is_none());
        claim.refresh();
        drop(claim);
        assert!(folder.claim().unwrap().is_some());
    }

    #[test]
    fn pending_folders_come_oldest_first_and_done_ones_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let now = Local.with_ymd_and_hms(2026, 11, 25, 18, 0, 0).unwrap();
        let t_new = at(10, 0, 0);
        let t_old = Local.with_ymd_and_hms(2026, 10, 30, 8, 0, 0).unwrap();
        let t_mid = at(9, 0, 0) - chrono::Duration::days(3);
        let t_done = at(8, 0, 0);
        for (t, n) in [(t_new, "+905321111111"), (t_old, "+905322222222"), (t_mid, ""), (t_done, "+905323333333")] {
            CallFolder::locate(dir.path(), t, n).create(&meta(t, n)).unwrap();
        }
        CallFolder::locate(dir.path(), t_done, "+905323333333").update_meta(|m| m.state = ArchiveState::Done).unwrap();
        let order: Vec<_> = list_pending(dir.path(), now).into_iter().map(|(_, m)| m.started().unwrap()).collect();
        assert_eq!(order, [t_old, t_mid, t_new]);
    }

    #[test]
    fn sweep_selects_reached_unknown_eligible_calls_oldest_first() {
        let cc = "90";
        let t1 = at(9, 0, 0);
        let t2 = at(10, 0, 0);
        let t3 = at(11, 0, 0);
        let rows = vec![
            row("05321111111", t3, 30, 1),                             // new, reached
            row("05322222222", t2, 0, 3),                              // missed: duration 0
            row("05323333333", t2, 50, 2),                             // outgoing, reached
            row("05324444444", t1, 20, 1),                             // personal
            row("05325555555", t1, 45, 1),                             // already archived (folder 20 s off)
            row("05326666666", t1, 45, 1),                             // already in calls.csv (same minute)
            row("", t3, 12, 1),                                        // hidden, reached
            row("05327777777", t1 - chrono::Duration::days(9), 45, 1), // too old
        ];
        let folders = vec![Listed {
            folder: CallFolder::at(PathBuf::from("x")),
            start: t1 + chrono::Duration::seconds(20),
            digits: "905325555555".into(),
        }];
        let rec = CallRecord {
            time: t1.format("%Y-%m-%d %H:%M").to_string(),
            number: "+905326666666".into(),
            name: String::new(),
            direction: Direction::Incoming,
            duration_sec: Some(45),
            reached: Some(true),
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            archive: String::new(),
            channel: String::new(),
        };
        let mut known = known_from_folders(&folders, cc);
        known.extend(known_from_records(&[rec], cc));
        let since = (t1 - chrono::Duration::days(7)).timestamp_millis();
        let personal = number::key("05324444444", cc);
        let got = select_sweep(&rows, &known, since, cc, |n| number::key(n, cc) != personal);
        let who: Vec<_> = got.iter().map(|c| (c.number.as_str(), c.started, c.direction)).collect();
        assert_eq!(
            who,
            [
                ("05323333333", t2, Direction::Outgoing),
                ("05321111111", t3, Direction::Incoming),
                ("", t3, Direction::Incoming),
            ]
        );
    }

    /// 4.11: a call archived without its number (it could not be read and the user closed the card without picking
    /// one) covers the phone's call-log row of the same moment, so the sweep does not archive that call twice.
    #[test]
    fn a_folder_without_a_number_covers_the_same_call_in_the_sweep() {
        let cc = "90";
        let t = at(9, 0, 0);
        let rows = vec![row("05551111111", t, 30, 1), row("05552222222", t + chrono::Duration::hours(1), 30, 1)];
        let folders = vec![Listed { folder: CallFolder::at(PathBuf::from("x")), start: t, digits: String::new() }];
        let known = known_from_folders(&folders, cc);
        let since = (t - chrono::Duration::days(1)).timestamp_millis();
        let got = select_sweep(&rows, &known, since, cc, |_| true);
        let who: Vec<_> = got.iter().map(|c| c.number.as_str()).collect();
        assert_eq!(who, ["05552222222"], "only the call far from the unnumbered folder");
    }

    #[test]
    fn sweep_reaches_back_to_the_oldest_recording_on_the_phone() {
        let now = at(12, 0, 0);
        let days = |d: i64| now - chrono::Duration::days(d);
        assert_eq!(sweep_horizon(now, None), days(SWEEP_MIN_DAYS), "no recordings: the last week");
        assert_eq!(sweep_horizon(now, Some(days(2).timestamp())), days(SWEEP_MIN_DAYS), "never less than a week");
        assert_eq!(sweep_horizon(now, Some(days(20).timestamp())), days(21), "a day before the oldest recording");
        assert_eq!(sweep_horizon(now, Some(days(400).timestamp())), days(SWEEP_MAX_DAYS), "never more than the cap");
    }
}
