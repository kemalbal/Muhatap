//! `personal.csv` (`number,name,date`): numbers the user marked as personal. OWNER: store agent.
//!
//! Calls with these numbers are never transcribed, so a file that cannot be read is an error the caller must treat
//! as "every call may be personal" (fail closed), never as an empty list. The reader is tolerant of what a hand edit
//! in Excel produces: a byte-order mark, Windows-1254 text, `;` as delimiter, extra or missing columns, a `phone`
//! header instead of `number`, and blank rows. Adding or removing a number changes only that row: the user's header,
//! extra columns, separator, line endings and encoding stay.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use super::encoding;
use super::lock::FileLock;
use crate::phone::number;

const LOCK_WAIT: Duration = Duration::from_secs(5);
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// Header names (folded like the list's search) of the number, name and date columns.
const NUMBER_NAMES: &[&str] = &["number", "phone", "numara", "telefon"];
const NAME_NAMES: &[&str] = &["name", "ad", "isim"];
const DATE_NAMES: &[&str] = &["date", "tarih"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    number: String,
    name: String,
    date: String,
}

pub struct PersonalList {
    path: PathBuf,
    default_cc: String,
    rows: Vec<Row>,
    /// Modified time of the last successful read; `None` also when the file did not exist.
    mtime: Option<SystemTime>,
}

impl PersonalList {
    /// Reads `dir/personal.csv`; a missing file is an empty list. A file that exists but cannot be read or has no
    /// number column is an error.
    pub fn load(dir: &Path, default_cc: &str) -> Result<Self> {
        let path = dir.join("personal.csv");
        let mtime = disk_mtime(&path);
        let rows = read_rows(&path)?;
        Ok(Self { path, default_cc: default_cc.to_string(), rows, mtime })
    }

    /// Re-reads the file when its modified time changed; returns whether it did. A failed read keeps the numbers of
    /// the last good read but is still an error: the caller fails closed until the file reads again (the next call
    /// retries, as the stored time is left alone).
    pub fn refresh(&mut self) -> Result<bool> {
        let mtime = disk_mtime(&self.path);
        if mtime == self.mtime {
            return Ok(false);
        }
        self.rows = read_rows(&self.path)?;
        self.mtime = mtime;
        Ok(true)
    }

    pub fn contains(&self, number: &str) -> bool {
        let k = number::key(number, &self.default_cc);
        !k.is_empty() && self.rows.iter().any(|r| number::key(&r.number, &self.default_cc) == k)
    }

    /// Adds (no-op if present) under the file lock: one row at the end, see [`append_row`].
    pub fn add(&mut self, number: &str, name: &str) -> Result<()> {
        let Some(e164) = number::to_e164(number, &self.default_cc) else {
            bail!("not a phone number: {number:?}");
        };
        let _lock = FileLock::acquire(&self.path, super::lock::DEFAULT_SUFFIX, LOCK_WAIT)?;
        // Pick up changes made by another instance since we loaded. A file that cannot be read is not overwritten.
        self.rows = read_rows(&self.path)?;
        if self.contains(&e164) {
            return Ok(());
        }
        let row =
            Row { number: e164, name: name.to_string(), date: chrono::Local::now().format("%Y-%m-%d").to_string() };
        append_row(&self.path, &row)?;
        self.rows.push(row);
        self.mtime = disk_mtime(&self.path);
        Ok(())
    }

    /// Removes every row with `number` under the file lock; the other rows and columns stay byte for byte.
    pub fn remove(&mut self, number: &str) -> Result<()> {
        let k = number::key(number, &self.default_cc);
        if k.is_empty() {
            return Ok(());
        }
        let _lock = FileLock::acquire(&self.path, super::lock::DEFAULT_SUFFIX, LOCK_WAIT)?;
        self.rows = read_rows(&self.path)?;
        let cc = self.default_cc.clone();
        if !self.rows.iter().any(|r| number::key(&r.number, &cc) == k) {
            return Ok(());
        }
        remove_rows(&self.path, &cc, &k)?;
        self.rows.retain(|r| number::key(&r.number, &cc) != k);
        self.mtime = disk_mtime(&self.path);
        Ok(())
    }

    /// (number, name, date) rows for the settings screen.
    pub fn entries(&self) -> Vec<(String, String, String)> {
        self.rows.iter().map(|r| (r.number.clone(), r.name.clone(), r.date.clone())).collect()
    }
}

