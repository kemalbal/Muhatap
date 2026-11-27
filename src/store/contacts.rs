//! The user's contact list (CSV with user-chosen columns). OWNER: store agent.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use super::encoding::{self, TextEncoding};
use super::ends_with_newline;
use super::lock::FileLock;
use super::notes::{Note, NoteLog};
use crate::config::ContactColumns;
use crate::phone::number;

const LOCK_WAIT: Duration = Duration::from_secs(5);
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// One row; `fields` keeps every column of the user's file (header → value).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub fields: BTreeMap<String, String>,
}

impl Contact {
    /// Value of a column by (case-insensitive) header name; empty string if absent.
    pub fn get(&self, column: &str) -> &str {
        let column = column.trim();
        if let Some(v) = self.fields.get(column) {
            return v;
        }
        self.fields.iter().find(|(k, _)| same_header(k, column)).map_or("", |(_, v)| v.as_str())
    }
}

/// How [`ContactBook::update`] addresses a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactKey {
    /// Value of the id column (requires `ContactColumns::id` to be mapped).
    Id(String),
    /// Any phone number format; matched against the phone and `other_phones` columns by number key.
    Phone(String),
}

/// One data record of the file with its exact byte range (BOM included in the offsets).
pub(super) struct Span {
    /// First byte of the record (never a line break: those belong to the line before it).
    pub(super) start: usize,
    /// One past the record's line terminator (or the end of the file).
    pub(super) end: usize,
    pub(super) rec: csv::StringRecord,
}

/// A structural read of the file: dialect, header and every record with its byte range.
pub(super) struct Scan {
    pub(super) delimiter: u8,
    pub(super) header: Vec<String>,
    pub(super) spans: Vec<Span>,
}

pub struct ContactBook {
    path: PathBuf,
    /// The data folder, where `notes.csv` takes the note of an added contact when the list has no notes column.
    dir: PathBuf,
    columns: ContactColumns,
    default_cc: String,
    delimiter: u8,
    /// The file's text encoding; writes keep it (Turkish Excel saves plain CSV as Windows-1254).
    encoding: TextEncoding,
    /// The file ends its lines with CR LF (Excel does); appended rows do the same.
    crlf: bool,
    /// Headers in the user's column order (trimmed).
    header: Vec<String>,
    rows: Vec<Contact>,
    mtime: Option<SystemTime>,
    /// Number key → index into `rows` (first row wins).
    index: HashMap<String, usize>,
}

impl ContactBook {
    /// Loads `dir/<columns.file>`; a missing file gives an empty book that will be created on first `add`.
    pub fn load(dir: &Path, columns: &ContactColumns, default_cc: &str) -> Result<Self> {
        let mut book = Self {
            path: dir.join(&columns.file),
            dir: dir.to_path_buf(),
            columns: columns.clone(),
            default_cc: default_cc.to_string(),
            delimiter: b',',
            encoding: TextEncoding::Utf8,
            crlf: false,
            header: Vec::new(),
            rows: Vec::new(),
            mtime: None,
            index: HashMap::new(),
        };
        book.reload()?;
        Ok(book)
    }

    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// Reloads when the file changed on disk (mtime); returns whether it reloaded. A failed read keeps the contacts
    /// of the last good read and is tried again on the next call.
    pub fn refresh(&mut self) -> Result<bool> {
        if self.disk_mtime() == self.mtime {
            return Ok(false);
        }
        self.reload()?;
        Ok(true)
    }

    /// Finds the contact whose phone column (or any number in `other_phones` columns) matches `number`.
    pub fn find(&self, number: &str) -> Option<&Contact> {
        let k = number::key(number, &self.default_cc);
        if k.is_empty() {
            return None;
        }
        self.index.get(&k).map(|&i| &self.rows[i])
    }

    pub fn name_of(&self, c: &Contact) -> String {
        let name = c.get(&self.columns.name).trim();
        if !name.is_empty() {
            return name.to_string();
        }
        let phone = c.get(&self.columns.phone).trim();
        number::find_numbers(phone).first().map_or_else(|| phone.to_string(), |n| number::display(n, &self.default_cc))
    }

    /// Appends a contact (under the file lock). Fills phone (E.164), name, interest, notes and source columns that
    /// exist in the file. When `ContactColumns::id` is mapped the next free id is assigned (`A094` -> `A095`,
    /// `7` -> `8`, empty file -> `1`), and when `new_status` is set it goes into the status column. A missing file
    /// is created with the mapped columns (default: phone, name, status, next_step, notes, interest, source). A file
    /// without the status or interest column gets it when there is a value for it; a note goes to `notes.csv` when
    /// the file has no notes column. Refused, with nothing written, when the phone column is not mapped or missing.
    /// Returns the new contact. Does nothing and returns the existing one if the number is already present.
    pub fn add(&mut self, number: &str, name: &str, interest: &str, note: &str, source: &str) -> Result<Contact> {
        let Some(e164) = number::to_e164(number, &self.default_cc) else {
            bail!("not a phone number: {number:?}");
        };
        if let Some(existing) = self.find(&e164) {
            return Ok(existing.clone());
        }
        let _lock = FileLock::acquire(&self.path, &self.columns.lock_suffix, LOCK_WAIT)?;
        // Another writer may have added the number (or created the file) since we last looked. Always re-read:
        // mtime granularity can hide a change made moments ago.
        self.reload()?;
        if let Some(existing) = self.find(&e164) {
            return Ok(existing.clone());
        }
        // Without a phone column the row could never be found again: refused before anything on disk changes.
        let phone = self.columns.phone.trim();
        if phone.is_empty() {
            bail!("the phone column is not mapped (contacts.phone), cannot add a contact");
        }
        if !self.header.is_empty() && !self.header.iter().any(|h| same_header(h, phone)) {
            bail!("{} has no \"{phone}\" column", self.path.display());
        }
        // A list imported without a status or interest column gets it, so the new contact's status and the chosen
        // interest are not lost (0.3).
        let c = &self.columns;
        let new_status = if c.status.trim().is_empty() { "" } else { c.new_status.trim() };
        let mut missing: Vec<String> = Vec::new();
        for (column, value) in [(&c.status, new_status), (&c.interest, interest.trim())] {
            let column = column.trim();
            if !column.is_empty()
                && !value.is_empty()
                && !self.header.iter().any(|h| same_header(h, column))
                && !missing.iter().any(|m| same_header(m, column))
            {
                missing.push(column.to_string());
            }
        }
        if !self.header.is_empty() && !missing.is_empty() {
            self.add_columns_on_disk(&missing)?;
        }

        let mut file = super::calllog::open_append(&self.path)?;
        let is_new = file.metadata()?.len() == 0;
        let c = &self.columns;
        let header: Vec<String> = if is_new {
            let mut h: Vec<String> = Vec::new();
            for col in
                [&c.id, &c.phone, &c.name, &c.status, &c.next_step, &c.next_step_date, &c.notes, &c.interest, &c.source]
            {
                let col = col.trim();
                if !col.is_empty() && !h.iter().any(|x| same_header(x, col)) {
                    h.push(col.to_string());
                }
            }
            h
        } else {
            self.header.clone()
        };
        if !header.iter().any(|h| same_header(h, &c.phone)) {
            bail!("{} has no \"{}\" column", self.path.display(), c.phone);
        }

        let new_id = if c.id.trim().is_empty() { String::new() } else { next_id(self.id_values()) };
        let new_status = if c.status.trim().is_empty() { "" } else { c.new_status.as_str() };
        let wanted = [
            (&c.id, new_id.as_str()),
            (&c.phone, e164.as_str()),
            (&c.name, name),
            (&c.status, new_status),
            (&c.interest, interest),
            (&c.notes, note),
            (&c.source, source),
        ];
        let values: Vec<&str> = header
            .iter()
            .map(|h| {
                wanted.iter().find(|(col, _)| !col.trim().is_empty() && same_header(h, col)).map_or("", |(_, v)| *v)
            })
            .collect();

        let terminator = if self.crlf { csv::Terminator::CRLF } else { csv::Terminator::Any(b'\n') };
        let mut chunk = Vec::new();
        if is_new {
            chunk.extend_from_slice(UTF8_BOM);
        } else if !ends_with_newline(&mut file)? {
            chunk.extend_from_slice(if self.crlf { b"\r\n" } else { b"\n" });
        }
        {
            let mut writer = csv::WriterBuilder::new()
                .delimiter(self.delimiter)
                .has_headers(false)
                .terminator(terminator)
                .from_writer(&mut chunk);
            if is_new {
                writer.write_record(&header)?;
            }
            writer.write_record(&values)?;
            writer.flush()?;
        }
        // The row goes in the file's own encoding; a new file is UTF-8 with a byte-order mark.
        let chunk = encoding::encode_bytes(&chunk, if is_new { TextEncoding::Utf8 } else { self.encoding })?;
        // A list without a notes column keeps the typed note in notes.csv. It is written before the row, so a busy
        // notes.csv fails the whole add and a retry brings both (after the row, a retry finds the number and stops).
        let note = note.trim();
        let notes = c.notes.trim();
        if !note.is_empty() && (notes.is_empty() || !header.iter().any(|h| same_header(h, notes))) {
            let entry = Note {
                time: chrono::Local::now().format("%Y-%m-%d %H:%M").to_string(),
                number: e164.clone(),
                name: name.trim().to_string(),
                note: note.to_string(),
                source: source.to_string(),
            };
            NoteLog::open(&self.dir).append(&entry)?;
        }
        file.write_all(&chunk)
            .and_then(|()| file.sync_data())
            .with_context(|| format!("writing {}", self.path.display()))?;
        drop(file);

        if is_new {
            self.header = header.clone();
        }
        let contact = Contact { fields: header.into_iter().zip(values.iter().map(|v| (*v).to_string())).collect() };
        self.push_row(contact.clone());
        self.mtime = self.disk_mtime();
        Ok(contact)
    }

