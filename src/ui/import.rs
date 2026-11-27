//! "Listeyi içe aktar": brings the user's own lead list (a CSV saved from Excel) into Muhatap (audit 0.4).
//!
//! The file is picked with Windows' open dialog or dropped on the main window, and read with the store's own reader
//! ([`read_table`]: UTF-8 with or without BOM, Windows-1254, `,` or `;`), so the preview and the counts are what the
//! list will really get. The columns are guessed from Turkish and English header names and corrected with chips (no
//! drop-downs). Saving returns new `[contacts]` settings, which the app applies like a settings save, so the core
//! reloads the list. The file is used where it is: Muhatap adds its status, date, next step and interest columns to it
//! on its first write (`ContactBook::update`). The file is read on its own thread, so a big or wrong file never
//! freezes the window.
//!
//! OWNER: list lane (B2).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use eframe::egui;
use eframe::egui::{Context, Id, RichText, ScrollArea, Ui};

use super::i18n::t;
use super::theme::{self, ACCENT, GREEN, LINE, RED, WARN};
use crate::config::{Config, ContactColumns, UiLanguage};
use crate::leads::fold;
use crate::phone::number;
use crate::store::contacts::{Table, read_table};
use crate::store::encoding::Utf16Text;

/// Rows shown in the preview.
const PREVIEW_ROWS: usize = 3;
/// Extensions of a list file: dragging one over the window shows the drop veil. Excel workbooks count too, so the
/// dialog can say how to save a CSV; any other dropped file gets a plain "not a list".
const LIST_EXTENSIONS: [&str; 6] = ["csv", "txt", "tsv", "xlsx", "xls", "xlsm"];
/// A bigger file is refused before it is read: no contact list is this big, and reading one would take seconds and
/// several times its size in memory.
const MAX_LIST_BYTES: u64 = 50 * 1024 * 1024;

/// A Muhatap field that a column of the user's file can be mapped to, in the order the dialog shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Phone,
    Name,
    Status,
    Date,
    Notes,
    Interest,
    NextStep,
    Id,
}

const FIELDS: usize = 8;

impl Field {
    pub const ALL: [Field; FIELDS] = [
        Field::Phone,
        Field::Name,
        Field::Status,
        Field::Date,
        Field::Notes,
        Field::Interest,
        Field::NextStep,
        Field::Id,
    ];

    fn index(self) -> usize {
        self as usize
    }

    fn label_key(self) -> &'static str {
        match self {
            Field::Phone => "imp.f_phone",
            Field::Name => "imp.f_name",
            Field::Status => "imp.f_status",
            Field::Date => "imp.f_date",
            Field::Notes => "imp.f_notes",
            Field::Interest => "imp.f_interest",
            Field::NextStep => "imp.f_next_step",
            Field::Id => "imp.f_id",
        }
    }

    /// Whole headers (folded, punctuation read as spaces) that mean this field. The fields Muhatap writes into are
    /// taken only from these (see [`Field::matches_words`]), so each list holds the key word alone, its suffixed form
    /// and names that cannot mean anything else.
    fn headers(self) -> &'static [&'static str] {
        match self {
            Field::Phone => &[
                "telefon",
                "tel",
                "gsm",
                "cep",
                "cep tel",
                "cep telefonu",
                "telefon no",
                "telefon numarasi",
                "tel no",
                "numara",
                "phone",
                "phone number",
                "mobile",
                "mobile phone",
                "cell",
            ],
            Field::Name => &[
                "ad",
                "adi",
                "ad soyad",
                "ad soyadi",
                "adi soyadi",
                "isim",
                "isim soyisim",
                "musteri",
                "musteri adi",
                "kisi",
                "name",
                "full name",
                "contact",
                "contact name",
            ],
            Field::Status => {
                &["durum", "durumu", "status", "statu", "statusu", "asama", "asamasi", "stage", "musteri durumu"]
            }
            // Only the next call: never a bare "Tarih", "Arama tarihi" or "Son arama tarihi" (when the user last
            // called), which Muhatap would overwrite and read as overdue promises. Each English name has its Turkish
            // form too: a Turkish list's "Sonraki Adım Tarihi" holds the promised calls as "next step date" does.
            Field::Date => &[
                "sonraki tarih",
                "sonraki arama",
                "sonraki arama tarihi",
                "sonraki gorusme",
                "sonraki gorusme tarihi",
                "sonraki adim tarihi",
                "geri arama tarihi",
                "tekrar arama tarihi",
                "takip tarihi",
                "aranacak tarih",
                "aranacak tarihi",
                "randevu tarihi",
                "next date",
                "next call",
                "next call date",
                "next step date",
                "follow up date",
                "callback date",
            ],
            Field::Notes => &["not", "notlar", "notu", "aciklama", "yorum", "note", "notes", "comment", "comments"],
            Field::Interest => &["ilgi", "ilgi alani", "ilgilendigi", "talep", "talebi", "interest", "interests"],
            Field::NextStep => {
                &["sonraki adim", "yapilacak", "yapilacaklar", "yapilacak is", "next step", "next action"]
            }
            // Taken only when its values are unique (`Loaded::new`). No "kimlik": that is a national id number,
            // into which Muhatap would write the next number for an added contact.
            Field::Id => &["id", "no", "kod", "musteri no", "kayit no", "sira no", "code"],
        }
    }

    /// Whether a longer header means this field ("Cep telefonu", "Müşteri adı", "Görüşme notu"). A word of four
    /// letters or more also matches with a Turkish suffix ("telefonu", "notlari"); shorter ones only whole. The fields
    /// Muhatap writes into never match by a word: "Ödeme durumu", "İlgili kişi" or "Son arama tarihi" would lose
    /// their contents to the status, the interest chips or the next call date.
    fn matches_words(self, header: &str) -> bool {
        let words: Vec<&str> = header.split(' ').collect();
        let has =
            |list: &[&str]| words.iter().any(|w| list.iter().any(|s| w == s || (s.len() >= 4 && w.starts_with(s))));
        match self {
            Field::Phone => has(&["telefon", "tel", "gsm", "cep", "phone", "mobile"]),
            Field::Name => has(&["isim", "adi", "name"]),
            Field::Notes => has(&["not", "notlar", "notu", "note", "aciklama", "yorum", "comment"]),
            Field::Status | Field::Date | Field::Interest | Field::NextStep | Field::Id => false,
        }
    }

    /// Muhatap writes this field itself, so a file without it gets the column on the first save (0.3).
    fn added_by_muhatap(self) -> bool {
        matches!(self, Field::Status | Field::Date | Field::Interest | Field::NextStep)
    }

    /// Muhatap overwrites this column's cells (the list's form, an added contact's id), so the dialog says so.
    fn written_by_muhatap(self) -> bool {
        self.added_by_muhatap() || self == Field::Id
    }
}

/// A header the way the guesser compares it: Turkish letters folded, lower case, punctuation as single spaces
/// (`"Sonraki_Arama-TARİHİ"` → `"sonraki arama tarihi"`).
fn normalise(header: &str) -> String {
    let folded: String = fold(header).chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The column (index into `header`) guessed for each field of [`Field::ALL`]. Whole-header matches go first for every
/// field, then word matches; a column is used once.
pub fn guess(header: &[String]) -> [Option<usize>; FIELDS] {
    let norm: Vec<String> = header.iter().map(|h| normalise(h)).collect();
    let mut out = [None; FIELDS];
    let mut taken = vec![false; header.len()];
    for whole in [true, false] {
        for field in Field::ALL {
            if out[field.index()].is_some() {
                continue;
            }
            let hit = norm.iter().enumerate().position(|(i, h)| {
                !taken[i]
                    && !h.is_empty()
                    && first_of_its_name(header, i)
                    && if whole { field.headers().contains(&h.as_str()) } else { field.matches_words(h) }
            });
            if let Some(i) = hit {
                out[field.index()] = Some(i);
                taken[i] = true;
            }
        }
    }
    out
}

/// Header names compare like the store compares them (case and Turkish letters ignored).
fn same_name(a: &str, b: &str) -> bool {
    fold(a.trim()) == fold(b.trim())
}

/// Whether column `i` is the first one with its name: the store reads the first of equal headers, so only that one
/// can be mapped.
fn first_of_its_name(header: &[String], i: usize) -> bool {
    !header[..i].iter().any(|h| same_name(h, &header[i]))
}

/// Whether the guesser could take column `i` as the record no. by its header (a whole-header match, as for the
/// guess: the record no. never matches by a word).
fn is_id_header(header: &[String], i: usize) -> bool {
    first_of_its_name(header, i) && Field::Id.headers().contains(&normalise(&header[i]).as_str())
}

/// What the open dialog asks of the file picker (it runs on its own thread).
pub struct Pick {
    pub title: String,
    /// Name of the CSV filter in the dialog.
    pub filter: String,
    /// Folder the dialog starts in.
    pub folder: Option<PathBuf>,
}

/// Shows a file picker and returns the chosen file; tests and the preview substitute their own.
pub type PickFn = fn(Pick) -> Option<PathBuf>;

/// Windows' own open dialog, for CSV files.
pub fn pick_csv(pick: Pick) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let mut dialog = rfd::FileDialog::new().set_title(pick.title).add_filter(pick.filter, &["csv", "txt"]);
        if let Some(folder) = pick.folder.filter(|f| f.is_dir()) {
            dialog = dialog.set_directory(folder);
        }
        dialog.pick_file()
    }
    #[cfg(not(windows))]
    {
        let _ = pick;
        None
    }
}