fn disk_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The column holding `names` (folded like the list's search), if any.
fn column<'a>(mut header: impl Iterator<Item = &'a str>, names: &[&str]) -> Option<usize> {
    header.position(|h| names.contains(&crate::leads::fold(h.trim()).as_str()))
}

/// The file's text as UTF-8 and the encoding to write it back in; empty for a missing file.
fn read_text(path: &Path) -> Result<(Vec<u8>, encoding::TextEncoding)> {
    match std::fs::read(path) {
        Ok(raw) => Ok(encoding::to_utf8(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), encoding::TextEncoding::Utf8)),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Adds `row` at the end of the file in the file's own column order, separator, line ending and encoding; every byte
/// already there stays, so a column the user keeps by hand (a note) survives. A missing or empty file starts with the
/// `number,name,date` header.
fn append_row(path: &Path, row: &Row) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let (text, enc) = read_text(path)?;
    let scan = super::contacts::scan(&text).with_context(|| format!("parsing {}", path.display()))?;
    let crlf = text.windows(2).any(|w| w == b"\r\n");
    let terminator: &[u8] = if crlf { b"\r\n" } else { b"\n" };
    let (mut out, header) = if scan.header.iter().all(String::is_empty) {
        // Nothing to keep: a new file, or one without a header. A byte-order mark stays where it was.
        let mut out = if text.starts_with(UTF8_BOM) { UTF8_BOM.to_vec() } else { Vec::new() };
        let header: Vec<String> = ["number", "name", "date"].map(String::from).to_vec();
        out.extend_from_slice(&record_bytes(&header, scan.delimiter)?);
        out.extend_from_slice(terminator);
        (out, header)
    } else {
        (text, scan.header)
    };
    let names = || header.iter().map(String::as_str);
    let Some(num) = column(names(), NUMBER_NAMES) else {
        bail!("{} has no \"number\" column", path.display());
    };
    let mut values = vec![String::new(); header.len()];
    values[num].clone_from(&row.number);
    for (names_of, value) in [(NAME_NAMES, &row.name), (DATE_NAMES, &row.date)] {
        if let Some(i) = column(names(), names_of) {
            values[i].clone_from(value);
        }
    }
    if !out.is_empty() && !out.ends_with(b"\n") && !out.ends_with(b"\r") {
        out.extend_from_slice(terminator);
    }
    out.extend_from_slice(&record_bytes(&values, scan.delimiter)?);
    out.extend_from_slice(terminator);
    super::write_replace(path, &encoding::encode_bytes(&out, enc)?)
}

