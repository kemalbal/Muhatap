//! `notes.csv`: free-text notes about a contact, appended by the CLI and other agents. Append-only, so it survives
//! sync conflicts that a rewritten file would not.
//!
//! Columns: `time,number,name,note,source`. A file the user saved from Excel (`;`, Windows-1254) is read and
//! appended to in its own separator and encoding; a time or number Excel rewrote reads back in Muhatap's form.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::calllog::{excel_number, excel_time, open_append, read_text, rows_reader};
use super::encoding;
use super::ends_with_newline;
use super::lock::{DEFAULT_SUFFIX, FileLock};
use crate::phone::number;

const LOCK_WAIT: Duration = Duration::from_secs(5);

/// One note. Column order is the CSV header order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// Local time, `YYYY-MM-DD HH:MM`.
    pub time: String,
    /// E.164.
    pub number: String,
    pub name: String,
    pub note: String,
    /// Who wrote it, e.g. "Muhatap CLI".
    #[serde(default)]
    pub source: String,
}

impl Note {
    /// The note as Muhatap wrote it, from a row Excel saved back (see `CallRecord::normalized`).
    fn normalized(mut self) -> Self {
        if let Some(t) = excel_time(&self.time) {
            self.time = t;
        }
        if let Some(n) = excel_number(&self.number) {
            self.number = n;
        }
        self
    }

    /// The note ready for a file in `encoding`: in Turkish ANSI the name and source, which Muhatap filled, get `?`
    /// for a character the file cannot hold; the note itself, which the user typed, stays strict.
    fn fitted(&self, encoding: encoding::TextEncoding) -> Self {
        let mut out = self.clone();
        for field in [&mut out.name, &mut out.source] {
            if let Some(fit) = encoding::fit(field, encoding) {
                *field = fit;
                log::info!("notes.csv is saved as Turkish ANSI: characters it cannot hold were written as '?'");
            }
        }
        out
    }
}

pub struct NoteLog {
    path: PathBuf,
}

impl NoteLog {
    pub fn open(dir: &Path) -> Self {
        Self { path: dir.join("notes.csv") }
    }

    /// Appends under the file lock, writing the header first if the file is new. A file held open by another program
    /// is [`super::FileBusy`]; a Turkish ANSI file gets `?` for a character of the name it cannot hold
    /// ([`Note::fitted`]).
    pub fn append(&self, note: &Note) -> Result<()> {
        let _lock = FileLock::acquire(&self.path, DEFAULT_SUFFIX, LOCK_WAIT)?;
        let mut file = open_append(&self.path)?;
        let is_new = file.metadata()?.len() == 0;
        if is_new {
            let mut writer = csv::WriterBuilder::new().from_writer(file);
            writer.serialize(note).context("writing note")?;
            writer.flush()?;
            return Ok(());
        }
        let (_, dialect) = read_text(&self.path)?;
        let mut line = Vec::new();
        {
            let mut writer =
                csv::WriterBuilder::new().delimiter(dialect.delimiter).has_headers(false).from_writer(&mut line);
            writer.serialize(note.fitted(dialect.encoding)).context("writing note")?;
            writer.flush()?;
        }
        if !ends_with_newline(&mut file)? {
            file.write_all(b"\n")?;
        }
        file.write_all(&encoding::encode_bytes(&line, dialect.encoding)?).context("writing note")?;
        Ok(())
    }

