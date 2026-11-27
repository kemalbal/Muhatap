//! `calls.csv`: Muhatap's record of handled calls. OWNER: store agent.
//!
//! The file is Muhatap's own, but the user may open it in Excel and save it again: Turkish Excel then writes `;` and
//! Windows-1254, and rewrites times, dates and numbers. Every read and write follows the file's own separator and
//! encoding, and rewritten values read back in Muhatap's form, so such a file keeps working.
//!
//! Next to it: `calls.pending.csv` holds rows `calls.csv` did not take yet (held open by Excel; renamed to
//! `calls.pending.writing` while they are written), `calls.pending.more.csv` new rows that neither took while another
//! program held both, and `calls.unsaved.csv` rows `calls.csv` can never take as it is, for the user; see
//! [`CallLog::write_rows`].

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::{NaiveDate, NaiveDateTime};
use serde::{Deserialize, Deserializer, Serialize};

use super::encoding::{self, TextEncoding};
use super::ends_with_newline;
use super::lock::{DEFAULT_SUFFIX, FileLock, LockError};
use crate::phone::number;

const LOCK_WAIT: Duration = Duration::from_secs(5);
/// How long opening a file for appending, or renaming one, is retried while another program holds it.
const APPEND_RETRY_FOR: Duration = Duration::from_secs(1);
const UTF8_BOM: &str = "\u{feff}";

/// Columns added after the first release, in the order they are appended to an older file's header.
const COLUMNS_ADDED_LATER: [&str; 2] = ["archive", "channel"];
/// The columns a row needs to be read back ([`CallRecord`]'s fields without a default): without one of them in the
/// header no row can be read, so nothing is appended to such a file.
const REQUIRED_COLUMNS: [&str; 7] = ["time", "number", "name", "direction", "outcome", "note", "next_call"];
/// Rows `calls.csv` did not take yet (held open by Excel, its lock busy) wait here, in its columns and UTF-8, so they
/// survive a quit, a crash or a power cut. Removed once empty.
const PENDING_FILE: &str = "calls.pending.csv";
/// `calls.pending.csv` while its rows are written to `calls.csv` ([`CallLog::write_rows`]): the rename shows that no
/// other program holds it, so the rows written can be taken out of it. No `.csv` ending, so nobody opens it in Excel.
const CLAIMED_FILE: &str = "calls.pending.writing";
/// New rows `calls.csv` did not take while `calls.pending.csv` could not be claimed (another program holds it open, so
/// they cannot be added to it either) wait here, in the same columns and UTF-8, so they survive a quit, a crash or a
/// power cut too. The next claim takes them in after the claimed rows; removed then.
const SPILL_FILE: &str = "calls.pending.more.csv";
/// `calls.pending.more.csv` while its rows are taken in: the rename shows that no other program holds it, so it can be
/// removed once its rows are in the claimed file.
const SPILL_TAKEN_FILE: &str = "calls.pending.more.writing";
/// Rows `calls.csv` can never take as it is (its header is broken, a character does not fit) are kept here with the
/// reason, for the user to move by hand. Muhatap never tries them again and never deletes the file.
const UNSAVED_FILE: &str = "calls.unsaved.csv";

/// `calls.csv` exists but its first line lacks a column every row needs (a hand edit renamed or removed it, or the
/// file is not a call log). Nothing is added to it: no row could be read back. The runtime tells the user in plain
/// words.
#[derive(Debug)]
pub struct HeaderBroken {
    pub path: PathBuf,
    /// The needed columns the header lacks.
    pub missing: Vec<String>,
}

impl std::fmt::Display for HeaderBroken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (path, missing) = (self.path.display(), self.missing.join(", "));
        write!(f, "the first line of {path} lacks the column(s) {missing}; nothing was added")
    }
}

impl std::error::Error for HeaderBroken {}

impl HeaderBroken {
    /// The [`HeaderBroken`] somewhere in `e`'s chain.
    pub fn find(e: &anyhow::Error) -> Option<&Self> {
        e.chain().find_map(|c| c.downcast_ref::<Self>())
    }
}

/// How a CSV file of Muhatap's is written: its separator and text encoding.
#[derive(Debug, Clone, Copy)]
pub(super) struct Dialect {
    pub(super) delimiter: u8,
    pub(super) encoding: TextEncoding,
}

/// The file's text as UTF-8 (a byte-order mark stays in front) and its dialect.
pub(super) fn read_text(path: &Path) -> Result<(Vec<u8>, Dialect)> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let (text, encoding) = encoding::to_utf8(raw);
    let body = text.strip_prefix(UTF8_BOM.as_bytes()).unwrap_or(&text);
    let delimiter = super::contacts::detect_delimiter(body);
    Ok((text, Dialect { delimiter, encoding }))
}

/// A reader of a file's rows under its header, in the file's dialect (a byte-order mark is skipped).
pub(super) fn rows_reader(text: &[u8], dialect: Dialect) -> csv::Reader<&[u8]> {
    let body = text.strip_prefix(UTF8_BOM.as_bytes()).unwrap_or(text);
    csv::ReaderBuilder::new().delimiter(dialect.delimiter).flexible(true).from_reader(body)
}

/// A header field without a byte-order mark and spaces.
fn header_name(field: &str) -> &str {
    field.trim_start_matches(UTF8_BOM).trim()
}

/// Opens `path` for appending, creating it when missing; see [`unless_held`].
pub(super) fn open_append(path: &Path) -> Result<std::fs::File> {
    unless_held(path, "opening", || OpenOptions::new().read(true).append(true).create(true).open(path))
}

/// Runs `op` on `path` (`what` names it for the log). Another program holding the file without sharing writes or
/// deletes (Excel keeps an open CSV that way) is waited out for a moment and then reported as [`super::FileBusy`],
/// so the user is told to close it rather than shown a bare failure.
fn unless_held<T>(path: &Path, what: &str, mut op: impl FnMut() -> std::io::Result<T>) -> Result<T> {
    let deadline = Instant::now() + APPEND_RETRY_FOR;
    let mut pause = Duration::from_millis(20);
    loop {
        match op() {
            Ok(done) => return Ok(done),
            Err(e) if super::held_by_another_program(&e) && Instant::now() < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(200));
            }
            Err(e) if super::held_by_another_program(&e) => {
                return Err(super::FileBusy { path: path.to_path_buf(), source: e }.into());
            }
            Err(e) => return Err(e).with_context(|| format!("{what} {}", path.display())),
        }
    }
}

/// The header record of an existing file (names without a byte-order mark) and the file's dialect; `None` when the
/// file has no non-empty first record.
fn read_header(path: &Path) -> Result<Option<(csv::StringRecord, Dialect)>> {
    let (text, dialect) = read_text(path)?;
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(dialect.delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_slice());
    let mut record = csv::StringRecord::new();
    let found = reader.read_record(&mut record).context("reading calls.csv")?;
    let header: csv::StringRecord = record.iter().map(header_name).collect();
    Ok((found && header.iter().any(|f| !f.is_empty())).then_some((header, dialect)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Incoming,
    Outgoing,
}

/// Column order is the CSV header order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallRecord {
    /// Local time, `YYYY-MM-DD HH:MM`.
    pub time: String,
    /// E.164.
    pub number: String,
    pub name: String,
    pub direction: Direction,
    /// Seconds talked; `None` when unknown.
    pub duration_sec: Option<u32>,
    /// Whether the other side was reached (from the call log, not chosen by the user). Read leniently, see
    /// [`excel_bool`].
    #[serde(default, deserialize_with = "excel_bool")]
    pub reached: Option<bool>,
    /// Outcome chosen on the card (may be empty).
    pub outcome: String,
    pub note: String,
    /// Next call date `YYYY-MM-DD` (may be empty).
    pub next_call: String,
    /// The call's archive folder relative to the data folder, forward slashes (may be empty). Rows written before
    /// the column existed read back as empty.
    #[serde(default)]
    pub archive: String,
    /// Empty/`phone`, `whatsapp` or `in-person`. Text keeps older and future producers readable.
    #[serde(default)]
    pub channel: String,
}

/// `true`/`false` as Muhatap writes them, or as Excel saves them back: `TRUE`/`FALSE`, and `DOĞRU`/`YANLIŞ` in
/// Turkish. An empty or other value is unknown, so it never makes the whole row unreadable.
fn excel_bool<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    let text = Option::<String>::deserialize(d)?.unwrap_or_default();
    Ok(match text.trim().to_uppercase().as_str() {
        "TRUE" | "DOĞRU" | "1" => Some(true),
        "FALSE" | "YANLIŞ" | "0" => Some(false),
        _ => None,
    })
}