/// Cuts every record whose number has key `k` out of the file; the other bytes stay as they are.
fn remove_rows(path: &Path, cc: &str, k: &str) -> Result<()> {
    let (text, enc) = read_text(path)?;
    let scan = super::contacts::scan(&text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(num) = column(scan.header.iter().map(String::as_str), NUMBER_NAMES) else {
        bail!("{} has no \"number\" column", path.display());
    };
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    for span in &scan.spans {
        let n = span.rec.get(num).unwrap_or("").trim();
        if !n.is_empty() && number::key(n, cc) == k {
            out.extend_from_slice(&text[at..span.start]);
            at = span.end;
        }
    }
    out.extend_from_slice(&text[at..]);
    super::write_replace(path, &encoding::encode_bytes(&out, enc)?)
}

/// One record as the csv writer would write it, without a line terminator.
fn record_bytes(fields: &[String], delimiter: u8) -> Result<Vec<u8>> {
    let mut writer = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .has_headers(false)
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(Vec::new());
    writer.write_record(fields)?;
    let mut out = writer.into_inner().map_err(|e| anyhow::anyhow!("serialising a record: {e}"))?;
    out.pop();
    Ok(out)
}

fn read_rows(path: &Path) -> Result<Vec<Row>> {
    let raw = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let (bytes, _) = encoding::to_utf8(raw);
    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes);
    let delimiter = super::contacts::detect_delimiter(body);
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).from_reader(body);
    let header = reader.headers().with_context(|| format!("parsing {}", path.display()))?.clone();
    let mut rows = Vec::new();
    if header.iter().all(|h| h.trim().is_empty()) {
        return Ok(rows);
    }
    let Some(num) = column(header.iter(), NUMBER_NAMES) else {
        bail!("{} has no \"number\" column", path.display());
    };
    let name = column(header.iter(), NAME_NAMES);
    let date = column(header.iter(), DATE_NAMES);
    let field = |rec: &csv::StringRecord, i: Option<usize>| i.and_then(|i| rec.get(i)).unwrap_or("").trim().to_string();
    for rec in reader.records() {
        let rec = rec.with_context(|| format!("parsing {}", path.display()))?;
        let number = field(&rec, Some(num));
        if number.is_empty() {
            // A blank row, or a line a sync tool or a hand edit left without a number: nothing to match.
            continue;
        }
        rows.push(Row { number, name: field(&rec, name), date: field(&rec, date) });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_contains_remove() {
        let dir = tempfile::tempdir().unwrap();
        let mut list = PersonalList::load(dir.path(), "90").unwrap();
        assert!(!list.contains("0555 000 00 01"));
        list.add("0555 000 00 01", "Anne").unwrap();
        list.add("+905550000001", "Anne again").unwrap();
        assert!(list.contains("5550000001"));
        assert_eq!(list.entries().len(), 1);
        assert_eq!(list.entries()[0].0, "+905550000001");

        let other = PersonalList::load(dir.path(), "90").unwrap();
        assert!(other.contains("+90 555 000 00 01"));

        list.remove("05550000001").unwrap();
        assert!(!list.contains("5550000001"));
        assert!(!PersonalList::load(dir.path(), "90").unwrap().contains("5550000001"));
        assert!(list.add("112", "x").is_err());
    }

    #[test]
    fn a_hand_edited_excel_file_reads_and_keeps_its_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("personal.csv");
        // Turkish Excel: Windows-1254, `;`, a blank row and a row without a number.
        let excel = b"Telefon;Ad;Tarih\r\n0555 000 00 01;Ay\xFEe \xD6rnek;2026-11-01\r\n;;\r\n;yarim\r\n";
        std::fs::write(&path, excel).unwrap();
        let mut list = PersonalList::load(dir.path(), "90").unwrap();
        assert!(list.contains("+905550000001"));
        assert_eq!(list.entries()[0].1, "Ayşe Örnek");
        list.add("0555 000 00 02", "Ali Örnek").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // The user's file stays as it was (header, blank rows, CRLF, Windows-1254); the new row follows it.
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let row = [b"+905550000002;Ali \xD6rnek;".as_slice(), date.as_bytes(), b"\r\n"].concat();
        assert_eq!(bytes, [excel.as_slice(), &row].concat());
        assert!(PersonalList::load(dir.path(), "90").unwrap().contains("05550000002"));
    }

    /// core-store.9: a column the user keeps by hand (a note) and a Turkish header survive adding and removing.
    #[test]
    fn adding_and_removing_keep_the_users_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("personal.csv");
        let text = "numara;ad;tarih;not\n0555 000 00 01;Ayşe Örnek;2026-11-01;annem\n0555 000 00 03;Ali Örnek;;iş\n";
        std::fs::write(&path, text).unwrap();
        let mut list = PersonalList::load(dir.path(), "90").unwrap();
        list.add("0555 000 00 02", "Can Örnek").unwrap();
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let added = format!("{text}+905550000002;Can Örnek;{date};\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), added);
        list.remove("+90 555 000 00 01").unwrap();
        let expected = format!("numara;ad;tarih;not\n0555 000 00 03;Ali Örnek;;iş\n+905550000002;Can Örnek;{date};\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
        assert!(!list.contains("05550000001") && list.contains("05550000003") && list.contains("05550000002"));
        // A number that is not on the list changes nothing.
        list.remove("0555 000 00 09").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }

    #[test]
    fn an_unreadable_file_is_an_error_and_a_failed_refresh_keeps_the_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("personal.csv");
        std::fs::write(&path, "number,name,date\n+905550000001,Anne,2026-11-01\n").unwrap();
        let mut list = PersonalList::load(dir.path(), "90").unwrap();
        // The number column is gone: the list cannot say who is personal.
        std::fs::write(&path, "who,when\nAnne,2026-11-01\n").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert!(PersonalList::load(dir.path(), "90").is_err());
        assert!(list.refresh().is_err());
        assert!(list.contains("+905550000001"), "the last good numbers stay");
        assert!(list.refresh().is_err(), "tried again on the next call");
        assert!(list.add("05550000002", "x").is_err(), "an unreadable file is never overwritten");
    }
}