    /// Every loaded row, in file order.
    pub fn rows(&self) -> &[Contact] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn disk_mtime(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.path).and_then(|m| m.modified()).ok()
    }

    /// Reads the file. Everything is parsed first and replaces the loaded contacts only when the read succeeded, so
    /// a file held by another program or half written by another tool leaves the last good contacts in place (and
    /// the old modified time, so the next refresh tries again).
    fn reload(&mut self) -> Result<()> {
        let mtime = self.disk_mtime();
        let bytes = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.header.clear();
                self.rows.clear();
                self.index.clear();
                self.encoding = TextEncoding::Utf8;
                self.crlf = false;
                self.mtime = mtime;
                return Ok(());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let (text, enc) = decode(bytes, &self.path)?;
        let scan = scan(&text).with_context(|| format!("parsing {}", self.path.display()))?;
        let has_header = !scan.header.iter().all(String::is_empty);
        let mut fresh = Self {
            path: self.path.clone(),
            dir: self.dir.clone(),
            columns: self.columns.clone(),
            default_cc: self.default_cc.clone(),
            delimiter: scan.delimiter,
            encoding: enc,
            crlf: text.windows(2).any(|w| w == b"\r\n"),
            header: if has_header { scan.header } else { Vec::new() },
            rows: Vec::new(),
            mtime,
            index: HashMap::new(),
        };
        if has_header {
            for span in &scan.spans {
                if let Some(contact) = contact_from(&fresh.header, &span.rec) {
                    fresh.push_row(contact);
                }
            }
        }
        *self = fresh;
        Ok(())
    }

    /// Columns the settings map (phone, name, notes, id, other phones) that the file's header does not have.
    /// Without them contacts show blank and incoming calls never match, so the user is told which names the
    /// settings expect. The status, next step, next-step date and interest columns are left out: Muhatap adds them on
    /// its first write ([`ContactBook::added_name`]). Empty before the file exists.
    pub fn missing_columns(&self) -> Vec<String> {
        if self.header.is_empty() {
            return Vec::new();
        }
        let c = &self.columns;
        let mapped = [&c.phone, &c.name, &c.notes, &c.id].into_iter().chain(&c.other_phones);
        let mut missing: Vec<String> = Vec::new();
        for col in mapped.map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if !self.header.iter().any(|h| same_header(h, col)) && !missing.iter().any(|m| same_header(m, col)) {
                missing.push(col.to_string());
            }
        }
        missing
    }

    /// Updates exactly one row in place, under the file lock, and returns the updated contact.
    ///
    /// The file is re-read under the lock, the row is located by id (`ContactKey::Id`) or by phone key
    /// (`ContactKey::Phone`, any number in the phone / `other_phones` columns), and only that record's bytes are
    /// replaced; everything else (BOM, delimiter, line endings, other rows, unknown columns, column order) stays
    /// byte-identical. The result goes to a temp file that is renamed over the original.
    ///
    /// `patch` holds `(header name, new value)` pairs; names are case-insensitive and must exist in the file's
    /// header, except the mapped status, next step, next-step date and interest columns: Muhatap keeps those itself,
    /// so a list imported without them gets them added at the end of the header on the first non-empty write; an
    /// empty value for such a missing column is simply nothing to write. Zero matches,
    /// several matches or another unknown column is an error and nothing is written. Takes `&mut self` because the
    /// in-memory index is refreshed afterwards.
    pub fn update(&mut self, key: &ContactKey, patch: &[(String, String)]) -> Result<Contact> {
        let _lock = FileLock::acquire(&self.path, &self.columns.lock_suffix, LOCK_WAIT)?;
        let raw = std::fs::read(&self.path).with_context(|| format!("reading {}", self.path.display()))?;
        // A Windows-1254 file is edited as text and written back in Windows-1254: bytes outside the changed record
        // come back exactly as they were.
        let (mut bytes, enc) = decode(raw, &self.path)?;
        let mut scan = scan(&bytes).with_context(|| format!("parsing {}", self.path.display()))?;

        // The header gets the column under the name the settings give it.
        let has = |scan: &Scan, column: &str| scan.header.iter().any(|h| !h.is_empty() && same_header(h, column));
        let mut added: Vec<String> = Vec::new();
        for (column, value) in patch {
            if let Some(name) = self.added_name(column)
                && !value.trim().is_empty()
                && !has(&scan, column)
                && !added.iter().any(|a| same_header(a, column))
            {
                added.push(name);
            }
        }
        if !added.is_empty() && !scan.header.iter().all(String::is_empty) {
            bytes = with_columns(&bytes, &scan, &added)?;
            scan = self::scan(&bytes).with_context(|| format!("parsing {}", self.path.display()))?;
            log::info!("{}: added the column(s) {}", self.path.display(), added.join(", "));
        }

        let mut targets = Vec::with_capacity(patch.len());
        for (column, value) in patch {
            let Some(i) = scan.header.iter().position(|h| !h.is_empty() && same_header(h, column)) else {
                if value.trim().is_empty() && self.added_name(column).is_some() {
                    continue;
                }
                bail!("{} has no \"{}\" column", self.path.display(), column.trim());
            };
            targets.push((i, value));
        }

        let wanted = match key {
            ContactKey::Id(id) => {
                if self.columns.id.trim().is_empty() {
                    bail!("the id column is not mapped (contacts.id), cannot address a row by id");
                }
                id.trim().to_string()
            }
            ContactKey::Phone(p) => {
                let k = number::key(p, &self.default_cc);
                if k.is_empty() {
                    bail!("not a phone number: {p:?}");
                }
                k
            }
        };
        let matches: Vec<&Span> = scan
            .spans
            .iter()
            .filter(|span| {
                let Some(contact) = contact_from(&scan.header, &span.rec) else { return false };
                match key {
                    ContactKey::Id(_) => contact.get(&self.columns.id).trim() == wanted,
                    ContactKey::Phone(_) => self.contact_keys(&contact).contains(&wanted),
                }
            })
            .collect();
        let span = match matches.as_slice() {
            [] => bail!("no contact matches {key:?} in {}", self.path.display()),
            [one] => *one,
            many => {
                let lines: Vec<String> = many
                    .iter()
                    .map(|s| {
                        let line = s.rec.position().map_or(0, csv::Position::line);
                        format!("line {line} ({})", s.rec.get(0).unwrap_or("").trim())
                    })
                    .collect();
                bail!("{} rows match {key:?}, refusing to update more than one: {}", many.len(), lines.join(", "));
            }
        };

        let old: Vec<&str> = span.rec.iter().collect();
        let mut fields: Vec<String> = old.iter().map(|f| (*f).to_string()).collect();
        for (i, value) in targets {
            if fields.len() <= i {
                fields.resize(i + 1, String::new());
            }
            fields[i].clone_from(value);
        }
        let segment = &bytes[span.start..span.end];
        let terminator = line_terminator(segment);
        // A split that does not give the parsed record's field count would shift the columns: re-serialise instead.
        let raw =
            raw_fields(&segment[..segment.len() - terminator.len()], scan.delimiter).filter(|r| r.len() == old.len());
        let mut record = Vec::new();
        for (i, field) in fields.iter().enumerate() {
            if i > 0 {
                record.push(scan.delimiter);
            }
            match raw.as_ref().and_then(|r| r.get(i)) {
                // Untouched fields keep their original bytes, including their quoting.
                Some(original) if old.get(i) == Some(&field.as_str()) => record.extend_from_slice(original),
                _ => record.extend_from_slice(&encode_field(field, scan.delimiter)?),
            }
        }
        if raw.is_none() {
            // Could not split the original record reliably: re-serialise it as a whole.
            record = encode_record(&fields, scan.delimiter)?;
        }
        record.extend_from_slice(terminator);

        let mut out = Vec::with_capacity(bytes.len() + record.len());
        out.extend_from_slice(&bytes[..span.start]);
        out.extend_from_slice(&record);
        out.extend_from_slice(&bytes[span.end..]);

        super::write_replace(&self.path, &encoding::encode_bytes(&out, enc)?)?;

        self.reload()?;
        Ok(Contact {
            fields: scan
                .header
                .iter()
                .enumerate()
                .filter(|(_, h)| !h.is_empty())
                .map(|(i, h)| (h.clone(), fields.get(i).cloned().unwrap_or_default()))
                .collect(),
        })
    }

    /// Sync-conflict copies sitting next to the contacts file, sorted by path. Recognised (case-insensitive, same
    /// extension): `name (Conflict ...).csv`, `name (... conflicted copy ...).csv`, `name-conflict*.csv`, OneDrive's
    /// `name-HOSTNAME.csv` (a hyphen and an all-uppercase token; a heuristic) and, only in a synced folder
    /// ([`in_sync_folder`]), `name (1).csv`: elsewhere that is a browser's second download of the same file.
    pub fn conflict_copies(&self) -> Vec<PathBuf> {
        let dir = self.path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let Some(stem) = self.path.file_stem().and_then(|s| s.to_str()) else { return Vec::new() };
        let ext = self.path.extension().and_then(|s| s.to_str()).map(str::to_lowercase);
        let synced = in_sync_folder(&self.path);
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        let mut found: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p != &self.path && p.is_file())
            .filter(|p| {
                let same_ext = p.extension().and_then(|s| s.to_str()).map(str::to_lowercase) == ext;
                same_ext && p.file_stem().and_then(|s| s.to_str()).is_some_and(|n| is_conflict_stem(n, stem, synced))
            })
            .collect();
        found.sort();
        found
    }

    /// The settings' name of `column` when Muhatap adds that column to the file itself while it is missing: the
    /// mapped status, next step, next-step date and interest columns. The list needs them to say who is due and what
    /// comes next (0.3), and Muhatap writes them from the list's form, so a list brought in from Excel without them
    /// still works. Every other mapped column is the user's and must already be there (`None`).
    fn added_name(&self, column: &str) -> Option<String> {
        let column = column.trim();
        let c = &self.columns;
        [&c.status, &c.next_step, &c.next_step_date, &c.interest]
            .into_iter()
            .map(|c| c.trim())
            .find(|c| !c.is_empty() && !column.is_empty() && same_header(c, column))
            .map(str::to_string)
    }

    /// Adds `names` at the end of the file's header (see [`with_columns`]) and reloads. The caller holds the lock.
    fn add_columns_on_disk(&mut self, names: &[String]) -> Result<()> {
        let raw = std::fs::read(&self.path).with_context(|| format!("reading {}", self.path.display()))?;
        let (bytes, enc) = decode(raw, &self.path)?;
        let scan = scan(&bytes).with_context(|| format!("parsing {}", self.path.display()))?;
        let out = with_columns(&bytes, &scan, names)?;
        super::write_replace(&self.path, &encoding::encode_bytes(&out, enc)?)?;
        log::info!("{}: added the column(s) {}", self.path.display(), names.join(", "));
        self.reload()
    }

    /// Number keys of every phone in the phone and `other_phones` columns.
    fn contact_keys(&self, contact: &Contact) -> Vec<String> {
        let cols = std::iter::once(&self.columns.phone).chain(&self.columns.other_phones);
        let mut keys = Vec::new();
        for col in cols {
            for n in number::find_numbers(contact.get(col)) {
                let k = number::key(&n, &self.default_cc);
                if !k.is_empty() {
                    keys.push(k);
                }
            }
        }
        keys
    }

    /// Values of the id column of every loaded row (empty when the id column is not mapped).
    fn id_values(&self) -> impl Iterator<Item = &str> {
        self.rows.iter().map(|r| r.get(&self.columns.id).trim()).filter(|v| !v.is_empty())
    }

    /// Adds a row and indexes every number in the phone and `other_phones` columns.
    fn push_row(&mut self, contact: Contact) {
        let idx = self.rows.len();
        for k in self.contact_keys(&contact) {
            self.index.entry(k).or_insert(idx);
        }
        self.rows.push(contact);
    }
}