/// A time Excel wrote back (`1.11.2026 10:00`, `01.11.2026 10:00:00`) as `YYYY-MM-DD HH:MM`.
pub(super) fn excel_time(text: &str) -> Option<String> {
    let text = text.trim();
    ["%d.%m.%Y %H:%M", "%d.%m.%Y %H:%M:%S"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(text, f).ok())
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
}

/// A date Excel wrote back (`1.12.2026`) as `YYYY-MM-DD`.
fn excel_date(text: &str) -> Option<String> {
    NaiveDate::parse_from_str(text.trim(), "%d.%m.%Y").ok().map(|d| d.format("%Y-%m-%d").to_string())
}

/// An E.164 number whose `+` Excel dropped (a number column formatted as a number) with the `+` back. Muhatap writes
/// every number of 7 to 15 digits in E.164, so a value of 8 or more digits alone without a trunk `0` had one.
pub(super) fn excel_number(text: &str) -> Option<String> {
    let n = text.trim();
    (n.len() >= 8 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())).then(|| format!("+{n}"))
}

impl CallRecord {
    /// The record as Muhatap wrote it, from a row the user saved back from Excel. Turkish Excel rewrites the time
    /// as `1.11.2026 10:00` and the next call date as `1.12.2026`, and a number column formatted as a number loses
    /// the `+` of E.164: such a value is read back in Muhatap's form, so the follow-up rules, [`CallLog::records_since`]
    /// and a correction see the same record. A number Excel showed as `9,05555E+11` lost its digits and cannot be
    /// read back.
    fn normalized(mut self) -> Self {
        if let Some(t) = excel_time(&self.time) {
            self.time = t;
        }
        if let Some(d) = excel_date(&self.next_call) {
            self.next_call = d;
        }
        if let Some(n) = excel_number(&self.number) {
            self.number = n;
        }
        self
    }

    /// The record ready for a file in `encoding`. In a Turkish ANSI file every field Muhatap filled (the name from
    /// the contact or phone book, the outcome picked from the profile, the archive path…) gets `?` for a character
    /// the file cannot hold, so such a row is still written; the note, which the user typed, stays as it is and
    /// strict (see [`encoding::fit`]). The log says which fields changed, without their text.
    fn fitted(&self, encoding: TextEncoding) -> Self {
        let (out, changed) = self.fit_fields(encoding);
        if !changed.is_empty() {
            log::info!(
                "calls.csv is saved as Turkish ANSI: characters of the {} it cannot hold were written as '?'",
                changed.join(", ")
            );
        }
        out
    }

    /// [`Self::fitted`] without the log line, and the names of the fields that changed.
    fn fit_fields(&self, encoding: TextEncoding) -> (Self, Vec<&'static str>) {
        let mut out = self.clone();
        let mut changed = Vec::new();
        for (name, field) in [
            ("time", &mut out.time),
            ("number", &mut out.number),
            ("name", &mut out.name),
            ("outcome", &mut out.outcome),
            ("next_call", &mut out.next_call),
            ("archive", &mut out.archive),
            ("channel", &mut out.channel),
        ] {
            if let Some(fit) = encoding::fit(field, encoding) {
                *field = fit;
                changed.push(name);
            }
        }
        (out, changed)
    }
}

/// Whether a failed write to `calls.csv` can succeed later without the user changing anything: another program
/// holds the file (Excel) or its lock. Anything else (a broken header, a character the file cannot hold, a folder
/// that cannot be written to) stays until the user acts.
pub fn can_clear(e: &anyhow::Error) -> bool {
    super::FileBusy::find(e).is_some() || matches!(LockError::find(e), Some(LockError::Busy { .. }))
}

/// What became of the rows given to [`CallLog::write_rows`].
#[derive(Debug, Default)]
pub struct Flush {
    /// Rows now in `calls.csv`.
    pub written: usize,
    /// Rows waiting in `calls.pending.csv` and `calls.pending.more.csv` afterwards.
    pub waiting: usize,
    /// Why rows wait: the write that failed for a reason that can clear ([`can_clear`]), or why
    /// `calls.pending.csv` could not be written.
    pub error: Option<anyhow::Error>,
    /// The errors of the rows moved to `calls.unsaved.csv`, one per row.
    pub set_aside: Vec<anyhow::Error>,
    /// Rows no file took, not even `calls.pending.more.csv` (the folder cannot be written to): the caller keeps them
    /// and gives them again.
    pub kept: Vec<CallRecord>,
}

pub struct CallLog {
    path: PathBuf,
}

impl CallLog {
    pub fn open(dir: &Path) -> Self {
        Self { path: dir.join("calls.csv") }
    }

    /// The file's path (its modified time tells the list when to recompute the follow-ups).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Appends under the file lock, writing the header first if the file is new. An older file first gets the
    /// columns added since (`archive`, `channel`), so the record lines up with its header.
    ///
    /// A file the user saved from Excel keeps its separator and encoding (in Turkish ANSI, see
    /// [`CallRecord::fitted`]). One whose header lacks a needed column gets nothing ([`HeaderBroken`]), and one held
    /// open by another program is [`super::FileBusy`].
    pub fn append(&self, rec: &CallRecord) -> Result<()> {
        let _lock = FileLock::acquire(&self.path, DEFAULT_SUFFIX, LOCK_WAIT)?;
        if self.path.exists() {
            add_missing_columns(&self.path, &COLUMNS_ADDED_LATER)?;
        }
        let mut file = open_append(&self.path)?;
        let is_new = file.metadata()?.len() == 0;
        // An existing file's own column order wins, so a hand-reordered header still gets aligned records.
        let header = if is_new { None } else { read_header(&self.path)? };
        if let Some((header, dialect)) = header {
            if !ends_with_newline(&mut file)? {
                file.write_all(b"\n")?;
            }
            let mut line = record_in_order(&rec.fitted(dialect.encoding), &header, dialect.delimiter)?;
            line.push(b'\n');
            let line = encoding::encode_bytes(&line, dialect.encoding)?;
            file.write_all(&line).context("writing call record")?;
            return Ok(());
        }
        let mut writer = csv::WriterBuilder::new().has_headers(is_new).from_writer(file);
        writer.serialize(rec).context("writing call record")?;
        writer.flush()?;
        Ok(())
    }

