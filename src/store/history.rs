//! Read-only external contact history (`[history]` in `config.toml`), for example the CSV another tool keeps of
//! WhatsApp messages and office visits. Muhatap never writes it.
//!
//! The file may be open or half written by its own program, so nothing here fails the list: rows that do not parse
//! are counted and skipped, and a read error becomes [`HistoryInfo::error`] (a warning in the list snapshot).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime};
use serde::{Deserialize, Serialize};

use crate::config::HistoryConfig;
use crate::followup::{Channel, ContactEvent, Dir, EventSource, is_courtesy_text, summary_text};
use crate::leads::{fold, parse_date};

/// State of the history source, for the list snapshot ("history: today 09:12") and a log line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryInfo {
    /// The file's modified time when it was read (`None`: missing or unreadable).
    pub modified: Option<DateTime<Local>>,
    /// Data rows skipped because a required cell did not parse.
    pub skipped_rows: usize,
    /// Technical detail of why nothing was read (English, for the log). The UI shows its own sentence instead.
    pub error: Option<String>,
    /// The file exists but its bytes could not be read (held open, being written): worth retrying in a few seconds.
    /// A parse or config error (a missing column, `history.contact` not set) is not; it waits until the file or the
    /// config changes, so a broken setup is not re-read and logged every few seconds.
    #[serde(default)]
    pub read_failed: bool,
}

/// One history row with the contact it names: a contact id or a phone number, matched in `Leads`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub contact: String,
    pub event: ContactEvent,
}

/// Everything read from the history file; `info` is `None` when no file is configured.
#[derive(Debug, Clone, Default)]
pub struct HistoryData {
    pub rows: Vec<HistoryEvent>,
    pub info: Option<HistoryInfo>,
}

/// The configured history file: absolute, or relative to the data folder. `None` when `file` is empty (off).
pub fn history_path(data_dir: &Path, cfg: &HistoryConfig) -> Option<PathBuf> {
    let file = cfg.file.trim();
    if file.is_empty() {
        return None;
    }
    let path = PathBuf::from(file);
    Some(if path.is_absolute() { path } else { data_dir.join(path) })
}

/// Reads the history file. Never fails: problems are in [`HistoryInfo`].
pub fn load_history(data_dir: &Path, cfg: &HistoryConfig) -> HistoryData {
    let Some(path) = history_path(data_dir, cfg) else { return HistoryData::default() };
    let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok().map(DateTime::<Local>::from);
    let failed = |error: String, read_failed: bool| {
        log::warn!("history file: {error}");
        let info = HistoryInfo { modified, skipped_rows: 0, error: Some(error), read_failed };
        HistoryData { rows: Vec::new(), info: Some(info) }
    };
    // `std::fs::read` opens with read, write and delete sharing, so a program holding the file open does not block us.
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => return failed(format!("reading {}: {e}", path.display()), true),
    };
    match parse(&decode(bytes), cfg) {
        Ok((rows, skipped_rows)) => {
            if skipped_rows > 0 {
                log::info!(
                    "history file {}: {skipped_rows} rows skipped (date, time or direction did not parse)",
                    path.display()
                );
            }
            HistoryData { rows, info: Some(HistoryInfo { modified, skipped_rows, error: None, read_failed: false }) }
        }
        Err(e) => failed(format!("{}: {e}", path.display()), false),
    }
}

/// The file's text as UTF-8. Turkish Excel saves a plain CSV in Windows-1254, which is decoded like the contacts
/// file. A UTF-8 file cut inside a character (its program is still writing it) stays UTF-8 without that partial
/// character, rather than having all its Turkish letters read as Windows-1254.
fn decode(bytes: Vec<u8>) -> Vec<u8> {
    match std::str::from_utf8(&bytes) {
        Ok(_) => bytes,
        Err(e) if e.error_len().is_none() && !bytes[..e.valid_up_to()].is_ascii() => {
            let mut bytes = bytes;
            bytes.truncate(e.valid_up_to());
            bytes
        }
        Err(_) => crate::store::encoding::to_utf8(bytes).0,
    }
}