/// What the dialog needs from the app.
pub struct ImportEnv<'a> {
    pub lang: UiLanguage,
    /// The settings in use: the result keeps their other contact settings, and their file is "the list in use".
    pub config: &'a Config,
    /// The data folder: a file inside it is saved by its name relative to it, one outside by its full path.
    pub data_dir: &'a Path,
    pub pick: PickFn,
}

impl ImportEnv<'_> {
    fn current_file(&self) -> PathBuf {
        self.data_dir.join(&self.config.contacts.file)
    }
}

/// A chosen file, what was read from it and the mapping being edited.
struct Loaded {
    path: PathBuf,
    table: Table,
    /// Column index per field of [`Field::ALL`].
    mapping: [Option<usize>; FIELDS],
    /// Columns shown on the list's rows as labelled values (`contacts.shown`).
    shown: Vec<bool>,
    /// Rows read, and rows without a phone number under the mapped phone column (all rows when it is not mapped).
    /// Counted again only when the phone column changes.
    counts: (usize, usize),
    /// The column of the last record no. pick that was refused, by the guess or by a chip, because a value is in more
    /// than one row: saves address a row by its id, so such a column is never mapped, and the dialog says why (also
    /// when another column stays mapped). The next record no. pick that is taken clears it.
    id_repeats: Option<usize>,
    /// The file is under the temp folder (dragged out of a zip, for example), where Windows may delete it.
    in_temp: bool,
}

impl Loaded {
    fn new(path: PathBuf, table: Table) -> Self {
        let mut mapping = guess(&table.header);
        let mut id_repeats = None;
        if let Some(first) = mapping[Field::Id.index()]
            && !unique_values(&table, first)
        {
            // The guesser takes the first record no. header; a later one may be the real id ("No" holds door
            // numbers, "Müşteri No" the customer's), so the first free one with unique values is taken instead.
            let free = |c: usize| c != first && !mapping.contains(&Some(c));
            let next = (0..table.header.len())
                .filter(|&c| free(c) && is_id_header(&table.header, c))
                .find(|&c| unique_values(&table, c));
            mapping[Field::Id.index()] = next;
            if next.is_none() {
                id_repeats = Some(first);
            }
        }
        let mut shown = vec![false; table.header.len()];
        if let Some(c) = mapping[Field::Interest.index()] {
            shown[c] = true;
        }
        let counts = count(&table, mapping[Field::Phone.index()]);
        let in_temp = in_temp_folder(&path);
        Self { path, table, mapping, shown, counts, id_repeats, in_temp }
    }

    /// The field column `c` is mapped to.
    fn field_of(&self, c: usize) -> Option<Field> {
        Field::ALL.into_iter().find(|f| self.mapping[f.index()] == Some(c))
    }

    /// Maps `field` to `column` (or to nothing). A column belongs to one field, so it leaves any other field first.
    /// A column whose values repeat is not taken as the record no.
    fn assign(&mut self, field: Field, column: Option<usize>) {
        if field == Field::Id {
            if let Some(c) = column.filter(|&c| !unique_values(&self.table, c)) {
                self.id_repeats = Some(c);
                return;
            }
            self.id_repeats = None;
        }
        let phone = self.mapping[Field::Phone.index()];
        if let Some(c) = column {
            for m in &mut self.mapping {
                if *m == Some(c) {
                    *m = None;
                }
            }
            // A column now holding a Muhatap field is not shown again as an extra; the interest is shown.
            self.shown[c] = field == Field::Interest;
        }
        self.mapping[field.index()] = column;
        if self.mapping[Field::Phone.index()] != phone {
            self.counts = count(&self.table, self.mapping[Field::Phone.index()]);
        }
    }

    /// The header name mapped to `field`.
    fn column(&self, field: Field) -> Option<&str> {
        self.mapping[field.index()].map(|c| self.table.header[c].as_str())
    }

    /// Whether Save can work: a contact's row is found again by its number or its record no., so a name alone is
    /// not enough (every later save for such a contact would fail).
    fn ready(&self) -> bool {
        self.column(Field::Phone).is_some() || (self.column(Field::Name).is_some() && self.column(Field::Id).is_some())
    }

    /// The first non-empty value of column `c` in the preview rows.
    fn sample(&self, c: usize) -> Option<&str> {
        (0..self.table.rows.len().min(PREVIEW_ROWS)).map(|r| self.table.cell(r, c).trim()).find(|v| !v.is_empty())
    }

    /// The new `[contacts]` settings: the mapped columns, the file, and the old settings that still apply.
    fn columns(&self, env: &ImportEnv) -> Option<ContactColumns> {
        if !self.ready() {
            return None;
        }
        let header = &self.table.header;
        let present = |col: &str| !col.trim().is_empty() && header.iter().any(|h| same_name(h, col));
        let name = |f: Field| self.column(f).unwrap_or_default().to_string();
        // Muhatap's own columns are always mapped: to the file's column, or to the one Muhatap adds.
        let kept = |f: Field| self.column(f).map_or_else(|| new_column(env.lang, f, header), String::from);
        let mut c = env.config.contacts.clone();
        c.file = file_setting(&self.path, env.data_dir);
        c.phone = name(Field::Phone);
        c.name = name(Field::Name);
        c.notes = name(Field::Notes);
        c.id = name(Field::Id);
        c.status = kept(Field::Status);
        c.next_step_date = kept(Field::Date);
        c.interest = kept(Field::Interest);
        c.next_step = kept(Field::NextStep);
        c.shown = header.iter().zip(&self.shown).filter(|(_, on)| **on).map(|(h, _)| h.clone()).collect();
        // Settings that name columns of the old file are kept only where the new file has them.
        let phone = c.phone.clone();
        c.other_phones.retain(|p| present(p) && !same_name(p, &phone));
        for col in [&mut c.source, &mut c.permission, &mut c.close_reason] {
            if !present(col) {
                col.clear();
            }
        }
        Some(c)
    }
}

/// Rows read and rows without a phone number in column `phone` (every row when no column is mapped).
fn count(table: &Table, phone: Option<usize>) -> (usize, usize) {
    let n = table.rows.len();
    let missing = phone.map_or(n, |c| (0..n).filter(|&r| number::find_numbers(table.cell(r, c)).is_empty()).count());
    (n, missing)
}

/// Whether the non-empty values of column `c` are all different, as a record no.'s must be.
fn unique_values(table: &Table, c: usize) -> bool {
    let mut seen = HashSet::new();
    (0..table.rows.len()).map(|r| table.cell(r, c).trim()).filter(|v| !v.is_empty()).all(|v| seen.insert(v))
}

/// The name of the column Muhatap adds for `field` (status, date, interest or next step) to a file that lacks it.
/// It is in the guesser's list, so the next import finds it again; a file that already has a column of that name
/// gets a distinct one.
fn new_column(lang: UiLanguage, field: Field, header: &[String]) -> String {
    let key = match field {
        Field::Status => "imp.col_status",
        Field::Interest => "imp.col_interest",
        Field::NextStep => "imp.col_next_step",
        _ => "imp.col_date",
    };
    let base = t(lang, key);
    if header.iter().any(|h| same_name(h, base)) { format!("{base} (Muhatap)") } else { base.to_string() }
}

/// Whether `file` is in the temp folder (Explorer puts a file dragged out of a zip there), where Windows deletes it
/// sooner or later. Both paths are resolved first, so a short (8.3) temp path still matches.
fn in_temp_folder(file: &Path) -> bool {
    let temp = std::env::temp_dir();
    let resolved = std::fs::canonicalize(file).and_then(|f| Ok((f, std::fs::canonicalize(&temp)?)));
    relative_to(file, &temp).is_some() || resolved.is_ok_and(|(f, t)| relative_to(&f, &t).is_some())
}

/// The names (without the extension) of the files Muhatap keeps in the data folder itself: `calls.csv`,
/// `calls.pending.csv`, `calls.pending.more.csv`, `calls.unsaved.csv` (`store::calllog`), `notes.csv`
/// (`store::notes`), `personal.csv` (`store::personal`) and `quota.json` ([`crate::leads::QUOTA_FILE`]).
const OWN_STEMS: [&str; 7] =
    ["calls", "calls.pending", "calls.pending.more", "calls.unsaved", "notes", "personal", "quota"];