    /// Replaces the last record equal to `old` with `new`, or removes it when `new` is `None`. Returns `false` when no
    /// record equals `old` (the file changed since it was read); nothing is written then. A row matches `old` as it
    /// was given or as [`Self::append`] wrote it ([`CallRecord::fitted`]): the card keeps the record with the name it
    /// had, and in a Turkish ANSI file the row says `?` for a character the file cannot hold.
    ///
    /// Only that record's bytes change: other rows, quoting and line endings stay as they are, and the new record
    /// follows the file's column order. The file is replaced through a temp file under the lock.
    pub fn replace(&self, old: &CallRecord, new: Option<&CallRecord>) -> Result<bool> {
        let _lock = FileLock::acquire(&self.path, DEFAULT_SUFFIX, LOCK_WAIT)?;
        if !self.path.exists() {
            return Ok(false);
        }
        // A column is added only when the new record has a value for it; otherwise the file keeps its bytes.
        let needed: Vec<&str> = new
            .map(|n| [("archive", &n.archive), ("channel", &n.channel)])
            .into_iter()
            .flatten()
            .filter(|(_, value)| !value.trim().is_empty())
            .map(|(name, _)| name)
            .collect();
        if !needed.is_empty() {
            add_missing_columns(&self.path, &needed)?;
        }
        let (bytes, dialect) = read_text(&self.path)?;
        let as_written = old.fit_fields(dialect.encoding).0;
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(dialect.delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(bytes.as_slice());
        let mut header: Option<csv::StringRecord> = None;
        let mut found: Option<usize> = None;
        let mut starts: Vec<usize> = Vec::new();
        let mut record = csv::StringRecord::new();
        while reader.read_record(&mut record).context("reading calls.csv")? {
            starts.push(record.position().map_or(0, |p| usize::try_from(p.byte()).unwrap_or(0)));
            match &header {
                None => header = Some(record.iter().map(header_name).collect()),
                Some(h) => {
                    let row = record.deserialize::<CallRecord>(Some(h)).map(CallRecord::normalized);
                    if row.is_ok_and(|r| r == *old || r == as_written) {
                        found = Some(starts.len() - 1);
                    }
                }
            }
        }
        let (Some(header), Some(i)) = (header, found) else { return Ok(false) };
        let (start, end) = (starts[i], starts.get(i + 1).copied().unwrap_or(bytes.len()));
        let chunk = &bytes[start..end];
        let mut out = Vec::with_capacity(bytes.len() + 64);
        out.extend_from_slice(&bytes[..start]);
        if let Some(new) = new {
            // With CRLF the reader starts a record at the `\n` of the line break before it: keep those bytes.
            let lead = chunk.iter().take_while(|b| matches!(b, b'\r' | b'\n')).count();
            let body_len = chunk.iter().rposition(|b| !matches!(b, b'\r' | b'\n')).map_or(lead, |p| p + 1);
            out.extend_from_slice(&chunk[..lead]);
            out.extend_from_slice(&record_in_order(&new.fitted(dialect.encoding), &header, dialect.delimiter)?);
            out.extend_from_slice(&chunk[body_len..]);
        } else if end == bytes.len() && !chunk.ends_with(b"\n") {
            // The last line had no line break: drop the one before it, so the file still ends on a record.
            while out.last().is_some_and(|b| matches!(b, b'\r' | b'\n')) {
                out.pop();
            }
        }
        out.extend_from_slice(&bytes[end..]);
        super::archive::write_atomic(&self.path, &encoding::encode_bytes(&out, dialect.encoding)?)?;
        Ok(true)
    }

    /// Every record whose `time` is at or after `since` (`YYYY-MM-DD HH:MM`), oldest first. A time Excel rewrote is
    /// read in Muhatap's form first ([`CallRecord::normalized`]), so the comparison holds for it too.
    pub fn records_since(&self, since: &str) -> Result<Vec<CallRecord>> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let (text, dialect) = read_text(&self.path)?;
        let mut reader = rows_reader(&text, dialect);
        Ok(reader
            .deserialize::<CallRecord>()
            .filter_map(Result::ok)
            .map(CallRecord::normalized)
            .filter(|r| r.time.as_str() >= since)
            .collect())
    }

    /// Latest `n` records for `number` (matched by number key), newest first.
    pub fn recent_for(&self, number: &str, default_cc: &str, n: usize) -> Result<Vec<CallRecord>> {
        let wanted = number::key(number, default_cc);
        if wanted.is_empty() || !self.path.exists() {
            return Ok(Vec::new());
        }
        let (text, dialect) = read_text(&self.path)?;
        let mut reader = rows_reader(&text, dialect);
        let mut hits = Vec::new();
        for rec in reader.deserialize::<CallRecord>() {
            // A hand-edited row that no longer parses must not hide the rest of the history.
            let Ok(rec) = rec.map(CallRecord::normalized) else { continue };
            if number::key(&rec.number, default_cc) == wanted {
                hits.push(rec);
            }
        }
        hits.reverse();
        hits.truncate(n);
        Ok(hits)
    }

    /// `calls.pending.csv` next to `calls.csv`: rows waiting to be written.
    pub fn pending_path(&self) -> PathBuf {
        self.path.with_file_name(PENDING_FILE)
    }

    /// `calls.unsaved.csv` next to `calls.csv`: rows set aside for the user.
    pub fn unsaved_path(&self) -> PathBuf {
        self.path.with_file_name(UNSAVED_FILE)
    }

    /// `calls.pending.writing` next to `calls.csv`: the waiting rows while they are written.
    fn claimed_path(&self) -> PathBuf {
        self.path.with_file_name(CLAIMED_FILE)
    }

    /// `calls.pending.more.csv` next to `calls.csv`: new rows waiting while `calls.pending.csv` could not be claimed.
    fn spill_path(&self) -> PathBuf {
        self.path.with_file_name(SPILL_FILE)
    }

    /// `calls.pending.more.writing` next to `calls.csv`: the spilled rows while they are taken in.
    fn spill_taken_path(&self) -> PathBuf {
        self.path.with_file_name(SPILL_TAKEN_FILE)
    }

    /// How many rows wait in the spill file, under either of its names.
    fn spilled(&self) -> usize {
        count_rows(&self.spill_path()) + count_rows(&self.spill_taken_path())
    }