/// The rows of a history CSV (UTF-8 text, optional BOM, `,` `;` or tab separated) and the number of skipped rows.
fn parse(bytes: &[u8], cfg: &HistoryConfig) -> Result<(Vec<HistoryEvent>, usize), String> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut reader =
        csv::ReaderBuilder::new().delimiter(delimiter(bytes)).flexible(true).has_headers(true).from_reader(bytes);
    let headers = reader.headers().map_err(|e| e.to_string())?.clone();
    let column = |name: &str| {
        let name = fold(name.trim());
        if name.is_empty() { None } else { headers.iter().position(|h| fold(h.trim()) == name) }
    };
    let required =
        [("contact", &cfg.contact), ("date", &cfg.date), ("channel", &cfg.channel), ("direction", &cfg.direction)];
    let missing: Vec<String> =
        required
            .iter()
            .filter(|(_, name)| column(name).is_none())
            .map(|(key, name)| {
                if name.trim().is_empty() { format!("history.{key} is not set") } else { format!("no column {name:?}") }
            })
            .collect();
    if !missing.is_empty() {
        return Err(missing.join(", "));
    }
    let [contact_i, date_i, channel_i, direction_i] = required.map(|(_, name)| column(name));
    let (time_i, result_i, summary_i) = (column(&cfg.time), column(&cfg.result), column(&cfg.summary));
    let ins: Vec<String> = cfg.in_values.iter().map(|v| fold(v.trim())).collect();
    let outs: Vec<String> = cfg.out_values.iter().map(|v| fold(v.trim())).collect();
    let unreached: Vec<String> = cfg.unreached_values.iter().map(|v| fold(v.trim())).collect();
    let courtesy_marks: Vec<String> =
        cfg.courtesy_values.iter().map(|v| fold(v.trim())).filter(|v| !v.is_empty()).collect();

    let mut rows = Vec::new();
    let mut skipped = 0;
    for row in reader.records() {
        let Ok(row) = row else {
            skipped += 1;
            continue;
        };
        let get = |i: Option<usize>| i.and_then(|i| row.get(i)).unwrap_or("").trim();
        if row.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let contact = get(contact_i);
        let dir_text = fold(get(direction_i));
        let dir = if ins.contains(&dir_text) {
            Some(Dir::In)
        } else if outs.contains(&dir_text) {
            Some(Dir::Out)
        } else {
            None
        };
        let (Some(at), Some(dir)) = (date_time(get(date_i), get(time_i)), dir) else {
            skipped += 1;
            continue;
        };
        if contact.is_empty() {
            skipped += 1;
            continue;
        }
        let (at, timed) = at;
        let channel = channel_of(get(channel_i));
        let result = get(result_i);
        let not_reached = !result.is_empty() && unreached.contains(&fold(result));
        // A thanks/emoji-only message from them: marked by the exporting program or recognised from its text.
        let text = get(summary_i);
        let folded_result = fold(result);
        let courtesy = (dir == Dir::In
            && matches!(channel, Channel::WhatsApp | Channel::Other)
            && (courtesy_marks.iter().any(|v| folded_result.contains(v.as_str())) || is_courtesy_text(text)))
        .then(|| if text.is_empty() { result } else { text }.to_string());
        let (two_way, attempt) = match (channel, dir) {
            (Channel::InPerson, _) => (true, false),
            (Channel::Phone, Dir::In) => (!not_reached, false),
            (Channel::Phone, Dir::Out) => (!not_reached, not_reached),
            (Channel::WhatsApp | Channel::Other, Dir::In) => (true, false),
            (Channel::WhatsApp | Channel::Other, Dir::Out) => (false, true),
        };
        rows.push(HistoryEvent {
            contact: contact.to_string(),
            event: ContactEvent {
                at,
                timed,
                channel,
                dir,
                two_way,
                attempt,
                summary: summary_text(result, get(summary_i)),
                source: EventSource::History,
                next_call: None,
                courtesy,
            },
        });
    }
    rows.sort_by_key(|r| r.event.at);
    Ok((rows, skipped))
}

/// The row's time: the date cell (ISO, `D.M.YYYY`, `D/M/YYYY`, optionally followed by a time) and the time cell
/// (`HH:MM[:SS]`). Without a time the row is placed at 12:00 and marked untimed. `None` when either does not parse.
fn date_time(date_cell: &str, time_cell: &str) -> Option<(NaiveDateTime, bool)> {
    let (date_part, inline_time) = match date_cell.split_once([' ', 'T']) {
        Some((d, t)) if parse_date(date_cell).is_none() => (d, t.trim()),
        _ => (date_cell, ""),
    };
    let date: NaiveDate = parse_date(date_part)?;
    let time_text = if time_cell.is_empty() { inline_time } else { time_cell };
    if time_text.is_empty() {
        return Some((date.and_time(NaiveTime::from_hms_opt(12, 0, 0)?), false));
    }
    let time = NaiveTime::parse_from_str(time_text, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(time_text, "%H:%M"))
        .ok()?;
    // Minute precision, like calls.csv.
    let time = NaiveTime::parse_from_str(&time.format("%H:%M").to_string(), "%H:%M").ok()?;
    Some((date.and_time(time), true))
}