/// The names (without the extension, lower case) a list copied into the data folder must not take, even while no
/// such file exists yet: Muhatap's own files, and the contact and history files the settings name when they are in
/// that folder. Under one of those names Muhatap would append its call or note rows to the list, or read the copy
/// as its list or history after a cancel.
fn reserved_stems(config: &Config, data_dir: &Path) -> Vec<String> {
    let configured = [&config.contacts.file, &config.history.file]
        .into_iter()
        .filter(|f| !f.trim().is_empty())
        .filter_map(|f| relative_to(&data_dir.join(f.trim()), data_dir))
        .filter(|rest| rest.components().count() == 1)
        .filter_map(|rest| rest.file_stem().map(|s| s.to_string_lossy().into_owned()));
    OWN_STEMS.into_iter().map(String::from).chain(configured).map(|s| s.to_lowercase()).collect()
}

/// Copies `file` into `dir` under its own name, or `name-2.csv`, `name-3.csv`… when that is taken or its name
/// (without the extension) is one of `reserved` (lower case; see [`reserved_stems`]). Never `name (2)`, which reads
/// as a sync conflict. Returns the copy.
fn copy_into(file: &Path, dir: &Path, reserved: &[String]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = file.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut source = std::fs::File::open(file)?;
    let mut n = 1;
    loop {
        let name = if n == 1 { stem.clone() } else { format!("{stem}-{n}") };
        if reserved.contains(&name.to_lowercase()) {
            n += 1;
            continue;
        }
        let dest = dir.join(format!("{name}{ext}"));
        match std::fs::File::create_new(&dest) {
            Ok(mut out) => {
                let copied = std::io::copy(&mut source, &mut out).and_then(|_| out.sync_all());
                if let Err(e) = copied {
                    drop(out);
                    let _ = std::fs::remove_file(&dest);
                    return Err(e);
                }
                return Ok(dest);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// How `[contacts] file` names the chosen file: relative to the data folder when it is inside it (the folder can
/// then move, or sync to another computer, with the list), its full path otherwise.
fn file_setting(file: &Path, data_dir: &Path) -> String {
    relative_to(file, data_dir).unwrap_or_else(|| file.to_path_buf()).to_string_lossy().into_owned()
}

/// `file` relative to `dir`, when it is inside it. Windows paths compare without case.
fn relative_to(file: &Path, dir: &Path) -> Option<PathBuf> {
    let same = |a: &std::ffi::OsStr, b: &std::ffi::OsStr| {
        if cfg!(windows) { a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase() } else { a == b }
    };
    let mut rest = file.components();
    for d in dir.components().filter(|c| !matches!(c, std::path::Component::CurDir)) {
        if !same(rest.next()?.as_os_str(), d.as_os_str()) {
            return None;
        }
    }
    let rest: PathBuf = rest.collect();
    (!rest.as_os_str().is_empty()).then_some(rest)
}

/// The mapped columns in one line for Settings ("Numara: Telefon · Ad: Ad Soyad · …").
pub fn columns_line(lang: UiLanguage, c: &ContactColumns) -> String {
    let pairs = [
        (Field::Phone, &c.phone),
        (Field::Name, &c.name),
        (Field::Status, &c.status),
        (Field::Date, &c.next_step_date),
        (Field::Notes, &c.notes),
        (Field::Interest, &c.interest),
        (Field::NextStep, &c.next_step),
        (Field::Id, &c.id),
    ];
    let parts: Vec<String> = pairs
        .iter()
        .filter(|(_, col)| !col.trim().is_empty())
        .map(|(f, col)| format!("{}: {}", t(lang, f.label_key()), col.trim()))
        .collect();
    parts.join("  \u{b7}  ")
}

/// The file dropped on the window this frame: the first list file, or else the first file, so the dialog can say
/// why a file that is not a list cannot be imported.
pub fn dropped_file(ctx: &Context) -> Option<PathBuf> {
    ctx.input(|i| {
        let mut paths = i.raw.dropped_files.iter().filter_map(|f| f.path.clone());
        let first = paths.next()?;
        if is_list_file(&first) { Some(first) } else { Some(paths.find(|p| is_list_file(p)).unwrap_or(first)) }
    })
}

fn is_list_file(path: &Path) -> bool {
    LIST_EXTENSIONS.contains(&extension(path).as_str())
}

/// The file's extension in lower case ("" without one).
fn extension(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Whether a file dragged over the window is a list: only then does the veil promise an import.
fn hovers_a_list(files: &[egui::HoveredFile]) -> bool {
    files.iter().any(|f| f.path.as_deref().is_some_and(is_list_file))
}

/// While a list file is dragged over the window: a dark veil saying that dropping it imports it.
pub fn drop_overlay(ctx: &Context, lang: UiLanguage) {
    if !ctx.input(|i| hovers_a_list(&i.raw.hovered_files)) {
        return;
    }
    let rect = ctx.content_rect();
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("import-drop")));
    painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(190));
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        t(lang, "imp.drop"),
        egui::FontId::proportional(20.0),
        ACCENT,
    );
}

/// The import dialog (a modal over the main window).
#[derive(Default)]
pub struct ImportDialog {
    open: bool,
    loaded: Option<Loaded>,
    /// Why the chosen file cannot be used (an i18n key); the technical detail is in the log.
    error: Option<&'static str>,
    /// The field whose column chips are unfolded.
    editing: Option<Field>,
    /// Counts the times the dialog was opened or closed. The picker and the reader tag their answer with it, so an
    /// answer meant for a dialog that is gone (a file chosen in a forgotten open dialog) is ignored.
    generation: u64,
    /// The file picker runs on its own thread, so the window and the call cards keep painting meanwhile.
    picking: Option<Receiver<(u64, Option<PathBuf>)>>,
    /// A dropped file waiting for the next frame, which starts reading it.
    queued: Option<PathBuf>,
    /// The chosen file is read, parsed and counted on its own thread ("Okunuyor…").
    reading: Option<Receiver<(u64, Result<Loaded, &'static str>)>>,
}

impl ImportDialog {
    /// Opens the dialog, with `file` read from the next frame on when one was dropped on the window.
    pub fn open(&mut self, file: Option<PathBuf>) {
        self.reset();
        self.open = true;
        self.queued = file;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// A file is being read (the dialog shows "Okunuyor…").
    pub fn is_reading(&self) -> bool {
        self.queued.is_some() || self.reading.is_some()
    }

    fn close(&mut self) {
        self.reset();
        self.open = false;
    }

    /// Forgets the file, the picker and the reader of the dialog as it was.
    fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.loaded = None;
        self.editing = None;
        self.error = None;
        self.picking = None;
        self.queued = None;
        self.reading = None;
    }

    /// Starts reading `path` on its own thread ([`read_list`]); [`ImportDialog::poll_read`] takes the result.
    fn load(&mut self, ctx: &Context, path: PathBuf) {
        self.editing = None;
        self.loaded = None;
        self.error = None;
        let (tx, rx) = mpsc::channel();
        let (generation, ctx) = (self.generation, ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((generation, read_list(path)));
            ctx.request_repaint();
        });
        self.reading = Some(rx);
    }

    /// Takes the reader's result once it is there.
    fn poll_read(&mut self) {
        let Some(rx) = &self.reading else { return };
        match rx.try_recv() {
            Ok((generation, result)) => {
                self.reading = None;
                if generation == self.generation {
                    match result {
                        Ok(loaded) => self.loaded = Some(loaded),
                        Err(key) => self.error = Some(key),
                    }
                }
            }
            Err(TryRecvError::Disconnected) => {
                log::warn!("import: the reader thread stopped without an answer");
                self.reading = None;
                self.error = Some("imp.read_failed");
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    fn start_pick(&mut self, ctx: &Context, env: &ImportEnv) {
        let l = env.lang;
        let folder = self.loaded.as_ref().map_or_else(|| env.current_file(), |d| d.path.clone());
        let pick = Pick {
            title: t(l, "imp.title").to_string(),
            filter: t(l, "imp.filter").to_string(),
            folder: folder.parent().map(Path::to_path_buf),
        };
        let (tx, rx) = mpsc::channel();
        let (picker, generation, ctx) = (env.pick, self.generation, ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send((generation, picker(pick)));
            ctx.request_repaint();
        });
        self.picking = Some(rx);
    }

    /// Takes the picker's answer once it is there; an answer from before the dialog was last opened is ignored.
    fn poll_pick(&mut self, ctx: &Context) {
        let Some(rx) = &self.picking else { return };
        match rx.try_recv() {
            Ok((generation, picked)) => {
                self.picking = None;
                if let Some(path) = picked.filter(|_| generation == self.generation) {
                    self.load(ctx, path);
                }
            }
            Err(TryRecvError::Disconnected) => self.picking = None,
            Err(TryRecvError::Empty) => {}
        }
    }

    /// Copies a file from the temp folder into the data folder, never under the name of a file Muhatap uses there,
    /// and uses the copy.
    fn copy_to_data_folder(&mut self, env: &ImportEnv) {
        let data_dir = env.data_dir;
        let Some(loaded) = self.loaded.as_mut() else { return };
        match copy_into(&loaded.path, data_dir, &reserved_stems(env.config, data_dir)) {
            Ok(copy) => {
                log::info!("import: copied {} to {}", loaded.path.display(), copy.display());
                loaded.in_temp = in_temp_folder(&copy);
                loaded.path = copy;
                self.error = None;
            }
            Err(e) => {
                log::warn!("import: copying {} into {}: {e}", loaded.path.display(), data_dir.display());
                self.error = Some("imp.copy_failed");
            }
        }
    }

    /// Draws the dialog while it is open. Returns the new contact settings when the user saved.
    pub fn show(&mut self, ctx: &Context, env: &ImportEnv) -> Option<ContactColumns> {
        if !self.open {
            return None;
        }
        self.poll_pick(ctx);
        if let Some(path) = self.queued.take() {
            self.load(ctx, path);
        }
        self.poll_read();
        let screen = ctx.content_rect();
        let width = (screen.width() - 48.0).clamp(320.0, 660.0);
        let frame = egui::Frame::new()
            .fill(theme::BOX)
            .stroke(egui::Stroke::new(1.0_f32, LINE))
            .corner_radius(theme::radius())
            .inner_margin(egui::Margin::same(20));
        let mut result = None;
        // An area lays its content out in last frame's size, so a scroll area inside it could never grow (a file
        // chosen, a chip row unfolded): the height is set each frame, and the top anchor keeps that room on screen.
        let id = Id::new("import-dialog");
        let area = egui::Modal::default_area(id).anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 24.0));
        egui::Modal::new(id).area(area).frame(frame).show(ctx, |ui| {
            ui.set_width(width);
            ui.set_max_height((screen.height() - 48.0).max(200.0));
            ui.label(theme::bold(t(env.lang, "imp.title")).size(19.0));
            ui.add_space(6.0);
            // The counts and the buttons stay below the scrolled part, always in view; a solid scroll bar shows
            // that the mapping goes on below.
            ui.spacing_mut().scroll = egui::style::ScrollStyle::thin();
            ScrollArea::vertical().max_height((screen.height() - 212.0).max(160.0)).show(ui, |ui| {
                self.body(ui, env);
            });
            result = self.footer(ui, env);
        });
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if result.is_some() || (escape && self.editing.is_none()) {
            self.close();
        } else if escape {
            self.editing = None;
        }
        result
    }

    fn body(&mut self, ui: &mut Ui, env: &ImportEnv) {
        let l = env.lang;
        self.file_row(ui, env);
        if self.reading.is_some() || self.queued.is_some() {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                ui.label(t(l, "imp.reading"));
            });
        }
        if let Some(key) = self.error {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(t(l, key)).color(RED)).wrap());
        }
        if self.loaded.as_ref().is_some_and(|d| d.in_temp) {
            ui.add_space(4.0);
            ui.add(egui::Label::new(RichText::new(t(l, "imp.temp")).color(WARN)).wrap());
            if theme::button(ui, t(l, "imp.copy")).clicked() {
                self.copy_to_data_folder(env);
            }
        }
        if let Some(loaded) = self.loaded.as_mut() {
            ui.add_space(8.0);
            preview(ui, l, loaded);
            ui.add_space(8.0);
            mapping(ui, l, loaded, &mut self.editing);
            ui.add_space(8.0);
            ui.add(egui::Label::new(theme::hint(t(l, "imp.in_place"))).wrap());
        }
    }

    /// Save and Cancel. Returns the new contact settings when Save was clicked.
    fn footer(&mut self, ui: &mut Ui, env: &ImportEnv) -> Option<ContactColumns> {
        let l = env.lang;
        let mut saved = None;
        let mut cancel = false;
        ui.add_space(8.0);
        ui.separator();
        if let Some(loaded) = &self.loaded {
            summary(ui, l, loaded);
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let ready = self.loaded.as_ref().is_some_and(Loaded::ready);
            let save = egui::Button::new(theme::bold(t(l, "imp.save")).color(theme::ON_ACCENT)).fill(ACCENT);
            if self.loaded.is_some() && ui.add_enabled(ready, save).clicked() {
                saved = self.loaded.as_ref().and_then(|d| d.columns(env));
            }
            if theme::button(ui, t(l, "common.cancel")).clicked() {
                cancel = true;
            }
        });
        if cancel {
            self.close();
        }
        saved
    }

    /// The chosen file and the picker button; before a choice, how to get a CSV out of Excel.
    fn file_row(&mut self, ui: &mut Ui, env: &ImportEnv) {
        let l = env.lang;
        let picking = self.picking.is_some();
        let label = if picking {
            t(l, "imp.picking")
        } else if self.loaded.is_some() {
            t(l, "imp.pick_other")
        } else {
            t(l, "imp.pick")
        };
        match &self.loaded {
            None => {
                ui.add(egui::Label::new(t(l, "imp.intro")).wrap());
                ui.add_space(8.0);
                let button = egui::Button::new(theme::bold(label).color(theme::ON_ACCENT)).fill(ACCENT);
                if ui.add_enabled(!picking, button).clicked() {
                    self.start_pick(ui.ctx(), env);
                }
                ui.add_space(6.0);
                let current = env.current_file();
                ui.add(egui::Label::new(theme::hint(format!("{}: {}", t(l, "imp.in_use"), current.display()))).wrap());
            }
            Some(loaded) => {
                // The name says which file; the folder is secondary and may be cut.
                let path = loaded.path.display().to_string();
                let name = loaded.path.file_name().map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
                let folder = loaded.path.parent().map(|p| p.display().to_string()).unwrap_or_default();
                ui.horizontal(|ui| {
                    if ui.add_enabled(!picking, egui::Button::new(label)).clicked() {
                        self.start_pick(ui.ctx(), env);
                    }
                    ui.label(theme::bold(&name)).on_hover_text(&path);
                    ui.add(egui::Label::new(theme::hint(folder)).truncate()).on_hover_text(&path);
                });
            }
        }
    }
}