    /// Writes `rows` to `calls.csv` after the rows already waiting in `calls.pending.csv`, oldest first. `rows` may be
    /// empty: that writes the waiting ones (the tick, the start-up). Never fails as a whole; see [`Flush`].
    ///
    /// A row whose write fails for a reason that can clear ([`can_clear`]) stops the writing: it and the rows after
    /// it wait in `calls.pending.csv`, which is removed once empty. A row `calls.csv` can never take as it is goes to
    /// `calls.unsaved.csv` with `reason(error)` and the others go on, so one bad row never holds back the rest. While
    /// nothing waits the rows go straight in, and `calls.pending.csv` is not touched.
    ///
    /// The waiting rows are claimed before any of them is written: `calls.pending.csv` is renamed to
    /// `calls.pending.writing` under its lock, the rows of `calls.pending.more.csv` are added after them, and the rows
    /// that did not go in go back under its name. While another program holds it open (Excel showing what waits) it
    /// cannot be renamed, and none of its rows is written ([`super::FileBusy`], naming the file): rows written then
    /// could not be taken out of it, so every try would write them again. `rows` are in no file yet, so they still go
    /// straight to `calls.csv`, and those it does not take either wait in `calls.pending.more.csv` for the next claim.
    /// Only rows that file cannot take stay with the caller ([`Flush::kept`]).
    pub fn write_rows(&self, rows: &[CallRecord], reason: &dyn Fn(&anyhow::Error) -> String) -> Flush {
        let mut flush = Flush::default();
        let (pending, claimed) = (self.pending_path(), self.claimed_path());
        if ![&pending, &claimed, &self.spill_path(), &self.spill_taken_path()].iter().any(|p| p.exists()) {
            let done = self.write_each(rows, reason, &mut flush);
            if done < rows.len() {
                self.queue(&rows[done..], &mut flush);
            }
            return flush;
        }
        let waited = FileLock::acquire(&pending, DEFAULT_SUFFIX, LOCK_WAIT).and_then(|lock| {
            claim(&pending, &claimed)?;
            // A spill file another program holds open waits for a later write; the claimed rows go on.
            let spill_held = self.take_in_spill(&claimed).err();
            Ok((lock, read_pending(&claimed)?, spill_held))
        });
        let (_lock, mut all, spill_held) = match waited {
            Ok(got) => got,
            Err(e) => {
                // None of the waiting rows is written: they stay where they are. The new rows are in no file yet, so
                // writing them cannot write anything twice: they go straight in, and what calls.csv refuses too waits
                // in the spill file. The claim's error names the file to close.
                let done = self.write_each(rows, reason, &mut flush);
                if done < rows.len() {
                    self.spill(&rows[done..], &mut flush);
                }
                flush.waiting = count_rows(&pending) + count_rows(&claimed) + self.spilled();
                flush.error = Some(e);
                return flush;
            }
        };
        // A pending file beside the claim (only a hand copy makes one) waits for the next write.
        let beside = pending.exists().then(|| count_rows(&pending));
        let had = all.len();
        all.extend_from_slice(rows);
        let done = self.write_each(&all, reason, &mut flush);
        let rest = &all[done..];
        let stored = if rest.is_empty() {
            match std::fs::remove_file(&claimed) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(anyhow::Error::new(e).context(format!("removing {}", claimed.display())))
                }
                _ => Ok(()),
            }
        } else if done == 0 && rows.is_empty() {
            Ok(())
        } else {
            pending_bytes(rest).and_then(|bytes| super::write_replace(&claimed, &bytes))
        };
        match stored {
            Ok(()) => {
                flush.waiting = rest.len() + beside.unwrap_or(0);
                // Back under its own name, where the user looks. Should that fail the rows are still safe: the next
                // write takes them from the claimed name first.
                if !rest.is_empty()
                    && beside.is_none()
                    && let Err(e) = std::fs::rename(&claimed, &pending)
                {
                    log::warn!("{} could not be renamed back to {}: {e}", claimed.display(), pending.display());
                }
            }
            Err(e) => {
                // The claimed file keeps the rows it had: the new ones that did not go in wait in the spill file, and
                // the waiting ones written just now are written once more next time.
                let again = done.min(had);
                log::error!(
                    "{} could not be updated; {again} of its waiting rows were written and will be written once more: \
                     {e:#}",
                    claimed.display()
                );
                self.spill(&all[done.max(had)..], &mut flush);
                flush.waiting = had + beside.unwrap_or(0);
                flush.error.get_or_insert(e);
            }
        }
        flush.waiting += self.spilled();
        if let Some(e) = spill_held {
            log::warn!("{SPILL_FILE} waits for a later write: {e:#}");
            flush.error.get_or_insert(e);
        }
        flush
    }

    /// Writes `rows` in order until one fails for a reason that can clear; returns how many were dealt with (written
    /// or set aside), so `rows[n..]` wait. A row `calls.unsaved.csv` does not take either waits too, rather than
    /// being lost.
    fn write_each(&self, rows: &[CallRecord], reason: &dyn Fn(&anyhow::Error) -> String, flush: &mut Flush) -> usize {
        for (i, rec) in rows.iter().enumerate() {
            let e = match self.append(rec) {
                Ok(()) => {
                    flush.written += 1;
                    continue;
                }
                Err(e) => e,
            };
            if can_clear(&e) {
                flush.error = Some(e);
                return i;
            }
            if let Err(w) = self.set_aside(rec, &reason(&e)) {
                log::warn!("a call row calls.csv refused ({e:#}) could not be set aside either: {w:#}");
                flush.error = Some(e);
                return i;
            }
            flush.set_aside.push(e);
        }
        rows.len()
    }

    /// Appends `rows` to `calls.pending.csv`. Rows it does not take wait in the spill file ([`Self::spill`]).
    fn queue(&self, rows: &[CallRecord], flush: &mut Flush) {
        let pending = self.pending_path();
        match append_waiting(&pending, rows) {
            Ok(()) => flush.waiting = count_rows(&pending),
            Err(e) => {
                self.spill(rows, flush);
                flush.waiting = self.spilled();
                flush.error.get_or_insert(e);
            }
        }
    }

    /// Appends `rows`, which are in no file yet, to `calls.pending.more.csv`. Rows it does not take either stay with
    /// the caller ([`Flush::kept`]).
    fn spill(&self, rows: &[CallRecord], flush: &mut Flush) {
        if rows.is_empty() {
            return;
        }
        if let Err(e) = append_waiting(&self.spill_path(), rows) {
            log::error!("{SPILL_FILE} could not take {} call row(s) either: {e:#}", rows.len());
            flush.kept = rows.to_vec();
        }
    }

    /// Adds the rows of `calls.pending.more.csv` after those of the claimed file; the caller holds `calls.pending.csv`'s
    /// lock and has claimed it. The spill file is renamed first, under its own lock: one another program holds open
    /// is left for a later write ([`super::FileBusy`]), since its rows could not be taken out of it. A taken spill an
    /// earlier write left (a crash, a power cut) is added first.
    fn take_in_spill(&self, claimed: &Path) -> Result<()> {
        let (spill, taken) = (self.spill_path(), self.spill_taken_path());
        if !spill.exists() && !taken.exists() {
            return Ok(());
        }
        let _lock = FileLock::acquire(&spill, DEFAULT_SUFFIX, LOCK_WAIT)?;
        loop {
            if !taken.exists() {
                if !spill.exists() {
                    return Ok(());
                }
                unless_held(&spill, "renaming", || std::fs::rename(&spill, &taken))?;
            }
            let mut rows = read_pending(claimed)?;
            rows.extend(read_pending(&taken)?);
            super::write_replace(claimed, &pending_bytes(&rows)?)?;
            std::fs::remove_file(&taken).with_context(|| format!("removing {}", taken.display()))?;
        }
    }

    /// Appends `rec` and `reason` to `calls.unsaved.csv`: UTF-8 with a byte-order mark, so Excel shows it right, and
    /// `calls.csv`'s columns plus `reason` as its header when new.
    fn set_aside(&self, rec: &CallRecord, reason: &str) -> Result<()> {
        let path = self.unsaved_path();
        let _lock = FileLock::acquire(&path, DEFAULT_SUFFIX, LOCK_WAIT)?;
        let mut file = open_append(&path)?;
        let is_new = file.metadata()?.len() == 0;
        let (mut header, mut values) = header_and_values(rec)?;
        header.push_field("reason");
        values.push_field(reason);
        let mut out = if is_new { UTF8_BOM.as_bytes().to_vec() } else { Vec::new() };
        {
            let mut writer = csv::Writer::from_writer(&mut out);
            if is_new {
                writer.write_record(&header)?;
            }
            writer.write_record(&values)?;
            writer.flush()?;
        }
        if !ends_with_newline(&mut file)? {
            file.write_all(b"\n")?;
        }
        file.write_all(&out).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }
}

/// Appends `rows` to a file of waiting rows (`calls.pending.csv`, `calls.pending.more.csv`) under its lock, its header
/// first when new: `calls.csv`'s columns, UTF-8.
fn append_waiting(path: &Path, rows: &[CallRecord]) -> Result<()> {
    let _lock = FileLock::acquire(path, DEFAULT_SUFFIX, LOCK_WAIT)?;
    let mut file = open_append(path)?;
    let is_new = file.metadata()?.len() == 0;
    if !ends_with_newline(&mut file)? {
        file.write_all(b"\n")?;
    }
    let mut writer = csv::WriterBuilder::new().has_headers(is_new).from_writer(file);
    for rec in rows {
        writer.serialize(rec).context("writing a waiting call row")?;
    }
    writer.flush().with_context(|| format!("writing {}", path.display()))
}

/// The rows of a file of waiting rows (none when it is missing). A row that cannot be read (a hand edit) is logged and
/// left out.
fn read_pending(path: &Path) -> Result<Vec<CallRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let (text, dialect) = read_text(path)?;
    let mut reader = rows_reader(&text, dialect);
    let mut rows = Vec::new();
    for row in reader.deserialize::<CallRecord>() {
        match row {
            Ok(rec) => rows.push(rec.normalized()),
            Err(e) => log::error!("{}: a row that cannot be read is dropped: {e}", path.display()),
        }
    }
    Ok(rows)
}

/// How many rows of `path` [`read_pending`] reads (none when it cannot be read).
fn count_rows(path: &Path) -> usize {
    read_pending(path).map_or(0, |rows| rows.len())
}

/// Takes the waiting rows for one write by renaming `pending` to `claimed`; the caller holds `pending`'s lock. A claim
/// an earlier write left (it stopped before putting the rest back: a crash, a power cut) goes back under the pending
/// name first, so it is claimed the same way. A file another program holds open cannot be renamed: that is
/// [`super::FileBusy`] once it lasts a moment, and nothing may be written meanwhile.
fn claim(pending: &Path, claimed: &Path) -> Result<()> {
    let rename = |from: &Path, to: &Path| unless_held(from, "renaming", || std::fs::rename(from, to));
    if claimed.exists() && !pending.exists() {
        rename(claimed, pending)?;
    }
    if pending.exists() && !claimed.exists() {
        rename(pending, claimed)?;
    }
    Ok(())
}