/// The file's bytes as UTF-8 text and the encoding to write it back in. UTF-16 text is refused
/// ([`encoding::Utf16Text`]): read as Windows-1254 it is junk, and the first write would break it for Excel.
fn decode(raw: Vec<u8>, path: &Path) -> Result<(Vec<u8>, TextEncoding)> {
    if encoding::is_utf16(&raw) {
        return Err(anyhow::Error::new(encoding::Utf16Text)).with_context(|| format!("reading {}", path.display()));
    }
    Ok(encoding::to_utf8(raw))
}

/// Builds a [`Contact`] from a record; `None` for a blank row. The first of several equal headers wins.
fn contact_from(header: &[String], rec: &csv::StringRecord) -> Option<Contact> {
    if rec.iter().all(|f| f.trim().is_empty()) {
        return None;
    }
    let mut fields = BTreeMap::new();
    for (i, h) in header.iter().enumerate() {
        if h.is_empty() {
            continue;
        }
        fields.entry(h.clone()).or_insert_with(|| rec.get(i).unwrap_or("").to_string());
    }
    Some(Contact { fields })
}

/// Reads dialect, header and every record with its byte range. Offsets include the BOM.
pub(super) fn scan(bytes: &[u8]) -> Result<Scan> {
    let bom = if bytes.starts_with(UTF8_BOM) { UTF8_BOM.len() } else { 0 };
    let body = &bytes[bom..];
    let delimiter = detect_delimiter(body);
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).has_headers(true).from_reader(body);
    let header: Vec<String> = reader.headers()?.iter().map(|h| h.trim().to_string()).collect();
    let mut spans = Vec::new();
    let mut rec = csv::StringRecord::new();
    while reader.read_record(&mut rec)? {
        let mut start = rec.position().map_or(0, |p| usize::try_from(p.byte()).unwrap_or(0)).min(body.len());
        let mut end = usize::try_from(reader.position().byte()).unwrap_or(body.len()).min(body.len());
        // With CRLF the reader starts a record at the LF of the line break before it, and blank lines before a
        // record count as its start too: those bytes stay with the line before, so a quoted first field is seen.
        while start < end && matches!(body[start], b'\r' | b'\n') {
            start += 1;
        }
        // The csv reader may stop between the CR and the LF of a CRLF terminator.
        if end > start && body[end - 1] == b'\r' && body.get(end) == Some(&b'\n') {
            end += 1;
        }
        spans.push(Span { start: start + bom, end: end + bom, rec: rec.clone() });
    }
    Ok(Scan { delimiter, header, spans })
}