/// The channel named in free text, case- and Turkish-letter-insensitive.
fn channel_of(text: &str) -> Channel {
    let text = fold(text);
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if has(&["whatsapp", "wp", "wa "]) || text == "wa" {
        Channel::WhatsApp
    } else if has(&["ofis", "office", "yuz yuze", "yuzyuze", "in person", "in-person", "ziyaret", "visit"]) {
        Channel::InPerson
    } else if has(&["tel", "phone", "call", "arama"]) {
        Channel::Phone
    } else {
        Channel::Other
    }
}

/// The separator of the header line: the most frequent of `,`, `;` and tab (`,` on a tie).
fn delimiter(bytes: &[u8]) -> u8 {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or(&[]);
    b",;\t".iter().copied().max_by_key(|d| (line.iter().filter(|b| *b == d).count(), *d == b',')).unwrap_or(b',')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(file: &str, contact: &str) -> HistoryConfig {
        HistoryConfig { file: file.into(), contact: contact.into(), ..Default::default() }
    }

    #[test]
    fn parses_formats_channels_and_skips_bad_rows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("history.csv"),
            "\u{feff}who,date,time,channel,direction,result,summary\n\
             A1,20.11.2026,09:12,WhatsApp,gelen,,Fiyat sordu\n\
             0555 000 00 01,21/11/2026,,Ofiste görüşme,giden,görüştük,\n\
             A2,bad,10:00,telefon,giden,cevapsız,\n\
             A3,2026-11-22,bad,telefon,giden,cevapsız,\n\
             A4,2026-11-22,10:00,telefon,sideways,,\n\
             ,2026-11-22,10:00,telefon,giden,,\n\
             ,,,,,,\n\
             A5,2026-11-23 14:30:59,,Telefon,GİDEN,Açılmadı,ikinci deneme\n\
             A6,2026-11-23,15:00,arama,incoming,missed,\n\
             A7,2026-11-24,16:00,e-posta,giden,,teklif gönderildi\n",
        )
        .unwrap();
        let data = load_history(dir.path(), &cfg("history.csv", "Who"));
        let info = data.info.clone().unwrap();
        assert_eq!((info.skipped_rows, info.error.clone()), (4, None), "{info:?}");
        assert!(info.modified.is_some());
        let rows = &data.rows;
        assert_eq!(rows.len(), 5);
        let flags = |i: usize| {
            let e = &rows[i].event;
            (e.channel, e.dir, e.two_way, e.attempt, e.timed)
        };
        assert_eq!(rows[0].contact, "A1");
        assert_eq!(flags(0), (Channel::WhatsApp, Dir::In, true, false, true));
        assert_eq!(rows[0].event.summary, "Fiyat sordu");
        assert_eq!(rows[0].event.at.format("%Y-%m-%d %H:%M").to_string(), "2026-11-20 09:12");
        assert_eq!(flags(1), (Channel::InPerson, Dir::Out, true, false, false));
        assert_eq!(rows[1].event.at.format("%H:%M").to_string(), "12:00");
        // An unreached outgoing phone row is our attempt; an unreached incoming one is a missed call.
        assert_eq!(flags(2), (Channel::Phone, Dir::Out, false, true, true));
        assert_eq!(rows[2].event.summary, "Açılmadı — ikinci deneme");
        assert_eq!(rows[2].event.at.format("%H:%M").to_string(), "14:30");
        assert_eq!(flags(3), (Channel::Phone, Dir::In, false, false, true));
        assert_eq!(flags(4), (Channel::Other, Dir::Out, false, true, true));
    }

    #[test]
    fn courtesy_values_mark_incoming_messages_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("h.csv"),
            "who,date,time,channel,direction,result,summary
             A1,2026-11-30,16:02,WhatsApp,gelen,1 mesaj (yalnız teşekkür/emoji),Sağ olun hocam
             A1,2026-11-30,16:00,WhatsApp,giden,1 mesaj (yalnız teşekkür/emoji),Tamam
             A2,2026-11-30,17:00,WhatsApp,gelen,3 mesaj,Fiyat sordu
             A3,2026-11-30,18:00,WhatsApp,gelen,1 mesaj,🙏🏻
             A4,2026-11-30,19:00,WhatsApp,gelen,1 mesaj,Tamamdır