/// The header and the first rows of the file, the mapped columns marked with their field.
fn preview(ui: &mut Ui, l: UiLanguage, loaded: &Loaded) {
    ui.label(theme::hint(t(l, "imp.preview")));
    let table = &loaded.table;
    egui::Frame::new().fill(theme::BG).corner_radius(theme::radius()).inner_margin(egui::Margin::same(8)).show(
        ui,
        |ui| {
            ui.set_width(ui.available_width());
            ScrollArea::horizontal().id_salt("import-preview").show(ui, |ui| {
                egui::Grid::new("import-grid").spacing([16.0, 3.0]).show(ui, |ui| {
                    for (c, h) in table.header.iter().enumerate() {
                        let text = short(h, 18);
                        let mapped = loaded.field_of(c).is_some();
                        ui.label(if mapped { theme::bold(text).color(ACCENT) } else { theme::bold(text) })
                            .on_hover_text(h);
                    }
                    ui.end_row();
                    for c in 0..table.header.len() {
                        let f = loaded.field_of(c);
                        ui.label(theme::hint(
                            f.map(|f| format!("\u{2192} {}", t(l, f.label_key()))).unwrap_or_default(),
                        ));
                    }
                    ui.end_row();
                    for r in 0..table.rows.len().min(PREVIEW_ROWS) {
                        for c in 0..table.header.len() {
                            let cell = table.cell(r, c);
                            ui.label(short(cell, 18)).on_hover_text(cell);
                        }
                        ui.end_row();
                    }
                });
            });
        },
    );
}

/// The Muhatap fields in two columns, each with its column as a chip. A click on a chip unfolds the file's columns as
/// chips below the grid, plus "none" (for Muhatap's own fields: "new column", which Muhatap adds). Below the grid:
/// which of the file's columns Muhatap writes into, and why a record no. column was not taken.
fn mapping(ui: &mut Ui, l: UiLanguage, loaded: &mut Loaded, editing: &mut Option<Field>) {
    ui.label(theme::section(t(l, "imp.columns")));
    ui.add(egui::Label::new(theme::hint(t(l, "imp.columns_hint"))).wrap());
    ui.add_space(4.0);
    egui::Grid::new("import-fields").num_columns(4).spacing([10.0, 6.0]).show(ui, |ui| {
        for pair in Field::ALL.chunks(2) {
            for &field in pair {
                ui.label(t(l, field.label_key()));
                field_chip(ui, l, loaded, editing, field);
            }
            ui.end_row();
        }
    });
    let written: Vec<&str> =
        Field::ALL.into_iter().filter(|f| f.written_by_muhatap()).filter_map(|f| loaded.column(f)).collect();
    if !written.is_empty() {
        ui.add_space(4.0);
        let text = t(l, "imp.writes").replace("{columns}", &written.join(", "));
        ui.add(egui::Label::new(theme::hint(text)).wrap());
    }
    if let Some(c) = loaded.id_repeats {
        ui.add_space(4.0);
        let text = t(l, "imp.id_repeats").replace("{column}", loaded.table.header[c].trim());
        ui.add(egui::Label::new(RichText::new(text).color(WARN)).wrap());
    }
    if let Some(field) = *editing {
        column_chips(ui, l, loaded, editing, field);
    }
    shown_row(ui, l, loaded);
}