/// `bytes` with `names` added as new columns at the end of the header. Every record gets the delimiters it needs to
/// reach the new width just before its line break (Excel writes rectangular files, and so does this); the bytes of
/// every field, the quoting, the line endings and the row order stay as they were. A row wider than the header
/// first gets unnamed header cells, so its extra data never ends up under a new name.
fn with_columns(bytes: &[u8], scan: &Scan, names: &[String]) -> Result<Vec<u8>> {
    // The length of a record's bytes without the line breaks after it.
    let body = |seg: &[u8]| seg.iter().rposition(|b| !matches!(b, b'\r' | b'\n')).map_or(0, |p| p + 1);
    let d = scan.delimiter;
    let bom = if bytes.starts_with(UTF8_BOM) { UTF8_BOM.len() } else { 0 };
    let header_end = scan.spans.first().map_or(bytes.len(), |s| s.start);
    let width = scan.spans.iter().map(|s| s.rec.len()).fold(scan.header.len(), usize::max);
    let new_width = width + names.len();

    let mut out = Vec::with_capacity(bytes.len() + (scan.spans.len() + 1) * names.len() + 64);
    let mut cursor = bom + body(&bytes[bom..header_end]);
    out.extend_from_slice(&bytes[..cursor]);
    out.extend(std::iter::repeat_n(d, width - scan.header.len()));
    for name in names {
        out.push(d);
        out.extend_from_slice(&encode_field(name.trim(), d)?);
    }
    for span in &scan.spans {
        let end = span.start + body(&bytes[span.start..span.end]);
        out.extend_from_slice(&bytes[cursor..end]);
        out.extend(std::iter::repeat_n(d, new_width.saturating_sub(span.rec.len())));
        cursor = end;
    }
    out.extend_from_slice(&bytes[cursor..]);
    Ok(out)
}

/// A contacts file read exactly the way [`ContactBook`] reads it (encoding, delimiter, header, blank rows skipped),
/// for the import dialog: its preview and counts then show what the list will really get.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table {
    /// Header cells, trimmed, in the file's order.
    pub header: Vec<String>,
    /// Data rows in file order; a row shorter than the header is not padded.
    pub rows: Vec<Vec<String>>,
    pub delimiter: u8,
    pub encoding: TextEncoding,
}

impl Table {
    /// The cell of `row` under header `column` (index), empty when the row is short.
    pub fn cell(&self, row: usize, column: usize) -> &str {
        self.rows.get(row).and_then(|r| r.get(column)).map_or("", String::as_str)
    }
}

/// Reads `path` as a contacts file. An empty file or one without a header gives an empty [`Table`].
pub fn read_table(path: &Path) -> Result<Table> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let (bytes, encoding) = decode(raw, path)?;
    let scan = scan(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    if scan.header.iter().all(String::is_empty) {
        return Ok(Table { delimiter: scan.delimiter, encoding, ..Table::default() });
    }
    let rows = scan
        .spans
        .iter()
        .filter(|s| !s.rec.iter().all(|f| f.trim().is_empty()))
        .map(|s| s.rec.iter().map(str::to_string).collect())
        .collect();
    Ok(Table { header: scan.header, rows, delimiter: scan.delimiter, encoding })
}

/// Splits one record's bytes (without its line terminator) into raw fields, quoting intact. `None` when the bytes do
/// not follow the simple quoting rules, in which case the caller re-serialises the whole record.
fn raw_fields(record: &[u8], delimiter: u8) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i <= record.len() {
        if record.get(i) == Some(&b'"') && i == start {
            // Quoted field: runs to the closing quote that is not doubled.
            i += 1;
            loop {
                match record.get(i) {
                    None => return None,
                    Some(b'"') if record.get(i + 1) == Some(&b'"') => i += 2,
                    Some(b'"') => {
                        i += 1;
                        break;
                    }
                    Some(_) => i += 1,
                }
            }
            if i < record.len() && record[i] != delimiter {
                return None;
            }
        }
        while i < record.len() && record[i] != delimiter {
            i += 1;
        }
        fields.push(&record[start..i]);
        i += 1;
        start = i;
    }
    Some(fields)
}

/// Serialises one field the way the csv writer would (quoted only when needed).
fn encode_field(value: &str, delimiter: u8) -> Result<Vec<u8>> {
    if value.is_empty() {
        return Ok(Vec::new());
    }
    encode_record(&[value.to_string()], delimiter)
}

/// Serialises a record without a line terminator.
fn encode_record(fields: &[String], delimiter: u8) -> Result<Vec<u8>> {
    let mut writer = csv::WriterBuilder::new()
        .delimiter(delimiter)
        .terminator(csv::Terminator::Any(b'\n'))
        .has_headers(false)
        .flexible(true)
        .from_writer(Vec::new());
    writer.write_record(fields)?;
    let mut out = writer.into_inner().map_err(|e| anyhow::anyhow!("serialising record: {e}"))?;
    out.pop();
    Ok(out)
}

/// The line terminator at the end of a record's bytes (`\r\n`, `\n`, `\r`, or empty for an unterminated last row).
fn line_terminator(record: &[u8]) -> &[u8] {
    if record.ends_with(b"\r\n") {
        &record[record.len() - 2..]
    } else if record.ends_with(b"\n") || record.ends_with(b"\r") {
        &record[record.len() - 1..]
    } else {
        &[]
    }
}

/// The next free id for the existing ids: the dominant `prefix + zero-padded number` pattern, highest number + 1.
/// `A094` -> `A095`, `7` -> `8`; no usable ids -> `1`.
fn next_id<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    // prefix -> (count, highest number, digit width of that number)
    let mut patterns: BTreeMap<&str, (usize, u64, usize)> = BTreeMap::new();
    for id in ids {
        let digits = id.len() - id.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        if digits == 0 {
            continue;
        }
        let (prefix, num) = id.split_at(id.len() - digits);
        let Ok(n) = num.parse::<u64>() else { continue };
        let e = patterns.entry(prefix).or_insert((0, 0, 0));
        e.0 += 1;
        if n >= e.1 {
            e.1 = n;
            e.2 = digits;
        }
    }
    // Most frequent prefix; on a tie the alphabetically first one.
    let mut best: Option<(&str, (usize, u64, usize))> = None;
    for (prefix, stats) in patterns {
        if best.is_none_or(|(_, b)| stats.0 > b.0) {
            best = Some((prefix, stats));
        }
    }
    match best {
        Some((prefix, (_, max, width))) => format!("{prefix}{:0width$}", max + 1),
        None => "1".into(),
    }
}

/// Whether `candidate` (a file stem) is a sync-conflict copy of `stem`. A numbered copy (`name (1)`) counts only when
/// the folder is `synced`.
fn is_conflict_stem(candidate: &str, stem: &str, synced: bool) -> bool {
    let (c, s) = (candidate.to_lowercase(), stem.to_lowercase());
    let Some(rest) = c.strip_prefix(&s) else { return false };
    if let Some(inner) = rest.trim_start().strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        // "(1)", "(Conflict 2026-...)", "(John's conflicted copy ...)"
        let numbered = !inner.is_empty() && inner.chars().all(|ch| ch.is_ascii_digit());
        return (synced && numbered) || inner.contains("conflict");
    }
    if let Some(tail) = rest.strip_prefix('-') {
        if tail.starts_with("conflict") {
            return true;
        }
        // OneDrive: "name-DESKTOP-ABC123", judged on the original spelling.
        let original = &candidate[candidate.len() - tail.len()..];
        return original.len() >= 3
            && original.chars().any(|ch| ch.is_ascii_uppercase())
            && !original.chars().any(char::is_lowercase)
            && original.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
    }
    false
}

/// Whether `path` is inside a folder that a sync client keeps (OneDrive, Dropbox, Google Drive, iCloud Drive), judged
/// by the folder names those clients use. Only there does `name (1).csv` mean a copy from another computer.
fn in_sync_folder(path: &Path) -> bool {
    path.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_lowercase();
        name.starts_with("onedrive")
            || name.starts_with("dropbox")
            || ["google drive", "googledrive", "my drive", "drive'ım", "icloud drive", "iclouddrive"]
                .contains(&name.as_str())
    })
}

/// Header names compare like the list's search: without case and Turkish letters folded (`İSİM` = `isim`).
fn same_header(a: &str, b: &str) -> bool {
    crate::leads::fold(a.trim()) == crate::leads::fold(b.trim())
}