/// `rows` as the content of `calls.pending.csv`: header and rows, UTF-8.
fn pending_bytes(rows: &[CallRecord]) -> Result<Vec<u8>> {
    let mut writer = csv::Writer::from_writer(Vec::new());
    for rec in rows {
        writer.serialize(rec).context("writing a waiting call row")?;
    }
    writer.into_inner().map_err(|e| anyhow::anyhow!("{e}"))
}

/// `rec` as the csv writer writes it: the header (the field names) and the values.
fn header_and_values(rec: &CallRecord) -> Result<(csv::StringRecord, csv::StringRecord)> {
    let mut own = csv::Writer::from_writer(Vec::new());
    own.serialize(rec).context("writing call record")?;
    let own = own.into_inner().map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut parsed = csv::Reader::from_reader(own.as_slice());
    let names = parsed.headers()?.clone();
    let values = parsed.records().next().transpose()?.unwrap_or_default();
    Ok((names, values))
}

/// `rec` as one CSV line without its line break, its fields in the order of `header` (unknown columns empty),
/// separated by `delimiter`.
fn record_in_order(rec: &CallRecord, header: &csv::StringRecord, delimiter: u8) -> Result<Vec<u8>> {
    let (names, values) = header_and_values(rec)?;
    let field = |name: &str| names.iter().position(|n| n == name).and_then(|i| values.get(i)).unwrap_or("");
    let mut line =
        csv::WriterBuilder::new().delimiter(delimiter).terminator(csv::Terminator::Any(b'\n')).from_writer(Vec::new());
    line.write_record(header.iter().map(|h| field(header_name(h))))?;
    let mut line = line.into_inner().map_err(|e| anyhow::anyhow!("{e}"))?;
    line.pop();
    Ok(line)
}