    /// Latest `n` notes for `number` (matched by number key), newest first.
    pub fn recent_for(&self, number: &str, default_cc: &str, n: usize) -> Result<Vec<Note>> {
        let wanted = number::key(number, default_cc);
        if wanted.is_empty() || !self.path.exists() {
            return Ok(Vec::new());
        }
        let (text, dialect) = read_text(&self.path)?;
        let mut reader = rows_reader(&text, dialect);
        let mut hits: Vec<Note> = reader
            .deserialize::<Note>()
            .filter_map(Result::ok)
            .map(Note::normalized)
            .filter(|r| number::key(&r.number, default_cc) == wanted)
            .collect();
        hits.reverse();
        hits.truncate(n);
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(time: &str, number: &str, text: &str) -> Note {
        Note {
            time: time.into(),
            number: number.into(),
            name: "Ali, \"Usta\"".into(),
            note: text.into(),
            source: "test".into(),
        }
    }

    #[test]
    fn append_and_read_back_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let log = NoteLog::open(dir.path());
        assert!(log.recent_for("+905321234567", "90", 5).unwrap().is_empty());
        log.append(&note("2026-11-01 10:00", "+905321234567", "first\nsecond line")).unwrap();
        log.append(&note("2026-11-02 10:00", "+905559998877", "other person")).unwrap();
        log.append(&note("2026-11-03 10:00", "+905321234567", "third")).unwrap();

        let text = std::fs::read_to_string(dir.path().join("notes.csv")).unwrap();
        assert!(text.starts_with("time,number,name,note,source\n"));
        assert_eq!(text.matches("time,number").count(), 1);

        let got = log.recent_for("0532 123 45 67", "90", 5).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].note, "third");
        assert_eq!(got[1].note, "first\nsecond line");
        assert_eq!(got[1].name, "Ali, \"Usta\"");
        assert_eq!(log.recent_for("0532 123 45 67", "90", 1).unwrap().len(), 1);
        assert!(!dir.path().join("notes.csv.lock").exists());
    }

    /// core-store.4: notes.csv saved by Turkish Excel (`;`, Windows-1254) is read and appended to as it is.
    #[test]
    fn a_file_saved_by_turkish_excel_keeps_its_dialect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.csv");
        let excel: &[u8] =
            b"time;number;name;note;source\r\n2026-11-01 10:00;+905550000001;Ay\xFEe \xD6rnek;ilk;cli\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = NoteLog::open(dir.path());
        let mut n = note("2026-11-02 10:00", "+905550000001", "ikinci; görüşme");
        n.name = "Ayşe Örnek".into();
        log.append(&n).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let tail: &[u8] = b"2026-11-02 10:00;+905550000001;Ay\xFEe \xD6rnek;\"ikinci; g\xF6r\xFC\xFEme\";test\n";
        assert_eq!(bytes, [excel, tail].concat());
        let got = log.recent_for("0555 000 00 01", "90", 5).unwrap();
        assert_eq!(got.iter().map(|n| n.note.as_str()).collect::<Vec<_>>(), ["ikinci; görüşme", "ilk"]);
        assert_eq!(got[1].name, "Ayşe Örnek");
    }

    /// core notes 5 and 7: in a Turkish ANSI notes.csv a name Muhatap filled gets `?` for what the file cannot hold,
    /// while a note the user typed with such a character is refused; a time and number Excel rewrote read back in
    /// Muhatap's form.
    #[test]
    fn a_turkish_ansi_file_takes_a_name_it_cannot_hold_and_excel_times_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.csv");
        let excel: &[u8] = b"time;number;name;note;source\r\n1.11.2026 10:00;905550000001;Ay\xFEe \xD6rnek;ilk;cli\r\n";
        std::fs::write(&path, excel).unwrap();
        let log = NoteLog::open(dir.path());
        let mut n = note("2026-11-02 10:00", "+905550000001", "ikinci");
        n.name = "Ahmet 🔧 Usta".into();
        log.append(&n).unwrap();
        let tail: &[u8] = b"2026-11-02 10:00;+905550000001;Ahmet ? Usta;ikinci;test\n";
        assert_eq!(std::fs::read(&path).unwrap(), [excel, tail].concat());
        assert!(log.append(&note("2026-11-03 10:00", "+905550000001", "tamam 👍")).is_err());
        let got = log.recent_for("0555 000 00 01", "90", 5).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!((got[1].time.as_str(), got[1].number.as_str()), ("2026-11-01 10:00", "+905550000001"));
    }
}