/// Excel in Turkish locales saves `;`-separated files; pick the separator that dominates the header line.
pub(super) fn detect_delimiter(bytes: &[u8]) -> u8 {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or(&[]);
    b",;\t".iter().copied().max_by_key(|d| (line.iter().filter(|b| *b == d).count(), *d == b',')).unwrap_or(b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turkish_columns() -> ContactColumns {
        ContactColumns {
            file: "kisiler.csv".into(),
            phone: "telefon".into(),
            other_phones: vec!["diger_iletisim".into()],
            name: "ad_soyad".into(),
            status: "durum".into(),
            notes: "notlar".into(),
            // A user's own file under settings from before the date column was mapped by default.
            next_step_date: String::new(),
            ..ContactColumns::default()
        }
    }

    const TURKISH: &str = "id,ad_soyad,telefon,durum,notlar,diger_iletisim\n\
        1,Ahmet Yılmaz,0532 123 45 67,sıcak,\"not, virgüllü\",\"eşi 0555 111 22 33 / ofis (0332) 222-33-44\"\n\
        2,Ayşe Demir,+90 542 000 11 22,,,\n";

    #[test]
    fn maps_turkish_columns_and_finds_other_phones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kisiler.csv"), TURKISH).unwrap();
        let book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        assert_eq!(book.len(), 2);
        let c = book.find("05321234567").unwrap();
        assert_eq!(book.name_of(c), "Ahmet Yılmaz");
        assert_eq!(c.get("DURUM"), "sıcak");
        assert_eq!(c.get("notlar"), "not, virgüllü");
        assert_eq!(book.find("+90 555 111 22 33").unwrap().get("id"), "1");
        assert_eq!(book.find("0332 222 33 44").unwrap().get("id"), "1");
        assert_eq!(book.find("5420001122").unwrap().get("id"), "2");
        assert!(book.find("5329998877").is_none());
        assert!(book.find("112").is_none());
    }

    #[test]
    fn add_appends_without_touching_existing_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        // No trailing newline on purpose.
        std::fs::write(&path, TURKISH.trim_end()).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        // No interest: the file has no interest column, which an interest would add
        // (`next_step_interest_and_notes_have_a_place_in_a_plain_list`).
        let added = book.add("0533 777 88 99", "Veli", "", "ilk arama", "added from Muhatap").unwrap();
        assert_eq!(added.get("telefon"), "+905337778899");
        assert_eq!(added.get("ad_soyad"), "Veli");
        assert_eq!(added.get("notlar"), "ilk arama");

        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(TURKISH.trim_end()));
        assert_eq!(after.lines().last().unwrap(), ",Veli,+905337778899,,ilk arama,");
        assert_eq!(book.len(), 3);

        // Duplicate: returns the existing contact, file unchanged.
        let again = book.add("+90 533 777 88 99", "Other", "", "", "").unwrap();
        assert_eq!(again.get("ad_soyad"), "Veli");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), after);

        let fresh = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        assert_eq!(fresh.len(), 3);
        assert!(fresh.find("05337778899").is_some());
    }

    #[test]
    fn bom_case_and_spaces_in_header() {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = UTF8_BOM.to_vec();
        bytes.extend_from_slice(" Phone , NAME ,Notes\n5321234567,Zeynep,x\n".as_bytes());
        std::fs::write(dir.path().join("contacts.csv"), bytes).unwrap();
        let book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        let c = book.find("0532 123 45 67").unwrap();
        assert_eq!(book.name_of(c), "Zeynep");
        assert_eq!(c.get("notes"), "x");
    }

    #[test]
    fn semicolon_files_keep_their_delimiter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, "phone;name;notes\n5321234567;Ali;a\n").unwrap();
        let mut book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        book.add("5441112233", "Can", "", "", "").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().last().unwrap(), "+905441112233;Can;");
    }

    #[test]
    fn creates_missing_file_with_default_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        assert!(book.is_empty());
        let c = book.add("0532 123 45 67", "Ali", "3+1", "note", "incoming call").unwrap();
        assert_eq!(c.get("interest"), "3+1");
        let bytes = std::fs::read(book.path()).unwrap();
        assert!(bytes.starts_with(UTF8_BOM));
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
        // 0.3: a file Muhatap creates carries the next-call date column, so the date and "Bugün" work from the start.
        assert_eq!(lines[0], "phone,name,status,next_step,next_step_date,notes,interest,source");
        assert_eq!(lines[1], "+905321234567,Ali,,,,note,3+1,incoming call");
        let reloaded = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        assert_eq!(reloaded.len(), 1);
        assert!(reloaded.find("5321234567").is_some());
    }

    #[test]
    fn refresh_picks_up_external_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, "phone,name\n5321234567,Ali\n").unwrap();
        let mut book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        assert!(!book.refresh().unwrap());
        let f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        let mut f = f;
        f.write_all(b"5441112233,Can\n").unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(5)).unwrap();
        drop(f);
        assert!(book.refresh().unwrap());
        assert!(book.find("5441112233").is_some());
    }

    #[test]
    fn index_scales_to_ten_thousand_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("phone,name\n");
        for i in 0..10_000 {
            text.push_str(&format!("05{:09},Kişi {i}\n", 300_000_000 + i));
        }
        std::fs::write(dir.path().join("contacts.csv"), text).unwrap();
        let book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        assert_eq!(book.len(), 10_000);
        assert_eq!(book.find("+90 530 000 99 99").map(|c| c.get("name")), Some("Kişi 9999"));
    }

    fn upd(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(a, b)| ((*a).to_string(), (*b).to_string())).collect()
    }

    fn id_columns() -> ContactColumns {
        ContactColumns {
            file: "contacts.csv".into(),
            phone: "telefon".into(),
            name: "ad".into(),
            status: "durum".into(),
            next_step: "adim".into(),
            next_step_date: "adim_tarihi".into(),
            notes: "notlar".into(),
            interest: "ilgi".into(),
            source: "kaynak".into(),
            id: "id".into(),
            new_status: "yeni".into(),
            ..ContactColumns::default()
        }
    }

    /// BOM, `;`, CRLF, a quoted field with an embedded newline and quote, an unknown column, a quoted plain field.
    fn awkward() -> Vec<u8> {
        let mut b = UTF8_BOM.to_vec();
        b.extend_from_slice(
            "id;ad;telefon;durum;adim;adim_tarihi;notlar;ekstra\r\n\
             A001;\"Ali; Veli\";0532 111 22 33;yeni;ara;2026-11-01;\"satır1\r\nsatır \"\"2\"\"\";x\r\n\
             A002;Ayşe;0533 222 33 44;sıcak;;;;y\r\n\
             A003;\"Can\";0534 333 44 55;yeni;;;;z\r\n"
                .as_bytes(),
        );
        b
    }

    fn row_bytes<'a>(all: &'a [u8], text_start: &str) -> &'a [u8] {
        let s = std::str::from_utf8(all).unwrap();
        let from = s.find(text_start).unwrap();
        let to = s[from..].find("\r\n").map_or(s.len(), |i| from + i + 2);
        &all[from..to]
    }

    #[test]
    fn update_by_id_keeps_every_other_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        let original = awkward();
        std::fs::write(&path, &original).unwrap();
        let mut book = ContactBook::load(dir.path(), &id_columns(), "90").unwrap();
        let c = book
            .update(
                &ContactKey::Id("A002".into()),
                &upd(&[("DURUM", "ofise gelecek"), ("adim", "randevu; \"ofis\""), ("adim_tarihi", "2026-12-01")]),
            )
            .unwrap();
        assert_eq!(c.get("durum"), "ofise gelecek");
        assert_eq!(c.get("adim_tarihi"), "2026-12-01");

        let after = std::fs::read(&path).unwrap();
        assert!(after.starts_with(UTF8_BOM));
        // The first row (quoted newline and quote) and the quoted plain field of A003 are untouched, byte for byte.
        let first_end = original.windows(4).position(|w| w == b"\r\nA0").unwrap();
        let ali = &original[..first_end + 2]; // header
        assert!(after.starts_with(ali));
        let r1 = row_bytes(&original, "A001");
        assert!(after.windows(r1.len()).any(|w| w == r1));
        let r3 = row_bytes(&original, "A003");
        assert!(after.ends_with(r3));
        // Only the A002 record changed, with the file's delimiter, quoting and CRLF.
        let text = String::from_utf8(after.clone()).unwrap();
        assert!(
            text.contains("A002;Ayşe;0533 222 33 44;ofise gelecek;\"randevu; \"\"ofis\"\"\";2026-12-01;;y\r\n"),
            "{text}"
        );
        assert!(!dir.path().join("contacts.csv.tmp").exists());
        assert_eq!(book.find("0533 222 33 44").unwrap().get("durum"), "ofise gelecek");
    }

    #[test]
    fn update_by_phone_with_lf_and_no_trailing_newline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        std::fs::write(&path, TURKISH.trim_end()).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        // Matches through the other_phones column, last row unterminated.
        book.update(&ContactKey::Phone("+90 555 111 22 33".into()), &upd(&[("durum", "soğuk")])).unwrap();
        let c = book.update(&ContactKey::Phone("05420001122".into()), &upd(&[("notlar", "aradı")])).unwrap();
        assert_eq!(c.get("notlar"), "aradı");
        let text = std::fs::read_to_string(&path).unwrap();
        let expected = TURKISH
            .trim_end()
            .replace("1,Ahmet Yılmaz,0532 123 45 67,sıcak,", "1,Ahmet Yılmaz,0532 123 45 67,soğuk,")
            .replace("2,Ayşe Demir,+90 542 000 11 22,,,", "2,Ayşe Demir,+90 542 000 11 22,,aradı,");
        assert_eq!(text, expected);
    }

    #[test]
    fn ambiguous_phone_unknown_column_and_missing_row_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        let text = "phone,name,status\n5321234567,Ali,a\n+90 532 123 45 67,Veli,b\n5441112233,Can,c\n";
        std::fs::write(&path, text).unwrap();
        let mut book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        let err =
            book.update(&ContactKey::Phone("0532 123 45 67".into()), &upd(&[("status", "z")])).unwrap_err().to_string();
        assert!(err.contains("2 rows match") && err.contains("line 2") && err.contains("line 3"), "{err}");
        let err = book.update(&ContactKey::Phone("5441112233".into()), &upd(&[("nope", "z")])).unwrap_err().to_string();
        assert!(err.contains("nope"), "{err}");
        assert!(book.update(&ContactKey::Phone("5999999999".into()), &upd(&[("status", "z")])).is_err());
        // Id addressing without a mapped id column.
        assert!(book.update(&ContactKey::Id("1".into()), &upd(&[("status", "z")])).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn next_ids_follow_the_dominant_pattern() {
        assert_eq!(next_id(["A001", "A094", "A002"].into_iter()), "A095");
        assert_eq!(next_id(["A099"].into_iter()), "A100");
        assert_eq!(next_id(["7", "3"].into_iter()), "8");
        assert_eq!(next_id(["9"].into_iter()), "10");
        assert_eq!(next_id(["B1", "A001", "A002", "x"].into_iter()), "A003");
        assert_eq!(next_id(std::iter::empty()), "1");
        assert_eq!(next_id(["abc"].into_iter()), "1");
    }

    #[test]
    fn add_assigns_id_and_new_status() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(
            &path,
            "id;ad;telefon;durum;ekstra\r\nA093;Ali;0532 111 22 33;sıcak;x\r\nA094;Veli;0533 222 33 44;;y\r\n",
        )
        .unwrap();
        let mut book = ContactBook::load(dir.path(), &id_columns(), "90").unwrap();
        let c = book.add("0534 333 44 55", "Can", "", "", "").unwrap();
        assert_eq!(c.get("id"), "A095");
        assert_eq!(c.get("durum"), "yeni");
        let text = std::fs::read_to_string(&path).unwrap();
        // The new row ends its line like the rest of the file (Excel's CR LF).
        assert!(text.ends_with("A094;Veli;0533 222 33 44;;y\r\nA095;Can;+905343334455;yeni;\r\n"), "{text:?}");
        assert_eq!(book.add("0535 444 55 66", "Zeki", "", "", "").unwrap().get("id"), "A096");
        // Update by the freshly assigned id.
        book.update(&ContactKey::Id("A096".into()), &upd(&[("durum", "sıcak")])).unwrap();
        assert_eq!(book.find("0535 444 55 66").unwrap().get("durum"), "sıcak");
    }

    #[test]
    fn plain_numeric_ids_and_empty_file_start_at_one() {
        let dir = tempfile::tempdir().unwrap();
        let cols = ContactColumns { id: "id".into(), new_status: "new".into(), ..ContactColumns::default() };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        let first = book.add("0532 111 22 33", "Ali", "", "", "").unwrap();
        assert_eq!(first.get("id"), "1");
        assert_eq!(first.get("status"), "new");
        let text = std::fs::read_to_string(book.path()).unwrap();
        assert!(text.trim_start_matches('\u{feff}').starts_with("id,phone,name,status,"), "{text}");
        assert_eq!(book.add("0533 111 22 33", "Veli", "", "", "").unwrap().get("id"), "2");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), "id,phone,name,status\n7,5321112233,Ali,\n").unwrap();
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert_eq!(book.add("0533 111 22 33", "Veli", "", "", "").unwrap().get("id"), "8");
        // No new_status mapped -> status stays empty.
        let cols = ContactColumns { id: "id".into(), ..ContactColumns::default() };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert_eq!(book.add("0534 111 22 33", "Can", "", "", "").unwrap().get("status"), "");
    }

    #[test]
    fn configured_lock_suffix_is_honoured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, "id,telefon,durum\nA1,5321234567,a\n").unwrap();
        let cols = ContactColumns { lock_suffix: ".lck".into(), ..id_columns() };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        // Another tool holds the lock under the shared suffix: the update has to wait and then fail.
        let held = FileLock::acquire(&path, ".lck", Duration::from_secs(1)).unwrap();
        assert!(dir.path().join("contacts.csv.lck").exists());
        let start = std::time::Instant::now();
        let handle = std::thread::spawn(move || {
            let r = book.update(&ContactKey::Id("A1".into()), &upd(&[("durum", "b")]));
            (book, r)
        });
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
        let (_book, r) = handle.join().unwrap();
        r.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(250));
        assert!(!dir.path().join("contacts.csv.lock").exists());
        assert!(std::fs::read_to_string(&path).unwrap().contains("A1,5321234567,b"));
    }

    #[test]
    fn concurrent_updates_from_two_threads_are_all_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        let mut text = String::from("phone,name,status\n");
        for i in 0..20 {
            text.push_str(&format!("05{:09},Kişi {i},\n", 300_000_000 + i));
        }
        std::fs::write(&path, &text).unwrap();
        let dir_path = dir.path().to_path_buf();
        let handles: Vec<_> = (0..2)
            .map(|t| {
                let dir_path = dir_path.clone();
                std::thread::spawn(move || {
                    let mut book = ContactBook::load(&dir_path, &ContactColumns::default(), "90").unwrap();
                    for i in (t..20).step_by(2) {
                        let phone = format!("05{:09}", 300_000_000 + i);
                        book.update(&ContactKey::Phone(phone), &upd(&[("status", &format!("t{t}-{i}"))])).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        assert_eq!(book.len(), 20);
        for i in 0..20 {
            let c = book.find(&format!("05{:09}", 300_000_000 + i)).unwrap();
            assert_eq!(c.get("status"), format!("t{}-{i}", i % 2));
            assert_eq!(c.get("name"), format!("Kişi {i}"));
        }
    }

    #[test]
    fn detects_sync_conflict_copies() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("OneDrive - Örnek");
        std::fs::create_dir(&dir).unwrap();
        let book = ContactBook::load(&dir, &ContactColumns::default(), "90").unwrap();
        for name in [
            "contacts.csv",
            "contacts (1).csv",
            "contacts (2).csv",
            "contacts-conflict-2026-11-20.csv",
            "contacts (Conflict 2026-11-20).csv",
            "contacts (Ali's conflicted copy 2026-11-20).csv",
            "contacts-DESKTOP-AB12CD3.csv",
            "contacts.csv.lock",
            "contacts (1).txt",
            "contacts-archive.csv",
            "contacts2.csv",
            "calls (1).csv",
            "other.csv",
        ] {
            std::fs::write(dir.join(name), "phone\n").unwrap();
        }
        let names = |book: &ContactBook| -> Vec<String> {
            book.conflict_copies().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
        };
        assert_eq!(
            names(&book),
            [
                "contacts (1).csv",
                "contacts (2).csv",
                "contacts (Ali's conflicted copy 2026-11-20).csv",
                "contacts (Conflict 2026-11-20).csv",
                "contacts-DESKTOP-AB12CD3.csv",
                "contacts-conflict-2026-11-20.csv",
            ]
        );
        // import note 9: outside a synced folder (Downloads) "(1)" is a second download, not a conflict.
        let downloads = root.path().join("Downloads");
        std::fs::create_dir(&downloads).unwrap();
        for name in ["contacts.csv", "contacts (1).csv", "contacts (Conflict 2026-11-20).csv"] {
            std::fs::write(downloads.join(name), "phone\n").unwrap();
        }
        let book = ContactBook::load(&downloads, &ContactColumns::default(), "90").unwrap();
        assert_eq!(names(&book), ["contacts (Conflict 2026-11-20).csv"]);
        for synced in [r"Dropbox (Kişisel)", "Google Drive", "My Drive", "iCloudDrive", "OneDrive"] {
            assert!(in_sync_folder(&Path::new(synced).join("liste.csv")), "{synced}");
        }
        assert!(!in_sync_folder(Path::new("Belgeler/liste.csv")));
    }

    /// 5.1: a contacts list saved by Turkish Excel as plain CSV (Windows-1254, `;`) reads, and edits keep its
    /// encoding and delimiter, so Excel keeps opening it as before.
    #[test]
    fn a_turkish_excel_file_is_read_and_written_back_the_same_way() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        // "ad_soyad;telefon;durum;notlar" with Ayşe Örnek / sıcak in Windows-1254.
        let ansi: &[u8] = b"ad_soyad;telefon;durum;notlar\r\nAy\xFEe \xD6rnek;0555 000 00 01;s\xFDcak;\r\n";
        std::fs::write(&path, ansi).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        let c = book.find("05550000001").unwrap();
        assert_eq!((book.name_of(c), c.get("durum")), ("Ayşe Örnek".to_string(), "sıcak"));
        let key = ContactKey::Phone("05550000001".into());
        book.update(&key, &[("durum".into(), "ılık".into())]).unwrap();
        let after = std::fs::read(&path).unwrap();
        assert_eq!(
            after,
            b"ad_soyad;telefon;durum;notlar\r\nAy\xFEe \xD6rnek;0555 000 00 01;\xFDl\xFDk;\r\n".to_vec(),
            "only the changed field differs, still Windows-1254 with `;`"
        );
        book.add("0555 000 00 02", "Ali Örnek", "", "", "").unwrap();
        let after = std::fs::read(&path).unwrap();
        assert!(after.ends_with(b"Ali \xD6rnek;+905550000002;;\r\n"), "{after:?}");
        assert!(std::str::from_utf8(&after).is_err(), "not turned into UTF-8");
        let again = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        assert_eq!(again.name_of(again.find("05550000002").unwrap()), "Ali Örnek");
        // A character the code page cannot hold is refused instead of becoming "?".
        assert!(book.update(&key, &[("notlar".into(), "\u{260E}".into())]).is_err());
    }

    /// 5.4: columns the settings name but the file lacks are reported (also with Turkish capitals in the header).
    #[test]
    fn missing_mapped_columns_are_named() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("kisiler.csv"), "AD_SOYAD;Telefon\nAyşe Örnek;0555 000 00 01\n").unwrap();
        let book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        // The status and next step columns ("durum", "next_step") are not named: Muhatap adds them on the first write.
        assert_eq!(book.missing_columns(), ["notlar", "diger_iletisim"]);
        assert!(book.find("05550000001").is_some(), "case does not matter");
        std::fs::write(dir.path().join("kisiler.csv"), "Ad Soyad;Tel\nAyşe Örnek;0555 000 00 01\n").unwrap();
        let book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        assert!(book.missing_columns().starts_with(&["telefon".to_string(), "ad_soyad".to_string()]));
        let empty = tempfile::tempdir().unwrap();
        assert!(ContactBook::load(empty.path(), &turkish_columns(), "90").unwrap().missing_columns().is_empty());
        assert!(same_header("İSİM", "isim") && same_header(" Adı ", "ADI"));
    }

    /// 0.3: an imported list without the date column gets it on the first date write. The header grows by one cell,
    /// every row by one empty field before its line break; the other fields, the quoting, CR LF, `;` and the
    /// Windows-1254 bytes stay as they were.
    #[test]
    fn a_missing_date_column_is_added_on_the_first_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        // "Ayşe Örnek", "İzmir; merkez" (quoted) and "Ali Örnek" in Windows-1254, the last row without a line break.
        let ansi: &[u8] = b"ad_soyad;telefon;notlar\r\nAy\xFEe \xD6rnek;0555 000 00 01;\"\xDDzmir; merkez\"\r\n\r\n\
            Ali \xD6rnek;0555 000 00 02;";
        std::fs::write(&path, ansi).unwrap();
        let cols = ContactColumns { next_step_date: "sonraki_tarih".into(), ..turkish_columns() };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert!(!book.missing_columns().iter().any(|c| c == "sonraki_tarih" || c == "durum"));

        // An empty value for a column the file lacks is nothing to write: no column, no error.
        let ali = ContactKey::Phone("05550000002".into());
        book.update(&ali, &upd(&[("sonraki_tarih", ""), ("durum", " ")])).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), ansi);

        let c = book.update(&ali, &upd(&[("SONRAKI_TARIH", "2026-12-01")])).unwrap();
        assert_eq!(c.get("sonraki_tarih"), "2026-12-01");
        let expected: &[u8] = b"ad_soyad;telefon;notlar;sonraki_tarih\r\nAy\xFEe \xD6rnek;0555 000 00 01;\
            \"\xDDzmir; merkez\";\r\n\r\nAli \xD6rnek;0555 000 00 02;;2026-12-01";
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after, expected, "{:?}", encoding::decode_1254(&after));

        // The status column comes the same way; the date column is not added twice.
        book.update(&ContactKey::Phone("05550000001".into()), &upd(&[("durum", "sıcak"), ("sonraki_tarih", "")]))
            .unwrap();
        let text = encoding::decode_1254(&std::fs::read(&path).unwrap());
        assert_eq!(
            text,
            "ad_soyad;telefon;notlar;sonraki_tarih;durum\r\nAyşe Örnek;0555 000 00 01;\"İzmir; merkez\";;sıcak\r\n\r\n\
             Ali Örnek;0555 000 00 02;;2026-12-01;"
        );
        let again = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert_eq!(again.rows().len(), 2, "row order and count unchanged");
        assert_eq!(again.rows()[0].get("durum"), "sıcak");
        assert_eq!(again.rows()[1].get("sonraki_tarih"), "2026-12-01");

        // Columns that are the user's own (here the source) are still refused, and nothing is written.
        let before = std::fs::read(&path).unwrap();
        assert!(book.update(&ali, &upd(&[("source", "fuar")])).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    /// import note 2: the next step and the interest are Muhatap's columns too, so a list without them takes the
    /// list form's save instead of refusing it; a note typed when adding a contact to a list without a notes column
    /// goes to notes.csv.
    #[test]
    fn next_step_interest_and_notes_have_a_place_in_a_plain_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, "Ad Soyad;Telefon;Proje\r\nAyşe Örnek;0555 000 00 01;Merkez\r\n").unwrap();
        let cols = ContactColumns {
            file: "liste.csv".into(),
            phone: "Telefon".into(),
            name: "Ad Soyad".into(),
            status: "Durum".into(),
            next_step: "Sonraki adım".into(),
            next_step_date: "Sonraki arama".into(),
            interest: "İlgi".into(),
            notes: String::new(),
            source: String::new(),
            shown: Vec::new(),
            new_status: "yeni".into(),
            ..ContactColumns::default()
        };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert!(book.missing_columns().is_empty());
        let ayse = ContactKey::Phone("0555 000 00 01".into());
        let c =
            book.update(&ayse, &upd(&[("Durum", "sıcak"), ("Sonraki adım", "kat planını gönder"), ("İlgi", "3+1")]));
        assert_eq!(c.unwrap().get("sonraki adım"), "kat planını gönder");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "Ad Soyad;Telefon;Proje;Durum;Sonraki adım;İlgi\r\nAyşe Örnek;0555 000 00 01;Merkez;sıcak;kat planını gönder;\
             3+1\r\n"
        );
        let added = book.add("0555 000 00 02", "Ali Örnek", "2+1", "fiyat sordu", "added from Muhatap").unwrap();
        assert_eq!((added.get("İlgi"), added.get("Durum")), ("2+1", "yeni"));
        let notes = std::fs::read_to_string(dir.path().join("notes.csv")).unwrap();
        assert!(notes.contains("+905550000002,Ali Örnek,fiyat sordu,added from Muhatap"), "{notes}");

        // A plain list that lacks the interest column gets it with the first contact that has one.
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("liste.csv"), "Ad Soyad;Telefon\n").unwrap();
        let mut book =
            ContactBook::load(plain.path(), &ContactColumns { new_status: String::new(), ..cols }, "90").unwrap();
        book.add("0555 000 00 03", "Can Örnek", "", "", "").unwrap();
        book.add("0555 000 00 04", "Ece Örnek", "1+1", "", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(plain.path().join("liste.csv")).unwrap(),
            "Ad Soyad;Telefon;İlgi\nCan Örnek;+905550000003;\nEce Örnek;+905550000004;1+1\n"
        );
        assert!(!plain.path().join("notes.csv").exists(), "no note, nothing in notes.csv");
    }

    /// import note 4: a list without a phone column takes no new contact, and its file is left as it was.
    #[test]
    fn adding_without_a_phone_column_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        let original = "Ad Soyad;Proje;\r\nAyşe Örnek;Merkez;\r\n";
        std::fs::write(&path, original).unwrap();
        let cols = ContactColumns {
            file: "liste.csv".into(),
            phone: String::new(),
            name: "Ad Soyad".into(),
            status: "Durum".into(),
            new_status: "yeni".into(),
            ..ContactColumns::default()
        };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert!(book.add("0555 000 00 02", "Ali Örnek", "", "", "").is_err());
        let cols = ContactColumns { phone: "Telefon".into(), ..cols };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        assert!(book.add("0555 000 00 02", "Ali Örnek", "", "", "").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original, "no status column added, no row appended");
    }

    /// import note 6: a UTF-16 file is refused by the import's reader and by the book, and never written.
    #[test]
    fn a_utf16_file_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        let mut bytes = b"\xFF\xFE".to_vec();
        bytes.extend("phone\tname\r\n0555 000 00 01\tAyşe Örnek\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&path, &bytes).unwrap();
        let e = read_table(&path).unwrap_err();
        assert!(e.chain().any(|c| c.is::<encoding::Utf16Text>()), "{e:#}");
        assert!(ContactBook::load(dir.path(), &ContactColumns::default(), "90").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    /// 0.3: a row wider than the header keeps its extra cell unnamed; a narrower row is padded to the new width.
    #[test]
    fn added_columns_never_take_over_unnamed_cells() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, "phone,name\n5321110001,Ali,eski not\n5321110002\n").unwrap();
        let cols = ContactColumns { next_step_date: "next_step_date".into(), ..ContactColumns::default() };
        let mut book = ContactBook::load(dir.path(), &cols, "90").unwrap();
        book.update(&ContactKey::Phone("5321110002".into()), &upd(&[("next_step_date", "2026-12-02")])).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "phone,name,,next_step_date\n5321110001,Ali,eski not,\n5321110002,,,2026-12-02\n"
        );
        assert_eq!(book.find("5321110001").unwrap().get("next_step_date"), "");
    }

    /// 0.3: adding a contact to a list without a status column adds it, so the new contact's status is kept.
    #[test]
    fn add_brings_the_status_column_along() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        std::fs::write(&path, "id;ad;telefon\r\nA1;Ayşe Örnek;0555 000 00 01\r\n").unwrap();
        let mut book = ContactBook::load(dir.path(), &id_columns(), "90").unwrap();
        let c = book.add("0555 000 00 02", "Ali Örnek", "", "", "").unwrap();
        assert_eq!(c.get("durum"), "yeni");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "id;ad;telefon;durum\r\nA1;Ayşe Örnek;0555 000 00 01;\r\nA2;Ali Örnek;+905550000002;yeni\r\n"
        );
        // Without a status to write, the file keeps its columns.
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("contacts.csv"), "ad;telefon\n").unwrap();
        let cols = ContactColumns { new_status: String::new(), id: String::new(), ..id_columns() };
        let mut book = ContactBook::load(plain.path(), &cols, "90").unwrap();
        book.add("0555 000 00 03", "Can Örnek", "", "", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(plain.path().join("contacts.csv")).unwrap(),
            "ad;telefon\nCan Örnek;+905550000003\n"
        );
    }

    /// The import preview reads a file the way the book does: BOM, `;`, Windows-1254, blank rows skipped.
    #[test]
    fn read_table_sees_what_the_book_sees() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, b"Ad Soyad;Telefon;Not\r\nAy\xFEe \xD6rnek;0555 000 00 01;\r\n;;\r\nAli;;x\r\n").unwrap();
        let t = read_table(&path).unwrap();
        assert_eq!(t.header, ["Ad Soyad", "Telefon", "Not"]);
        assert_eq!((t.delimiter, t.encoding), (b';', TextEncoding::Windows1254));
        assert_eq!(t.rows.len(), 2);
        assert_eq!((t.cell(0, 0), t.cell(1, 2), t.cell(5, 0)), ("Ayşe Örnek", "x", ""));
        let cols = ContactColumns {
            file: "liste.csv".into(),
            phone: "telefon".into(),
            name: "ad soyad".into(),
            ..Default::default()
        };
        assert_eq!(ContactBook::load(dir.path(), &cols, "90").unwrap().len(), t.rows.len());
        std::fs::write(&path, b"").unwrap();
        assert!(read_table(&path).unwrap().header.is_empty());
        assert!(read_table(&dir.path().join("yok.csv")).is_err());
    }

    /// 5.7: a refresh that cannot read the file keeps the contacts of the last good read and tries again later.
    #[cfg(windows)]
    #[test]
    fn a_failed_refresh_keeps_the_last_good_contacts() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        std::fs::write(&path, TURKISH).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        let mut text = TURKISH.to_string();
        text.push_str("3,Ali Örnek,0555 000 00 02,,,\n");
        std::fs::write(&path, &text).unwrap();
        let later = SystemTime::now() + Duration::from_secs(30);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        {
            // Excel holds the file without sharing it.
            let _held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
            assert!(book.refresh().is_err());
            assert_eq!(book.len(), 2, "the last good contacts stay");
            assert!(book.find("05321234567").is_some());
        }
        assert!(book.refresh().unwrap(), "read again once the file is free");
        assert_eq!(book.len(), 3);
    }

    /// core-store.0: in a CRLF file the reader starts each record at the LF before it. A quoted first field holding
    /// the delimiter must still be seen as one field, or the update shifts the columns and drops the phone.
    #[test]
    fn a_crlf_file_with_a_quoted_first_field_keeps_its_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        let original = "ad_soyad,telefon,durum\r\n\"Örnek, Ayşe\",0555 000 00 01,yeni\r\n\
                        \"Örnek, Ali\",0555 000 00 02,yeni\r\n";
        std::fs::write(&path, original).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        book.update(&ContactKey::Phone("0555 000 00 02".into()), &upd(&[("durum", "sıcak")])).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, original.replace("0555 000 00 02,yeni", "0555 000 00 02,sıcak"));
        // Patching the first column keeps the line break of the line before it.
        book.update(&ContactKey::Phone("0555 000 00 01".into()), &upd(&[("ad_soyad", "Örnek, Ayşe Nur")])).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let expected = "ad_soyad,telefon,durum\r\n\"Örnek, Ayşe Nur\",0555 000 00 01,yeni\r\n\
                        \"Örnek, Ali\",0555 000 00 02,sıcak\r\n";
        assert_eq!(text, expected);
        assert_eq!(book.find("0555 000 00 02").unwrap().get("durum"), "sıcak");
    }

    /// core-store.0: blank lines before a record (LF file) belong to the line before; the record is still edited in
    /// place with its quoting.
    #[test]
    fn blank_lines_before_a_record_are_kept_in_front_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("contacts.csv");
        let original = "name,phone,status\n\n\n\"Örnek, Ayşe\",0555 000 00 01,new\n";
        std::fs::write(&path, original).unwrap();
        let mut book = ContactBook::load(dir.path(), &ContactColumns::default(), "90").unwrap();
        book.update(&ContactKey::Phone("0555 000 00 01".into()), &upd(&[("status", "hot")])).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original.replace(",new", ",hot"));
    }

    /// core-store.7: adding a contact while Excel holds the file says so in plain words (FileBusy).
    #[cfg(windows)]
    #[test]
    fn adding_while_the_file_is_held_open_is_file_busy() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kisiler.csv");
        std::fs::write(&path, TURKISH).unwrap();
        let mut book = ContactBook::load(dir.path(), &turkish_columns(), "90").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).unwrap();
        let e = book.add("0555 000 00 09", "Ayşe Örnek", "", "", "").unwrap_err();
        assert!(super::super::FileBusy::find(&e).is_some(), "{e:#}");
        drop(held);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), TURKISH);
        book.add("0555 000 00 09", "Ayşe Örnek", "", "", "").unwrap();
    }
}