/// Adds missing schema columns to the end of an existing file. The caller holds the file lock.
///
/// The other bytes stay as they are: every record gets one separator per missing column before its line break (the
/// header gets `,archive,channel`, or whichever are missing, with the file's own separator), so quoting, line endings
/// and hand edits are untouched. The file is replaced through a temp file and a rename, in its own encoding. Returns
/// whether the file was rewritten. A header without a needed column ([`REQUIRED_COLUMNS`]) is [`HeaderBroken`] and
/// left alone.
fn add_missing_columns(path: &Path, wanted: &[&str]) -> Result<bool> {
    let (bytes, dialect) = read_text(path)?;
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(dialect.delimiter)
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes.as_slice());
    let mut starts: Vec<usize> = Vec::new();
    let mut record = csv::StringRecord::new();
    let mut missing: Vec<&str> = Vec::new();
    while reader.read_record(&mut record).context("reading calls.csv")? {
        if starts.is_empty() {
            let has = |name: &str| record.iter().any(|field| header_name(field) == name);
            let lacks: Vec<String> = REQUIRED_COLUMNS.iter().filter(|c| !has(c)).map(|c| c.to_string()).collect();
            if !lacks.is_empty() {
                return Err(HeaderBroken { path: path.to_path_buf(), missing: lacks }.into());
            }
            missing = wanted.iter().copied().filter(|name| !has(name)).collect();
            if missing.is_empty() {
                return Ok(false);
            }
        }
        starts.push(record.position().map_or(0, |p| usize::try_from(p.byte()).unwrap_or(0)));
    }
    if starts.is_empty() {
        return Ok(false);
    }
    let mut out = Vec::with_capacity(bytes.len() + starts.len() * missing.len() + 24);
    out.extend_from_slice(&bytes[..starts[0]]);
    for (i, &start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(bytes.len());
        let chunk = &bytes[start..end];
        let body_len = chunk.iter().rposition(|b| !matches!(b, b'\r' | b'\n')).map_or(0, |p| p + 1);
        out.extend_from_slice(&chunk[..body_len]);
        for name in &missing {
            out.push(dialect.delimiter);
            if i == 0 {
                out.extend_from_slice(name.as_bytes());
            }
        }
        out.extend_from_slice(&chunk[body_len..]);
    }
    super::archive::write_atomic(path, &encoding::encode_bytes(&out, dialect.encoding)?)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(time: &str, number: &str, outcome: &str) -> CallRecord {
        CallRecord {
            time: time.into(),
            number: number.into(),
            name: "Ali, \"Usta\"".into(),
            direction: Direction::Incoming,
            duration_sec: Some(42),
            reached: None,
            outcome: outcome.into(),
            note: "line1\nline2".into(),
            next_call: String::new(),
            archive: String::new(),
            channel: String::new(),
        }
    }

    #[test]
    fn append_and_recent_for() {
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        assert!(log.recent_for("+905321234567", "90", 5).unwrap().is_empty());
        log.append(&rec("2026-11-01 10:00", "+905321234567", "a")).unwrap();
        log.append(&rec("2026-11-02 10:00", "+905559998877", "other")).unwrap();
        log.append(&rec("2026-11-03 10:00", "+905321234567", "b")).unwrap();
        log.append(&rec("2026-11-04 10:00", "+905321234567", "c")).unwrap();

        let text = std::fs::read_to_string(dir.path().join("calls.csv")).unwrap();
        assert!(
            text.starts_with(
                "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\n"
            )
        );
        assert_eq!(text.matches("time,number").count(), 1);

        let got = log.recent_for("0532 123 45 67", "90", 2).unwrap();
        assert_eq!(got.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>(), ["c", "b"]);
        assert_eq!(got[0].name, "Ali, \"Usta\"");
        assert_eq!(got[0].note, "line1\nline2");
        assert_eq!(got[0].reached, None);
        assert_eq!(got[0].duration_sec, Some(42));
    }

    #[test]
    fn replace_changes_or_removes_one_record_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        let head = "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive\r\n\
                    2026-11-01 10:00,+905321234567,\"Ali, Usta\",incoming,42,true,a,\"line1\nline2\",,\r\n";
        let twin = "2026-11-02 10:00,+905559998877,Veli,outgoing,,true,b,,2026-12-01,\r\n";
        std::fs::write(&path, format!("{head}{twin}{twin}2026-11-03 10:00,+905559998877,Veli,outgoing,,false,c,,,"))
            .unwrap();
        let log = CallLog::open(dir.path());
        let all = log.records_since("").unwrap();
        let (b, c) = (all[1].clone(), all[3].clone());

        // The last of two equal records changes; every other byte stays.
        let fixed = CallRecord { outcome: "Sonra ara".into(), note: "yanlış, \"düzeltildi\"".into(), ..b.clone() };
        assert!(log.replace(&b, Some(&fixed)).unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let changed = "2026-11-02 10:00,+905559998877,Veli,outgoing,,true,Sonra ara,\"yanlış, \"\"düzeltildi\"\"\",2026-12-01,\r\n";
        assert_eq!(text, format!("{head}{twin}{changed}2026-11-03 10:00,+905559998877,Veli,outgoing,,false,c,,,"));

        // The last line (no line break) goes without leaving a blank line; a record not in the file is not found.
        assert!(log.replace(&c, None).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{head}{twin}{}", changed.trim_end()));
        assert!(!log.replace(&c, None).unwrap());
        assert!(log.replace(&fixed, None).unwrap());
        assert_eq!(log.records_since("").unwrap().len(), 2);
        assert!(!dir.path().join("calls.csv.tmp").exists());

        // A file Muhatap wrote itself (LF): a middle record changes in place.
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        for (t, o) in [("2026-11-01 10:00", "a"), ("2026-11-02 10:00", "b"), ("2026-11-03 10:00", "c")] {
            log.append(&rec(t, "+905321234567", o)).unwrap();
        }
        let before = std::fs::read_to_string(dir.path().join("calls.csv")).unwrap();
        let b = log.records_since("2026-11-02 00:00").unwrap()[0].clone();
        assert!(log.replace(&b, Some(&CallRecord { outcome: "B".into(), ..b.clone() })).unwrap());
        let after = std::fs::read_to_string(dir.path().join("calls.csv")).unwrap();
        assert_eq!(after, before.replacen(",b,", ",B,", 1));
    }

    #[test]
    fn old_file_gets_the_archive_and_channel_columns_once_and_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        let old = "time,number,name,direction,duration_sec,reached,outcome,note,next_call\r\n\
                   2026-11-01 10:00,+905321234567,\"Ali, Usta\",incoming,42,true,a,\"line1\nline2\",\r\n\
                   2026-11-02 10:00,+905559998877,Veli,outgoing,,,b,,2026-12-01";
        std::fs::write(&path, old).unwrap();
        let log = CallLog::open(dir.path());
        // Old rows read back with an empty archive and channel.
        let got = log.recent_for("+905321234567", "90", 5).unwrap();
        assert_eq!((got[0].archive.as_str(), got[0].channel.as_str()), ("", ""));

        let mut new = rec("2026-11-03 10:00", "+905321234567", "c");
        new.archive = "calls/2026-11/2026-11-03_100000_905321234567".into();
        log.append(&new).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let expected_head = "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\r\n\
                   2026-11-01 10:00,+905321234567,\"Ali, Usta\",incoming,42,true,a,\"line1\nline2\",,,\r\n\
                   2026-11-02 10:00,+905559998877,Veli,outgoing,,,b,,2026-12-01,,\n";
        assert!(text.starts_with(expected_head), "{text:?}");
        assert!(text.ends_with(",calls/2026-11/2026-11-03_100000_905321234567,\n"), "{text:?}");
        assert!(!dir.path().join("calls.csv.tmp").exists());
        assert_eq!((text.matches(",archive").count(), text.matches(",channel").count()), (1, 1));

        // A second append does not migrate again, and everything reads back.
        let mut wa = rec("2026-11-04 10:00", "+905321234567", "d");
        wa.channel = "whatsapp".into();
        log.append(&wa).unwrap();
        let all = log.records_since("2026-11-01 00:00").unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[2].archive, "calls/2026-11/2026-11-03_100000_905321234567");
        assert_eq!(all[1].next_call, "2026-12-01");
        assert_eq!(all[3].channel, "whatsapp");
        assert_eq!(log.records_since("2026-11-03 00:00").unwrap().len(), 2);
    }

    #[test]
    fn a_file_with_only_the_archive_column_gains_channel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        std::fs::write(
            &path,
            "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive\n\
             2026-11-01 10:00,+905321234567,Ali,incoming,42,true,a,,,calls/x\n",
        )
        .unwrap();
        let log = CallLog::open(dir.path());
        // Correcting an old record without a channel leaves the file's columns alone.
        let old = log.records_since("").unwrap().remove(0);
        assert!(log.replace(&old, Some(&CallRecord { outcome: "b".into(), ..old.clone() })).unwrap());
        assert!(!std::fs::read_to_string(&path).unwrap().contains("channel"));
        log.append(&CallRecord { channel: "in-person".into(), ..rec("2026-11-02 10:00", "+905321234567", "c") })
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with(
                "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\n"
            )
        );
        assert!(text.contains("calls/x,\n"), "{text:?}");
        let all = log.records_since("").unwrap();
        assert_eq!(
            (all[0].outcome.as_str(), all[0].archive.as_str(), all[1].channel.as_str()),
            ("b", "calls/x", "in-person")
        );
    }

    #[test]
    fn append_follows_a_reordered_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        let header = "\u{feff}number,time,name,direction,duration_sec,reached,outcome,note,next_call,channel,archive\n";
        std::fs::write(&path, header).unwrap();
        let log = CallLog::open(dir.path());
        log.append(&CallRecord { channel: "whatsapp".into(), ..rec("2026-11-02 10:00", "+905321234567", "c") })
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let line = "+905321234567,2026-11-02 10:00,\"Ali, \"\"Usta\"\"\",incoming,42,,c,\"line1\nline2\",,whatsapp,\n";
        assert_eq!(text, format!("{header}{line}"));
    }

    /// core-store.4: calls.csv saved by Turkish Excel (`;`, Windows-1254, CRLF) reads back whole, gains its missing
    /// columns with `;`, and new or corrected rows follow its separator and encoding.
    #[test]
    fn a_file_saved_by_turkish_excel_keeps_working() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        // "Ayşe Örnek" in Windows-1254.
        let excel: &[u8] = b"time;number;name;direction;duration_sec;reached;outcome;note;next_call\r\n\
            2026-11-01 10:00;+905550000001;Ay\xFEe \xD6rnek;incoming;42;true;a;;\r\n\
            2026-11-02 10:00;+905550000001;Ay\xFEe \xD6rnek;outgoing;0;false;b;;\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = CallLog::open(dir.path());
        let all = log.records_since("").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Ayşe Örnek");
        assert_eq!(log.recent_for("0555 000 00 01", "90", 5).unwrap().len(), 2);

        let mut new = rec("2026-11-03 10:00", "+905550000001", "c");
        new.name = "Ayşe Örnek".into();
        new.note = "görüştük".into();
        log.append(&new).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(
                b"time;number;name;direction;duration_sec;reached;outcome;note;next_call;archive;channel\r\n"
            ),
            "{bytes:?}"
        );
        let has = |all: &[u8], part: &[u8]| all.windows(part.len()).any(|w| w == part);
        assert!(has(&bytes, b"\xFEe \xD6rnek;inc"), "rows stay Windows-1254");
        assert!(
            bytes
                .ends_with(b"2026-11-03 10:00;+905550000001;Ay\xFEe \xD6rnek;incoming;42;;c;g\xF6r\xFC\xFEt\xFCk;;;\n")
        );
        let all = log.records_since("").unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!((all[2].note.as_str(), all[2].name.as_str()), ("görüştük", "Ayşe Örnek"));

        // A correction keeps the dialect too.
        let fixed = CallRecord { outcome: "sonra ara".into(), ..all[1].clone() };
        assert!(log.replace(&all[1], Some(&fixed)).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        assert!(has(&bytes, b"2026-11-02 10:00;+905550000001;Ay\xFEe \xD6rnek;outgoing;0;false;sonra ara;;;;\r\n"));
        assert_eq!(log.records_since("").unwrap()[1].outcome, "sonra ara");
    }

    /// core-store.4, core note 6: a header that lacks a column every row needs (renamed by hand, `next_call` glued
    /// to the columns after it with another separator, or simply missing) gets nothing appended, so the user can be
    /// told; the file stays as it was.
    #[test]
    fn a_header_without_a_needed_column_is_left_alone() {
        let glued = "time;number;name;direction;duration_sec;reached;outcome;note;next_call,archive,channel\r\n\
                     2026-11-01 10:00;+905550000001;Ali;incoming;42;true;a;;,,\r\n";
        for (text, lacks) in [
            ("zaman,numara,ad\n2026-11-01 10:00,+905550000001,Ayşe Örnek\n", "time, number, name, direction"),
            (glued, "next_call"),
            ("time,number,direction,duration_sec,reached,outcome,note,next_call\n", "name"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("calls.csv");
            std::fs::write(&path, text).unwrap();
            let log = CallLog::open(dir.path());
            let e = log.append(&rec("2026-11-03 10:00", "+905550000001", "c")).unwrap_err();
            let broken = HeaderBroken::find(&e).unwrap_or_else(|| panic!("{e:#}"));
            assert!(broken.missing.join(", ").starts_with(lacks), "{:?}", broken.missing);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }

    /// core note 5: in a Turkish ANSI calls.csv a character of a field Muhatap filled (a phone-book name with an
    /// emoji) is written as `?` instead of refusing the row; one in the note the user typed still refuses it, so the
    /// card can tell the user to remove it.
    #[test]
    fn a_turkish_ansi_file_takes_a_name_it_cannot_hold() {
        use super::encoding::fit;
        assert_eq!(fit("Ahmet 🔧 Usta", TextEncoding::Windows1254).as_deref(), Some("Ahmet ? Usta"));
        assert_eq!(fit("Ayşe Örnek €", TextEncoding::Windows1254), None);
        assert_eq!(fit("Ahmet 🔧 Usta", TextEncoding::Utf8), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        let excel: &[u8] =
            b"time;number;name;direction;duration_sec;reached;outcome;note;next_call;archive;channel\r\n\
            2026-11-01 10:00;+905550000001;Ay\xFEe \xD6rnek;incoming;42;true;a;;;;\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = CallLog::open(dir.path());
        let named = CallRecord {
            name: "Ahmet 🔧 Usta".into(),
            note: "görüştük".into(),
            ..rec("2026-11-02 10:00", "+905550000002", "")
        };
        log.append(&named).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let row: &[u8] = b"2026-11-02 10:00;+905550000002;Ahmet ? Usta;incoming;42;;;g\xF6r\xFC\xFEt\xFCk;;;\n";
        assert!(bytes.ends_with(row), "{bytes:?}");
        let typed = CallRecord { note: "tamam 👍".into(), ..rec("2026-11-03 10:00", "+905550000002", "") };
        let e = log.append(&typed).unwrap_err();
        assert!(format!("{e:#}").contains("Windows-1254"), "{e:#}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "nothing of the refused row is written");
        let all = log.records_since("").unwrap();
        assert_eq!((all.len(), all[1].name.as_str()), (2, "Ahmet ? Usta"));
    }

    /// core note 7: calls.csv as Turkish Excel saves it once opened: times as `1.11.2026 10:00` (or with seconds),
    /// dates as `1.12.2026`, `reached` as DOĞRU/YANLIŞ, the number column as a number. The rows read back in
    /// Muhatap's form, so the follow-ups keep them and a correction finds them. A number that lost only its `+`
    /// still matches; one Excel showed as `9,05555E+11` lost its digits and cannot be recovered.
    #[test]
    fn rows_turkish_excel_rewrote_read_back_in_muhataps_form() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        // "Ayşe Örnek", DOĞRU and YANLIŞ in Windows-1254.
        let excel: &[u8] =
            b"time;number;name;direction;duration_sec;reached;outcome;note;next_call;archive;channel\r\n\
            1.11.2026 10:00;905550000001;Ay\xFEe \xD6rnek;incoming;42;DO\xD0RU;a;;1.12.2026;;\r\n\
            02.11.2026 09:05:00;905550000001;Ay\xFEe \xD6rnek;outgoing;0;YANLI\xDE;b;;;;\r\n\
            3.11.2026 10:00;9,05555E+11;Ay\xFEe \xD6rnek;outgoing;0;YANLI\xDE;c;;;;\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = CallLog::open(dir.path());
        let all = log.records_since("2026-11-01 00:00").unwrap();
        let times: Vec<&str> = all.iter().map(|r| r.time.as_str()).collect();
        assert_eq!(times, ["2026-11-01 10:00", "2026-11-02 09:05", "2026-11-03 10:00"]);
        assert_eq!((all[0].number.as_str(), all[0].next_call.as_str()), ("+905550000001", "2026-12-01"));
        assert_eq!((all[0].reached, all[1].reached), (Some(true), Some(false)));
        assert_eq!(all[2].number, "9,05555E+11", "not recovered");
        assert_eq!(log.records_since("2026-11-02 00:00").unwrap().len(), 2);
        let mine = log.recent_for("0555 000 00 01", "90", 5).unwrap();
        assert_eq!(mine.iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>(), ["b", "a"]);

        // A correction finds the rewritten row and writes it back in Muhatap's form, in the file's dialect.
        let fixed = CallRecord { outcome: "sonra ara".into(), ..all[1].clone() };
        assert!(log.replace(&all[1], Some(&fixed)).unwrap());
        let bytes = std::fs::read(&path).unwrap();
        let row: &[u8] = b"2026-11-02 09:05;+905550000001;Ay\xFEe \xD6rnek;outgoing;0;false;sonra ara;;;;\r\n";
        assert!(bytes.windows(row.len()).any(|w| w == row), "{bytes:?}");
        assert_eq!(log.records_since("").unwrap()[1], fixed);
    }

    /// core notes 1 and 2: a row calls.csv can never take as it is goes to calls.unsaved.csv with its reason, and the
    /// rows after it go in; nothing waits.
    #[test]
    fn a_row_calls_csv_can_never_take_is_set_aside_and_the_rest_go_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calls.csv");
        let excel: &[u8] =
            b"time;number;name;direction;duration_sec;reached;outcome;note;next_call;archive;channel\r\n\
            2026-11-01 10:00;+905550000001;Ay\xFEe \xD6rnek;incoming;42;true;a;;;;\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = CallLog::open(dir.path());
        let typed = CallRecord { note: "tamam 👍".into(), ..rec("2026-11-02 10:00", "+905550000002", "b") };
        let plain = CallRecord { note: String::new(), ..rec("2026-11-02 11:00", "+905550000003", "c") };
        let reason =
            |e: &anyhow::Error| if can_clear(e) { "busy".to_string() } else { "bir karakter sığmıyor".into() };
        let flush = log.write_rows(&[typed.clone(), plain], &reason);
        assert_eq!((flush.written, flush.set_aside.len(), flush.waiting, flush.kept.len()), (1, 1, 0, 0));
        assert!(flush.error.is_none());
        assert!(!log.pending_path().exists());
        assert_eq!(log.records_since("").unwrap().iter().map(|r| r.outcome.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        log.write_rows(std::slice::from_ref(&typed), &reason);
        let unsaved = std::fs::read_to_string(log.unsaved_path()).unwrap();
        let header =
            "\u{feff}time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel,reason";
        assert!(unsaved.starts_with(&format!("{header}\n")), "{unsaved}");
        assert_eq!(unsaved.matches("tamam 👍").count(), 2, "{unsaved}");
        assert!(unsaved.trim_end().ends_with(",bir karakter sığmıyor"), "{unsaved}");
        assert_eq!(unsaved.matches("time,number").count(), 1);
    }

    /// core notes 1 and 2: rows calls.csv cannot take yet wait in calls.pending.csv, in their order, until it is
    /// free; then they go in and the pending file goes.
    #[cfg(windows)]
    #[test]
    fn rows_wait_in_the_pending_file_until_calls_csv_is_free() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let reason = |_: &anyhow::Error| "never".to_string();
        let held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(log.path()).unwrap();
        let flush = log.write_rows(&[rec("2026-11-02 10:00", "+905550000001", "b")], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (0, 1, 0));
        assert!(flush.error.as_ref().is_some_and(can_clear));
        let flush = log.write_rows(&[rec("2026-11-03 10:00", "+905550000001", "c")], &reason);
        assert_eq!((flush.written, flush.waiting), (0, 2));
        assert!(!log.unsaved_path().exists(), "a busy file is no reason to set a row aside");
        drop(held);
        let flush = log.write_rows(&[], &reason);
        assert_eq!((flush.written, flush.waiting, flush.set_aside.len()), (2, 0, 0));
        assert!(!log.pending_path().exists());
        let outcomes: Vec<String> = log.records_since("").unwrap().into_iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, ["a", "b", "c"]);
    }

    /// core-store.7: calls.csv held open by Excel makes the append a plain FileBusy, and nothing is half written.
    #[cfg(windows)]
    #[test]
    fn appending_while_excel_holds_the_file_is_file_busy() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let before = std::fs::read(log.path()).unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(log.path()).unwrap();
        let e = log.append(&rec("2026-11-02 10:00", "+905550000001", "b")).unwrap_err();
        assert!(super::super::FileBusy::find(&e).is_some(), "{e:#}");
        drop(held);
        assert_eq!(std::fs::read(log.path()).unwrap(), before);
        log.append(&rec("2026-11-02 10:00", "+905550000001", "b")).unwrap();
        assert_eq!(log.records_since("").unwrap().len(), 2);
    }

    /// core check 1: the card keeps its record with the name it had, but a Turkish ANSI calls.csv got `?` for the
    /// emoji. A second save (or the archive link that comes later) still finds that row and rewrites it, so the call
    /// keeps one row.
    #[test]
    fn a_row_written_with_question_marks_is_still_found_by_the_card() {
        let dir = tempfile::tempdir().unwrap();
        let excel: &[u8] =
            b"time;number;name;direction;duration_sec;reached;outcome;note;next_call;archive;channel\r\n\
            2026-11-01 10:00;+905550000001;Ay\xFEe \xD6rnek;incoming;42;true;a;;;;\r\n";
        std::fs::write(dir.path().join("calls.csv"), excel).unwrap();
        let log = CallLog::open(dir.path());
        let first = CallRecord { name: "Ahmet 🔧 Usta".into(), ..rec("2026-11-02 10:00", "+905550000002", "b") };
        log.append(&first).unwrap();
        let second = CallRecord { outcome: "sonra ara".into(), ..first.clone() };
        assert!(log.replace(&first, Some(&second)).unwrap());
        let all = log.records_since("").unwrap();
        let rows: Vec<(&str, &str)> = all.iter().map(|r| (r.name.as_str(), r.outcome.as_str())).collect();
        assert_eq!(rows, [("Ayşe Örnek", "a"), ("Ahmet ? Usta", "sonra ara")]);
        assert!(log.replace(&second, None).unwrap());
        assert_eq!(log.records_since("").unwrap().len(), 1);
    }

    /// core check 2: while another program holds calls.pending.csv open (Excel showing what waits), its rows could not
    /// be taken out of it once written, so none is written and every try would otherwise add them again. calls.csv
    /// gets each row once, after the file is closed. Round 4 R1: a new row is in no file yet, so it goes straight to
    /// calls.csv meanwhile (not only into memory), and the error names the file held open.
    #[cfg(windows)]
    #[test]
    fn rows_of_a_pending_file_held_open_are_written_once() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let reason = |_: &anyhow::Error| "never".to_string();
        let calls_held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(log.path()).unwrap();
        assert_eq!(log.write_rows(&[rec("2026-11-02 10:00", "+905550000001", "b")], &reason).waiting, 1);
        drop(calls_held);

        let held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(log.pending_path()).unwrap();
        let outcomes = || log.records_since("").unwrap().into_iter().map(|r| r.outcome).collect::<Vec<_>>();
        for _ in 0..2 {
            let flush = log.write_rows(&[], &reason);
            assert_eq!((flush.written, flush.waiting, flush.kept.len()), (0, 1, 0));
            assert!(flush.error.as_ref().is_some_and(|e| super::super::FileBusy::find(e).is_some()));
            assert_eq!(outcomes(), ["a"]);
        }
        let new = rec("2026-11-03 10:00", "+905550000001", "c");
        let flush = log.write_rows(std::slice::from_ref(&new), &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (1, 1, 0), "the new row is in calls.csv");
        assert_eq!(outcomes(), ["a", "c"]);
        assert_eq!(busy_name(&flush).as_deref(), Some("calls.pending.csv"));
        assert!(!log.spill_path().exists());
        drop(held);

        let flush = log.write_rows(&[], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (1, 0, 0));
        assert!(flush.error.is_none());
        assert_eq!(outcomes(), ["a", "c", "b"]);
        assert_eq!(files_in(dir.path()), ["calls.csv"]);
    }

    /// The name of the file held open that made `flush`'s rows wait.
    fn busy_name(flush: &Flush) -> Option<String> {
        flush.error.as_ref().and_then(|e| super::super::FileBusy::find(e)).map(super::super::FileBusy::name)
    }

    /// The names of the files in `dir`.
    fn files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect()
    }

    /// Round 4 R1: while calls.pending.csv and calls.csv are both held open, a new row waits in calls.pending.more.csv
    /// (calls.csv's columns, UTF-8) instead of only in memory, where a quit or a crash would lose it. Once
    /// calls.pending.csv is closed the next claim takes the row in after the waiting one, and calls.csv, once closed
    /// too, gets each row once.
    #[cfg(windows)]
    #[test]
    fn a_new_row_neither_file_takes_waits_in_the_spill_file() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let reason = |_: &anyhow::Error| "never".to_string();
        let hold = |path: &Path| OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(path).unwrap();
        let calls_held = hold(log.path());
        assert_eq!(log.write_rows(&[rec("2026-11-02 10:00", "+905550000001", "b")], &reason).waiting, 1);
        let pending_held = hold(&log.pending_path());

        let new = rec("2026-11-03 10:00", "+905550000001", "c");
        let flush = log.write_rows(std::slice::from_ref(&new), &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (0, 2, 0), "on disk, not only in memory");
        assert_eq!(busy_name(&flush).as_deref(), Some("calls.pending.csv"));
        let spill = std::fs::read_to_string(log.spill_path()).unwrap();
        let header = "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\n";
        assert!(spill.starts_with(header), "{spill}");
        assert_eq!(read_pending(&log.spill_path()).unwrap(), [new]);
        // Another try meanwhile adds nothing anywhere.
        assert_eq!(log.write_rows(&[], &reason).waiting, 2);
        assert_eq!(std::fs::read_to_string(log.spill_path()).unwrap(), spill);

        // calls.pending.csv closed, calls.csv still open: the claim takes the spilled row in after the waiting one,
        // and the error names calls.csv now.
        drop(pending_held);
        let flush = log.write_rows(&[], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (0, 2, 0));
        assert_eq!(busy_name(&flush).as_deref(), Some("calls.csv"));
        let waiting: Vec<String> = read_pending(&log.pending_path()).unwrap().into_iter().map(|r| r.outcome).collect();
        assert_eq!(waiting, ["b", "c"]);
        assert!(!log.spill_path().exists() && !log.spill_taken_path().exists());

        drop(calls_held);
        let flush = log.write_rows(&[], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (2, 0, 0));
        assert!(flush.error.is_none());
        let outcomes: Vec<String> = log.records_since("").unwrap().into_iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, ["a", "b", "c"]);
        assert_eq!(files_in(dir.path()), ["calls.csv"]);
    }

    /// Round 4 R1: spilled rows are written at the next try even when nothing else waits, once each; a taken spill an
    /// interrupted write left goes first.
    #[test]
    fn spilled_rows_are_written_next_time() {
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let bytes = |outcome: &str| pending_bytes(&[rec("2026-11-02 10:00", "+905550000001", outcome)]).unwrap();
        std::fs::write(log.spill_taken_path(), bytes("b")).unwrap();
        std::fs::write(log.spill_path(), bytes("c")).unwrap();
        let reason = |_: &anyhow::Error| "never".to_string();
        let flush = log.write_rows(&[rec("2026-11-03 10:00", "+905550000001", "d")], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (3, 0, 0));
        assert!(flush.error.is_none());
        let outcomes: Vec<String> = log.records_since("").unwrap().into_iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, ["a", "b", "c", "d"]);
        assert_eq!(files_in(dir.path()), ["calls.csv"]);
    }

    /// core check 2: a claim an earlier write left (it stopped before putting the rest back) is written at the next
    /// try, once, and not while another program holds it open.
    #[cfg(windows)]
    #[test]
    fn a_claim_left_by_an_interrupted_write_is_written_next_time() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let log = CallLog::open(dir.path());
        log.append(&rec("2026-11-01 10:00", "+905550000001", "a")).unwrap();
        let left = [rec("2026-11-02 10:00", "+905550000001", "b"), rec("2026-11-03 10:00", "+905550000001", "c")];
        std::fs::write(log.claimed_path(), pending_bytes(&left).unwrap()).unwrap();
        let reason = |_: &anyhow::Error| "never".to_string();

        let held = OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(log.claimed_path()).unwrap();
        let flush = log.write_rows(&[], &reason);
        assert_eq!((flush.written, flush.waiting), (0, 2));
        assert!(flush.error.as_ref().is_some_and(can_clear));
        drop(held);

        let flush = log.write_rows(&[rec("2026-11-04 10:00", "+905550000001", "d")], &reason);
        assert_eq!((flush.written, flush.waiting, flush.kept.len()), (3, 0, 0));
        assert!(!log.claimed_path().exists() && !log.pending_path().exists());
        let outcomes: Vec<String> = log.records_since("").unwrap().into_iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, ["a", "b", "c", "d"]);
    }
}