/// A field's column as a chip (amber when mapped); the tooltip has a value from the file, and says when Muhatap
/// writes into that column.
fn field_chip(ui: &mut Ui, l: UiLanguage, loaded: &Loaded, editing: &mut Option<Field>, field: Field) {
    let current = loaded.mapping[field.index()];
    let text = match current {
        Some(c) => short(&loaded.table.header[c], 24),
        None if field.added_by_muhatap() => {
            format!("{}: {}", t(l, "imp.new_column"), new_column(l, field, &loaded.table.header))
        }
        None => t(l, "imp.none").to_string(),
    };
    let first = match current {
        Some(c) => loaded.sample(c).map(|v| format!("{} {}", t(l, "imp.example"), short(v, 40))),
        None if field.added_by_muhatap() => Some(t(l, "imp.added_later").to_string()),
        None => None,
    };
    let writes = (current.is_some() && field.written_by_muhatap()).then(|| t(l, "imp.writes_chip"));
    let tip = [first.as_deref(), writes, Some(t(l, "imp.change"))].into_iter().flatten().collect::<Vec<_>>().join("\n");
    if theme::chip(ui, &text, current.is_some()).on_hover_text(tip).clicked() {
        *editing = if *editing == Some(field) { None } else { Some(field) };
    }
}

/// The file's columns as chips for `field`, and "none" (or "new column"); a pick folds them again.
fn column_chips(ui: &mut Ui, l: UiLanguage, loaded: &mut Loaded, editing: &mut Option<Field>, field: Field) {
    let current = loaded.mapping[field.index()];
    ui.add_space(6.0);
    ui.label(theme::hint(t(l, "imp.pick_for").replace("{field}", t(l, field.label_key()))));
    ui.horizontal_wrapped(|ui| {
        let mut picked = None;
        for (c, h) in loaded.table.header.iter().enumerate() {
            if h.is_empty() || !first_of_its_name(&loaded.table.header, c) {
                continue;
            }
            if theme::chip(ui, &short(h, 28), current == Some(c)).clicked() {
                picked = Some(c);
            }
        }
        let none = if field.added_by_muhatap() { t(l, "imp.new_column") } else { t(l, "imp.none_chip") };
        if theme::chip(ui, none, current.is_none()).clicked() {
            loaded.assign(field, None);
            *editing = None;
        }
        if picked.is_some() {
            loaded.assign(field, picked);
            *editing = None;
        }
    });
}

/// Extra columns (not holding another field) the list shows on each row as labelled values.
fn shown_row(ui: &mut Ui, l: UiLanguage, loaded: &mut Loaded) {
    let eligible: Vec<usize> = (0..loaded.table.header.len())
        .filter(|&c| !loaded.table.header[c].is_empty() && first_of_its_name(&loaded.table.header, c))
        .filter(|&c| loaded.field_of(c).is_none_or(|f| f == Field::Interest))
        .collect();
    if eligible.is_empty() {
        return;
    }
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(t(l, "imp.shown")).on_hover_text(t(l, "imp.shown_hint"));
        for c in eligible {
            let on = loaded.shown[c];
            if theme::chip(ui, &short(&loaded.table.header[c], 28), on).clicked() {
                loaded.shown[c] = !on;
            }
        }
    });
}

/// "312 kişi okundu, 4 satırda numara yok", and what is missing before Save can work.
fn summary(ui: &mut Ui, l: UiLanguage, loaded: &Loaded) {
    let (n, missing) = loaded.counts;
    let fill = |key: &str| t(l, key).replace("{n}", &n.to_string()).replace("{m}", &missing.to_string());
    let (text, color) = if loaded.column(Field::Phone).is_none() {
        (fill("imp.summary_no_phone"), WARN)
    } else if missing > 0 {
        (fill("imp.summary_missing"), WARN)
    } else {
        (fill("imp.summary"), GREEN)
    };
    ui.add(egui::Label::new(theme::bold(text).color(color)).wrap());
    if !loaded.ready() {
        // A name alone lists the contacts, but nothing could be saved for them: their row is found by number or id.
        let key = if loaded.column(Field::Name).is_some() { "imp.need_key" } else { "imp.need_one" };
        ui.add(egui::Label::new(RichText::new(t(l, key)).color(RED)).wrap());
    }
}

/// `text` cut to `max` characters with "…".
fn short(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('\u{2026}');
    out
}