",
        )
        .unwrap();
        let marks = |c: &HistoryConfig| -> Vec<(String, Dir, bool, Option<String>)> {
            let rows = load_history(dir.path(), c).rows;
            rows.iter().map(|r| (r.contact.clone(), r.event.dir, r.event.two_way, r.event.courtesy.clone())).collect()
        };
        let row = |who: &str, dir: Dir, two_way: bool, courtesy: Option<&str>| {
            (who.to_string(), dir, two_way, courtesy.map(str::to_string))
        };
        // Recognised from the text alone: the emoji; not "Sağ olun hocam" (other words) nor "Tamamdır".
        let mut c = cfg("h.csv", "who");
        let own = vec![
            row("A1", Dir::Out, false, None),
            row("A1", Dir::In, true, None),
            row("A2", Dir::In, true, None),
            row("A3", Dir::In, true, Some("🙏🏻")),
            row("A4", Dir::In, true, None),
        ];
        assert_eq!(marks(&c), own);
        // The exporter's mark also counts, on incoming rows only.
        c.courtesy_values = vec!["YALNIZ TEŞEKKÜR".into(), " ".into()];
        let mut marked = own.clone();
        marked[1].3 = Some("Sağ olun hocam".into());
        assert_eq!(marks(&c), marked);
    }

    #[test]
    fn semicolons_and_missing_columns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("h.csv"), "kisi;tarih;kanal;yon\nA1;20.11.2026;whatsapp;out\n").unwrap();
        let mut c = cfg("h.csv", "kisi");
        (c.date, c.channel, c.direction) = ("Tarih".into(), "kanal".into(), "yön".into());
        let data = load_history(dir.path(), &c);
        assert_eq!(data.rows.len(), 1, "{:?}", data.info);
        assert!(data.rows[0].event.attempt);

        c.direction = "direction".into();
        let data = load_history(dir.path(), &c);
        assert!(data.rows.is_empty());
        assert!(data.info.unwrap().error.unwrap().contains("\"direction\""));
        let data = load_history(dir.path(), &cfg("h.csv", ""));
        assert!(data.info.unwrap().error.unwrap().contains("history.contact is not set"));
    }

    #[test]
    fn turkish_excel_ansi_and_a_cut_utf8_file_are_read() {
        let dir = tempfile::tempdir().unwrap();
        // "Kişi;Tarih;Kanal;Yön" and "cevapsız" as Turkish Excel saves a plain CSV (Windows-1254).
        let ansi = b"Ki\xFEi;Tarih;Kanal;Y\xF6n;Sonu\xE7\nA1;20.11.2026;telefon;giden;cevaps\xFDz\n".to_vec();
        std::fs::write(dir.path().join("h.csv"), ansi).unwrap();
        let mut c = cfg("h.csv", "kişi");
        (c.date, c.channel, c.direction, c.result) = ("tarih".into(), "kanal".into(), "yön".into(), "sonuç".into());
        let data = load_history(dir.path(), &c);
        assert_eq!(data.info.as_ref().map(|i| (i.skipped_rows, i.error.clone())), Some((0, None)));
        assert_eq!(data.rows.len(), 1);
        assert!(data.rows[0].event.attempt, "the result is read as the unreached value");
        assert_eq!(data.rows[0].event.summary, "cevapsız");
        // A UTF-8 file whose last character is half written keeps its Turkish letters.
        let mut cut = "kişi;tarih;kanal;yön;sonuç\nA1;20.11.2026;telefon;giden;cevapsız\nA2;21.11.2026;tel;giden;ş"
            .as_bytes()
            .to_vec();
        cut.pop();
        std::fs::write(dir.path().join("h.csv"), cut).unwrap();
        let data = load_history(dir.path(), &c);
        assert_eq!(data.rows.len(), 2, "{:?}", data.info);
        assert_eq!(data.rows[0].event.summary, "cevapsız");
    }

    #[test]
    fn only_a_read_failure_is_worth_a_quick_retry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("h.csv"), "who,date,channel,direction\n").unwrap();
        let broken = load_history(dir.path(), &cfg("h.csv", "")).info.unwrap();
        assert!(broken.error.is_some() && !broken.read_failed, "{broken:?}");
        let fine = load_history(dir.path(), &cfg("h.csv", "who")).info.unwrap();
        assert!(fine.error.is_none() && !fine.read_failed);
        // A folder where the file should be cannot be read.
        std::fs::create_dir(dir.path().join("d.csv")).unwrap();
        let unreadable = load_history(dir.path(), &cfg("d.csv", "who")).info.unwrap();
        assert!(unreadable.error.is_some() && unreadable.read_failed, "{unreadable:?}");
    }

    #[test]
    fn off_or_unreadable_is_information_not_failure() {
        let dir = tempfile::tempdir().unwrap();
        let off = load_history(dir.path(), &HistoryConfig::default());
        assert!(off.rows.is_empty() && off.info.is_none());
        let data = load_history(dir.path(), &cfg("missing.csv", "id"));
        assert!(data.rows.is_empty());
        let info = data.info.unwrap();
        assert!(info.error.is_some() && info.modified.is_none());
        let abs = dir.path().join("x.csv");
        assert_eq!(history_path(Path::new("elsewhere"), &cfg(abs.to_str().unwrap(), "id")), Some(abs));
    }
}