/// Reads a chosen or dropped file the way the list will (on the reader thread) and guesses its columns; a file that
/// cannot be used gives the i18n key of a plain reason, with the detail in the log.
fn read_list(path: PathBuf) -> Result<Loaded, &'static str> {
    let ext = extension(&path);
    if matches!(ext.as_str(), "xlsx" | "xls" | "xlsm") {
        return Err("imp.excel");
    }
    if !is_list_file(&path) || path.is_dir() {
        log::info!("import: {} is not a list file", path.display());
        return Err("imp.not_list");
    }
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() > MAX_LIST_BYTES
    {
        log::info!("import: {} has {} bytes, more than a list can have", path.display(), meta.len());
        return Err("imp.too_big");
    }
    match read_table(&path) {
        Ok(table) if table.header.iter().all(String::is_empty) => Err("imp.no_header"),
        Ok(table) => Ok(Loaded::new(path, table)),
        Err(e) if e.chain().any(|c| c.is::<Utf16Text>()) => {
            log::info!("import: {e:#}");
            Err("imp.utf16")
        }
        Err(e) => {
            log::warn!("import: {e:#}");
            Err("imp.read_failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use eframe::egui::accesskit::Role;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;

    fn header(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    /// The guessed header name per field, `None` where nothing was guessed.
    fn guessed(names: &[&str]) -> Vec<Option<&'static str>> {
        let h = header(names);
        let leaked: &'static [String] = Box::leak(h.into_boxed_slice());
        guess(leaked).iter().map(|g| g.map(|i| leaked[i].as_str())).collect()
    }

    #[test]
    fn headers_are_guessed_in_turkish_and_english_whatever_the_case() {
        use Field::*;
        let at = |g: &[Option<&'static str>], f: Field| g[f.index()];
        let tr = guessed(&["AD SOYAD", "TELEFON", "DURUM", "SONRAKİ TARİH", "NOTLAR", "İLGİ", "ID", "Sonraki_Adım"]);
        assert_eq!(
            tr,
            [
                Some("TELEFON"),
                Some("AD SOYAD"),
                Some("DURUM"),
                Some("SONRAKİ TARİH"),
                Some("NOTLAR"),
                Some("İLGİ"),
                Some("Sonraki_Adım"),
                Some("ID")
            ]
        );
        let en = guessed(&["Full Name", "Mobile", "Status", "Next date", "Notes", "Interest", "Next step", "No"]);
        assert!(en.iter().all(Option::is_some), "{en:?}");
        // Turkish capitals and dotless i fold: İSİM = isim, ADI = adı.
        let g = guessed(&["İSİM", "Cep Telefonu", "Açıklama", "Kayıt Tarihi", "Posta Kodu"]);
        assert_eq!(
            (at(&g, Name), at(&g, Phone), at(&g, Notes)),
            (Some("İSİM"), Some("Cep Telefonu"), Some("Açıklama"))
        );
        assert_eq!((at(&g, Date), at(&g, Id)), (None, None), "a registration date is not the next call");
        let g = guessed(&["Telefon No", "ADI", "No", "Müşteri Adı Soyadı"]);
        assert_eq!((at(&g, Phone), at(&g, Name), at(&g, Id)), (Some("Telefon No"), Some("ADI"), Some("No")));
        let g = guessed(&["İş telefonu", "Sonraki arama tarihi", "Görüşme notu", "Telefon"]);
        assert_eq!(at(&g, Phone), Some("Telefon"), "a whole-header match beats a word match");
        assert_eq!((at(&g, Date), at(&g, Notes)), (Some("Sonraki arama tarihi"), Some("Görüşme notu")));
        assert!(guessed(&["Firma", "E-posta", "Adres"]).iter().all(Option::is_none));
        // Equal headers: only the first can be mapped (the store reads that one).
        assert_eq!(at(&guessed(&["Not", "not"]), Notes), Some("Not"));
    }

    /// import note 1: the fields Muhatap writes into come only from headers that clearly mean them. A last-call date
    /// is never the next call (it would read as overdue promises and be overwritten), and "Ödeme durumu" or "İlgili
    /// kişi" keep their contents.
    #[test]
    fn columns_muhatap_writes_into_are_guessed_only_from_clear_headers() {
        use Field::*;
        let at = |g: &[Option<&'static str>], f: Field| g[f.index()];
        let g = guessed(&["Ad Soyad", "Telefon", "Son Arama Tarihi"]);
        assert_eq!((at(&g, Name), at(&g, Phone), at(&g, Date)), (Some("Ad Soyad"), Some("Telefon"), None));
        for past in ["Tarih", "Arama Tarihi", "Son Takip Tarihi", "Sonraki Ödeme Tarihi", "Kayıt tarihi"] {
            assert_eq!(at(&guessed(&["Telefon", past]), Date), None, "{past}");
        }
        let g = guessed(&["Telefon", "Ödeme Durumu", "Kredi Durumu", "İlgili Kişi", "Proje Kodu"]);
        assert!([Status, Date, Interest, NextStep, Id].iter().all(|&f| at(&g, f).is_none()), "{g:?}");
        for next in ["Sonraki arama tarihi", "Takip Tarihi", "Randevu Tarihi", "Aranacak Tarih", "Follow-up date"] {
            assert_eq!(at(&guessed(&["Telefon", next]), Date), Some(next), "{next}");
        }
        // import check 4: the Turkish forms of "next step date" and "callback date" are the next call too.
        for next in ["Sonraki Adım Tarihi", "Geri Arama Tarihi", "Tekrar Arama Tarihi", "next_step_date"] {
            assert_eq!(at(&guessed(&["Telefon", next]), Date), Some(next), "{next}");
        }
        let g = guessed(&["Telefon", "Sonraki Adım", "Sonraki Adım Tarihi"]);
        assert_eq!((at(&g, NextStep), at(&g, Date)), (Some("Sonraki Adım"), Some("Sonraki Adım Tarihi")));
        let g = guessed(&["Telefon", "Durumu", "İlgi Alanı", "Yapılacak"]);
        assert_eq!(
            (at(&g, Status), at(&g, Interest), at(&g, NextStep)),
            (Some("Durumu"), Some("İlgi Alanı"), Some("Yapılacak"))
        );
        // The chip of such a column says that Muhatap writes into it.
        assert!(Status.written_by_muhatap() && Id.written_by_muhatap() && Interest.written_by_muhatap());
        assert!(!Phone.written_by_muhatap() && !Notes.written_by_muhatap() && !Name.written_by_muhatap());
    }

    /// import note 8: a copy never overwrites a file in the data folder, and its name never reads as a conflict copy.
    #[test]
    fn a_copy_takes_a_free_name() {
        let (from, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = from.path().join("liste.csv");
        std::fs::write(&file, "Ad;Telefon\n").unwrap();
        let dest = to.path().join("yeni");
        assert_eq!(copy_into(&file, &dest, &[]).unwrap(), dest.join("liste.csv"));
        assert_eq!(copy_into(&file, &dest, &[]).unwrap(), dest.join("liste-2.csv"));
        assert_eq!(copy_into(&file, &dest, &[]).unwrap(), dest.join("liste-3.csv"));
        assert!(copy_into(&from.path().join("yok.csv"), &dest, &[]).is_err());
    }

    /// import check 1: a list is never copied in under the name of a file Muhatap keeps in the data folder, or of the
    /// contact or history file the settings name there, even while that file does not exist yet: Muhatap would append
    /// its call or note rows to the list (or read it as its list after a cancel).
    #[test]
    fn a_copy_never_takes_the_name_of_a_muhatap_file() {
        let (from, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut config = Config::default();
        config.history.file = "gecmis.csv".into();
        let reserved = reserved_stems(&config, data.path());
        for (name, copy) in [
            ("calls.csv", "calls-2.csv"),
            ("calls.pending.csv", "calls.pending-2.csv"),
            ("calls.unsaved.csv", "calls.unsaved-2.csv"),
            ("Notes.CSV", "Notes-2.CSV"),
            ("personal.csv", "personal-2.csv"),
            ("quota.csv", "quota-2.csv"),
            ("contacts.csv", "contacts-2.csv"),
            ("gecmis.csv", "gecmis-2.csv"),
            ("liste.csv", "liste.csv"),
        ] {
            let file = from.path().join(name);
            std::fs::write(&file, "Ad;Telefon\n").unwrap();
            assert_eq!(copy_into(&file, data.path(), &reserved).unwrap(), data.path().join(copy), "{name}");
        }
        // The names are the store's own.
        let calls = crate::store::calllog::CallLog::open(data.path());
        let quota = PathBuf::from(crate::leads::QUOTA_FILE);
        for path in [calls.path().to_path_buf(), calls.pending_path(), calls.unsaved_path(), quota] {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            assert!(OWN_STEMS.contains(&stem.as_str()), "{stem}");
        }
        // A configured file elsewhere (a subfolder, another folder) leaves its name free; one inside does not.
        config.contacts.file = "listeler/musteri.csv".into();
        config.history.file = from.path().join("eski.csv").to_string_lossy().into_owned();
        let reserved = reserved_stems(&config, data.path());
        assert!(!reserved.iter().any(|s| s == "musteri" || s == "eski"), "{reserved:?}");
        config.contacts.file = data.path().join("Musteri.csv").to_string_lossy().into_owned();
        assert!(reserved_stems(&config, data.path()).contains(&"musteri".to_string()));

        // The dialog's button: a notes.csv dragged out of a zip into an empty data folder becomes notes-2.csv.
        let (zip, data) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let path = zip.path().join("notes.csv");
        std::fs::write(&path, "Ad Soyad;Telefon\nAyşe Örnek;0555 000 00 01\n").unwrap();
        let mut h = harness(data.path(), Some(path));
        h.get_by_label("Veri klasörüne kopyala").click();
        h.run_steps(2);
        assert!(data.path().join("notes-2.csv").exists() && !data.path().join("notes.csv").exists());
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert_eq!(h.state().saved.as_ref().unwrap().file, "notes-2.csv");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_inside_the_data_folder_is_saved_relative() {
        let data = Path::new(r"C:\Kullanici\Muhatap");
        assert_eq!(file_setting(Path::new(r"C:\Kullanici\Muhatap\liste.csv"), data), "liste.csv");
        assert_eq!(
            PathBuf::from(file_setting(Path::new(r"C:\Kullanici\Muhatap\eski\liste.csv"), data)),
            Path::new("eski").join("liste.csv")
        );
        let outside = Path::new(r"D:\Satis\liste.csv");
        assert_eq!(file_setting(outside, data), outside.to_string_lossy());
        assert_eq!(file_setting(Path::new(r"c:\kullanici\muhatap\liste.csv"), data), "liste.csv");
        assert!(relative_to(data, data).is_none());
    }

    #[test]
    fn counts_rows_and_rows_without_a_number() {
        let table = Table {
            header: header(&["ad", "tel"]),
            rows: vec![header(&["Ayşe Örnek", "0555 000 00 01"]), header(&["Ali Örnek", "-"]), header(&["Can"])],
            ..Table::default()
        };
        assert_eq!(count(&table, Some(1)), (3, 2));
        assert_eq!(count(&table, None), (3, 3));
    }

    #[test]
    fn every_import_key_used_in_the_sources_exists() {
        let re = regex::Regex::new(r#""(imp\.[a-z_.0-9]+)""#).unwrap();
        for src in [include_str!("import.rs"), include_str!("settings.rs"), include_str!("mod.rs")] {
            for cap in re.captures_iter(src) {
                for lang in [UiLanguage::Tr, UiLanguage::En] {
                    assert_ne!(t(lang, &cap[1]), &cap[1], "missing i18n key {}", &cap[1]);
                }
            }
        }
    }

    struct World {
        dialog: ImportDialog,
        config: Config,
        data_dir: PathBuf,
        saved: Option<ContactColumns>,
        fonts: bool,
    }

    fn no_picker(_: Pick) -> Option<PathBuf> {
        None
    }

    fn harness(data_dir: &Path, file: Option<PathBuf>) -> Harness<'static, World> {
        let mut dialog = ImportDialog::default();
        dialog.open(file);
        let w = World { dialog, config: Config::default(), data_dir: data_dir.into(), saved: None, fonts: false };
        let mut h = Harness::builder().with_size(egui::vec2(900.0, 1400.0)).build_state(
            |ctx, w: &mut World| {
                if !w.fonts {
                    theme::install_fonts(ctx);
                    theme::apply(ctx);
                    w.fonts = true;
                    ctx.request_repaint();
                    return;
                }
                egui::CentralPanel::default().show(ctx, |_| {});
                let env =
                    ImportEnv { lang: w.config.ui_language, config: &w.config, data_dir: &w.data_dir, pick: no_picker };
                if let Some(c) = w.dialog.show(ctx, &env) {
                    w.saved = Some(c);
                }
            },
            w,
        );
        settle(&mut h);
        h
    }

    /// Runs frames until the reader thread has answered (a few milliseconds for these files).
    fn settle(h: &mut Harness<'static, World>) {
        for _ in 0..1000 {
            h.run_steps(1);
            if !h.state().dialog.is_reading() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(!h.state().dialog.is_reading(), "the reader answers");
        h.run_steps(2);
    }

    /// Polls the dialog's reader until it has answered, without a window.
    fn wait_for_reader(dialog: &mut ImportDialog) {
        for _ in 0..1000 {
            dialog.poll_read();
            if dialog.reading.is_none() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        panic!("the reader did not answer");
    }

    const LIST: &str = "\u{feff}Müşteri;Cep Telefonu;Görüşme notu;Proje;Kayıt Tarihi\r\n\
        Ayşe Örnek;0555 000 00 01;fiyat sordu;Merkez;2026-11-01\r\n\
        Ali Örnek;;arayacak;Kule;2026-11-02\r\n\
        Can Örnek;0555 000 00 03;;Merkez;\r\n\
        Ece Örnek;0555 000 00 04;;;\r\n";

    /// Opening a file previews it, guesses the columns, takes a corrected column from a chip and saves the mapping.
    #[test]
    fn a_list_is_previewed_mapped_with_chips_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, LIST).unwrap();
        let mut h = harness(dir.path(), Some(path));
        h.get_by_label("4 kişi okundu, 1 satırda numara yok");
        assert!(h.query_all_by_label_contains("Ayşe Örnek").count() >= 1, "the preview shows the rows");
        // Muhatap's own columns are not in the file: it adds them ("Kayıt Tarihi" is not the next call).
        h.get_by_role_and_label(Role::Button, "Yeni sütun: Sonraki arama");
        h.get_by_role_and_label(Role::Button, "Yeni sütun: Durum");
        h.get_by_role_and_label(Role::Button, "Yeni sütun: Sonraki adım");
        // Interest: nothing guessed; unfold its chips and take "Proje".
        h.get_by_role_and_label(Role::Button, "Yeni sütun: İlgi").click();
        h.run_steps(2);
        // The first "Proje" chip is the unfolded one (the other is "show on the row" further down).
        h.get_all_by_role_and_label(Role::Button, "Proje").next().unwrap().click();
        h.run_steps(2);
        assert!(h.query_by_role_and_label(Role::Button, "Yeni sütun").is_none(), "the chips fold again");
        h.get_by_label("Muhatap bu sütunlara yazar: Proje");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        let saved = h.state().saved.clone().expect("saving returns the settings");
        assert_eq!(saved.file, "liste.csv", "inside the data folder: relative");
        assert_eq!(
            (saved.phone.as_str(), saved.name.as_str(), saved.notes.as_str(), saved.interest.as_str()),
            ("Cep Telefonu", "Müşteri", "Görüşme notu", "Proje")
        );
        assert_eq!(
            (saved.status.as_str(), saved.next_step_date.as_str(), saved.next_step.as_str()),
            ("Durum", "Sonraki arama", "Sonraki adım")
        );
        assert_eq!((saved.id.as_str(), saved.source.as_str()), ("", ""));
        assert_eq!(saved.shown, ["Proje"], "the interest is shown on the row");
        assert!(!h.state().dialog.is_open());
    }

    /// import note 2: without a next step or interest column in the file, Muhatap's own columns are mapped anyway
    /// (in the interface language), so the list's form can save them.
    #[test]
    fn muhatap_columns_are_mapped_in_the_interface_language() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, "Name;Phone;İlgi\nAyşe Örnek;0555 000 00 01;3+1\n").unwrap();
        let loaded = read_list(path).unwrap();
        let config = Config { ui_language: UiLanguage::En, ..Config::default() };
        let env = ImportEnv { lang: UiLanguage::En, config: &config, data_dir: dir.path(), pick: no_picker };
        let c = loaded.columns(&env).unwrap();
        assert_eq!((c.next_step.as_str(), c.interest.as_str()), ("Next step", "İlgi"));
        assert_eq!((c.status.as_str(), c.next_step_date.as_str()), ("Status", "Next call"));
    }

    /// Without a number or a name column there is nothing to list, and a name alone cannot be saved to (import note
    /// 4): Save stays off and says why until the number or a record no. column is chosen too.
    #[test]
    fn a_number_or_a_name_with_a_record_no_is_required() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, "Proje,Bütçe\nMerkez,3+1\n").unwrap();
        let mut h = harness(dir.path(), Some(path));
        h.get_by_label("Numara ya da ad sütunundan en az birini seç.");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert!(h.state().saved.is_none() && h.state().dialog.is_open());
        // A name alone: still not savable, and the dialog says why.
        h.get_all_by_role_and_label(Role::Button, "Seçilmedi").nth(1).expect("the name chip").click();
        h.run_steps(2);
        h.get_all_by_role_and_label(Role::Button, "Proje").next().unwrap().click();
        h.run_steps(2);
        h.get_by_label_contains("numarasından ya da kayıt numarasından bulur");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert!(h.state().saved.is_none(), "a name alone is not saved");
        // With a record no. it is.
        h.get_all_by_role_and_label(Role::Button, "Seçilmedi").nth(2).expect("the record no. chip").click();
        h.run_steps(2);
        h.get_all_by_role_and_label(Role::Button, "Bütçe").next().unwrap().click();
        h.run_steps(2);
        h.get_by_label("1 kişi okundu; numara sütunu seçilmedi, kişiler numarasız listelenir");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        let saved = h.state().saved.clone().expect("saved with a name and a record no.");
        assert_eq!((saved.name.as_str(), saved.id.as_str(), saved.phone.as_str()), ("Proje", "Bütçe", ""));
    }

    /// import note 3: a "No" column whose values repeat (door numbers) is not taken as the record no., by the guess
    /// or by a chip, and the dialog says why; unique values are.
    #[test]
    fn a_record_no_must_be_unique() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        let doors = "Ad Soyad;Telefon;Blok;No\nAyşe Örnek;0555 000 00 01;A;5\nAli Örnek;0555 000 00 02;B;5\n";
        std::fs::write(&path, doors).unwrap();
        let mut h = harness(dir.path(), Some(path.clone()));
        let why = "«No» sütununda aynı değer birden çok satırda var. Kayıt no her kişide farklı olmalı, bu yüzden \
                   seçilmedi.";
        h.get_by_label(why);
        // Picking it by hand is refused the same way.
        h.get_all_by_role_and_label(Role::Button, "Seçilmedi").nth(1).expect("the record no. chip").click();
        h.run_steps(2);
        h.get_all_by_role_and_label(Role::Button, "No").next().unwrap().click();
        h.run_steps(2);
        h.get_by_label(why);
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert_eq!(h.state().saved.as_ref().unwrap().id, "");

        std::fs::write(&path, "Ad Soyad;Telefon;No\nAyşe Örnek;0555 000 00 01;5\nAli Örnek;0555 000 00 02;\n").unwrap();
        let loaded = read_list(path).unwrap();
        assert_eq!((loaded.column(Field::Id), loaded.id_repeats), (Some("No"), None), "unique values (blanks aside)");
    }

    /// import checks 2 and 3: when the first record no. header repeats ("No" holds door numbers), a later unique one
    /// ("Müşteri No") is guessed; picking the repeating one by hand is refused and the dialog says why, although a
    /// record no. stays mapped.
    #[test]
    fn a_later_unique_record_no_is_guessed_and_a_refused_pick_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        let both = "Ad Soyad;Telefon;No;Kod\nAyşe Örnek;0555 000 00 01;5;K\nAli Örnek;0555 000 00 02;5;K\n";
        std::fs::write(&path, both).unwrap();
        let loaded = read_list(path.clone()).unwrap();
        assert_eq!((loaded.column(Field::Id), loaded.id_repeats), (None, Some(2)), "none unique: the first is named");
        let list = "Ad Soyad;Telefon;No;Müşteri No\nAyşe Örnek;0555 000 00 01;5;M-1\nAli Örnek;0555 000 00 02;5;M-2\n";
        std::fs::write(&path, list).unwrap();
        let loaded = read_list(path.clone()).unwrap();
        assert_eq!((loaded.column(Field::Id), loaded.id_repeats), (Some("Müşteri No"), None));

        let mut h = harness(dir.path(), Some(path));
        let why = "«No» sütununda aynı değer birden çok satırda var. Kayıt no her kişide farklı olmalı, bu yüzden \
                   seçilmedi.";
        assert!(h.query_by_label(why).is_none());
        h.get_by_role_and_label(Role::Button, "Müşteri No").click();
        h.run_steps(2);
        h.get_all_by_role_and_label(Role::Button, "No").next().unwrap().click();
        h.run_steps(2);
        h.get_by_label(why);
        // A pick that is taken clears it.
        h.get_by_role_and_label(Role::Button, "Müşteri No").click();
        h.run_steps(2);
        h.get_all_by_role_and_label(Role::Button, "Müşteri No").nth(1).expect("the unfolded chip").click();
        h.run_steps(2);
        assert!(h.query_by_label(why).is_none());
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert_eq!(h.state().saved.as_ref().unwrap().id, "Müşteri No");
    }

    /// import note 5: counting again happens only when the phone column changes.
    #[test]
    fn rows_are_counted_again_only_for_a_new_phone_column() {
        let table = Table {
            header: header(&["Ad", "Telefon", "Cep"]),
            rows: vec![header(&["Ayşe Örnek", "0555 000 00 01", ""]), header(&["Ali Örnek", "", "0555 000 00 02"])],
            ..Table::default()
        };
        let mut loaded = Loaded::new(PathBuf::from("liste.csv"), table);
        assert_eq!(loaded.counts, (2, 1));
        loaded.counts = (0, 0);
        loaded.assign(Field::Notes, Some(2));
        assert_eq!(loaded.counts, (0, 0), "another field: no recount");
        loaded.assign(Field::Phone, Some(2));
        assert_eq!(loaded.counts, (2, 1));
        loaded.counts = (0, 0);
        loaded.assign(Field::Name, Some(2));
        assert_eq!((loaded.column(Field::Phone), loaded.counts), (None, (2, 2)), "the phone column left: recount");
    }

    /// import notes 5, 6 and 10: files that are not lists get a plain reason, without being read in full.
    #[test]
    fn read_list_refuses_what_is_not_a_list() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let err = |path: PathBuf| read_list(path).err();
        assert_eq!(err(file("liste.xlsm", b"PK")), Some("imp.excel"));
        assert_eq!(err(file("teklif.pdf", b"%PDF-1.7")), Some("imp.not_list"));
        assert_eq!(err(file("liste.ods", b"PK")), Some("imp.not_list"));
        let folder = dir.path().join("klasor.csv");
        std::fs::create_dir(&folder).unwrap();
        assert_eq!(err(folder), Some("imp.not_list"));
        let mut unicode = b"\xFF\xFE".to_vec();
        unicode.extend("Ad Soyad\tTelefon\r\nAyşe Örnek\t0555 000 00 01\r\n".encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(err(file("liste.txt", &unicode)), Some("imp.utf16"));
        let big = file("buyuk.csv", b"");
        std::fs::File::options().write(true).open(&big).unwrap().set_len(MAX_LIST_BYTES + 1).unwrap();
        assert_eq!(err(big), Some("imp.too_big"));
        assert!(read_list(file("liste.tsv", b"Ad\tTelefon\nAyse\t0555 000 00 01\n")).is_ok());
    }

    /// An Excel workbook, an unreadable file or a file that is not a list gets a plain sentence, not an error dump.
    #[test]
    fn unusable_files_say_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let xlsx = dir.path().join("liste.xlsx");
        std::fs::write(&xlsx, b"PK").unwrap();
        let h = harness(dir.path(), Some(xlsx));
        h.get_by_label_contains("Bu bir Excel dosyası");
        let h = harness(dir.path(), Some(dir.path().join("yok.csv")));
        h.get_by_label_contains("Dosya okunamadı");
        let empty = dir.path().join("bos.csv");
        std::fs::write(&empty, "").unwrap();
        let h = harness(dir.path(), Some(empty));
        h.get_by_label_contains("sütun adları yok");
        let pdf = dir.path().join("teklif.pdf");
        std::fs::write(&pdf, b"%PDF-1.7").unwrap();
        let h = harness(dir.path(), Some(pdf));
        h.get_by_label_contains("Bu dosya bir kişi listesi değil");
        // Without a file: how to get one out of Excel, the picker, and the list in use.
        let h = harness(dir.path(), None);
        h.get_by_label("Dosya seç…");
        h.get_by_label_contains("Şu an kullanılan liste");
    }

    /// import note 5: the file is read on its own thread, started by the first frame after the drop; until it
    /// answers the dialog says "Okunuyor…".
    #[test]
    fn the_file_is_read_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("liste.csv");
        std::fs::write(&path, LIST).unwrap();
        let mut dialog = ImportDialog::default();
        dialog.open(Some(path));
        assert!(dialog.is_reading() && dialog.loaded.is_none());
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let config = Config::default();
        let env = ImportEnv { lang: UiLanguage::Tr, config: &config, data_dir: dir.path(), pick: no_picker };
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            dialog.show(ctx, &env);
        });
        assert!(dialog.queued.is_none(), "the frame handed the file to the reader");
        wait_for_reader(&mut dialog);
        assert_eq!(dialog.loaded.as_ref().map(|d| d.counts), Some((4, 1)));
    }

    /// import note 7: an answer from a picker that belongs to a dialog closed since is ignored, so a file dropped
    /// meanwhile stays.
    #[test]
    fn a_stale_pick_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (dropped, picked) = (dir.path().join("birakilan.csv"), dir.path().join("eski.csv"));
        std::fs::write(&dropped, "Ad;Telefon\nAyşe Örnek;0555 000 00 01\n").unwrap();
        std::fs::write(&picked, "Ad;Telefon\nAli Örnek;0555 000 00 02\n").unwrap();
        let ctx = Context::default();
        let mut dialog = ImportDialog::default();
        dialog.open(None);
        let old = dialog.generation;
        // The user cancels, forgets the open dialog of Windows and drops a file; then picks in the old dialog.
        dialog.close();
        dialog.open(Some(dropped.clone()));
        let path = dialog.queued.take().unwrap();
        dialog.load(&ctx, path);
        let (tx, rx) = mpsc::channel();
        tx.send((old, Some(picked))).unwrap();
        dialog.picking = Some(rx);
        dialog.poll_pick(&ctx);
        assert!(dialog.picking.is_none(), "the stale answer is taken and dropped");
        wait_for_reader(&mut dialog);
        assert_eq!(dialog.loaded.as_ref().map(|d| d.path.clone()), Some(dropped));
    }

    /// import note 8: a list in the temp folder (dragged out of a zip) is flagged, and the button copies it into the
    /// data folder under a name that is free there; the settings then name the copy.
    #[test]
    fn a_list_in_the_temp_folder_can_be_copied_to_the_data_folder() {
        assert!(in_temp_folder(&std::env::temp_dir().join("Temp1_liste.zip").join("liste.csv")));
        assert!(!in_temp_folder(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")));
        let zip = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = zip.path().join("liste.csv");
        std::fs::write(&path, "Ad Soyad;Telefon\nAyşe Örnek;0555 000 00 01\n").unwrap();
        std::fs::write(data.path().join("liste.csv"), "eski").unwrap();
        let mut h = harness(data.path(), Some(path.clone()));
        h.get_by_label_contains("Bu dosya geçici bir klasörde");
        h.get_by_label("Veri klasörüne kopyala").click();
        h.run_steps(2);
        let copy = data.path().join("liste-2.csv");
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&path).unwrap());
        assert_eq!(std::fs::read_to_string(data.path().join("liste.csv")).unwrap(), "eski", "nothing overwritten");
        h.get_by_label("Kaydet ve listeyi aç").click();
        h.run_steps(2);
        assert_eq!(h.state().saved.as_ref().unwrap().file, "liste-2.csv");
    }

    /// import note 10: the veil shows only for a list file, and a dropped file that is not a list still reaches the
    /// dialog (which says why), unless a list was dropped with it.
    #[test]
    fn only_list_files_are_offered_for_import() {
        let hovered = |name: &str| egui::HoveredFile { path: Some(PathBuf::from(name)), ..Default::default() };
        assert!(hovers_a_list(&[hovered("teklif.pdf"), hovered("Liste.CSV")]));
        assert!(hovers_a_list(&[hovered("liste.xlsm")]));
        assert!(!hovers_a_list(&[hovered("teklif.pdf")]) && !hovers_a_list(&[]));
        let drop = |names: &[&str]| {
            let ctx = Context::default();
            let dropped_files = names
                .iter()
                .map(|n| egui::DroppedFile { path: Some(PathBuf::from(n)), ..Default::default() })
                .collect();
            let mut found = None;
            let _ = ctx.run(egui::RawInput { dropped_files, ..Default::default() }, |ctx| found = dropped_file(ctx));
            found
        };
        assert_eq!(drop(&["teklif.pdf", "liste.csv"]), Some(PathBuf::from("liste.csv")));
        assert_eq!(drop(&["teklif.pdf"]), Some(PathBuf::from("teklif.pdf")));
        assert_eq!(drop(&[]), None);
    }

    #[test]
    fn the_settings_line_names_the_mapped_columns() {
        let c = ContactColumns { next_step_date: "next_step_date".into(), ..ContactColumns::default() };
        let line = columns_line(UiLanguage::Tr, &c);
        assert!(line.starts_with("Numara: phone  \u{b7}  Ad: name  \u{b7}  Durum: status"), "{line}");
        assert!(line.contains("Sonraki arama: next_step_date") && !line.contains("Kayıt no"), "{line}");
    }
}
