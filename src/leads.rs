//! The contact facade shared by the CLI, the control socket and the core runtime: one place that knows how to list,
//! resolve, show and change contacts, log notes, add contacts and build WhatsApp links.
//!
//! [`Leads`] sits over [`ContactBook`], [`CallLog`], [`NoteLog`] and the call archive folders. It never touches adb;
//! calling goes through the running app (see `control`).
//!
//! Resolution ([`Leads::resolve`]) is deliberately strict: an exact id, then a phone number, then a name
//! substring with Turkish folding. Anything that matches more than one contact is reported as such, and callers that
//! act on a contact (`set`, `note`, `call`) refuse to guess.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{Config, OutcomeEffect, UiLanguage};
use crate::followup::{
    Channel, ContactEvent, ContactFacts, DayQuota, Followup, FollowupRules, FollowupWithKey, Reason, Section,
    apply_quota, apply_stored_quota, dedup_events, status_or_first,
};
use crate::paths::Paths;
use crate::phone::number;
use crate::store::archive::{self, CallFolder};
use crate::store::{
    CallLog, CallRecord, Contact, ContactBook, ContactKey, Direction, HistoryEvent, HistoryInfo, Note, NoteLog,
    load_history,
};

/// Source column / note source written by this interface.
pub const SOURCE: &str = "Muhatap CLI";

/// Process exit codes shared by the CLI (documented in `docs/leads-and-agents.md`).
pub mod exit {
    pub const OK: i32 = 0;
    /// Any other failure: bad arguments, unreadable files.
    pub const ERROR: i32 = 1;
    pub const NOT_FOUND: i32 = 2;
    pub const AMBIGUOUS: i32 = 3;
    pub const APP_NOT_RUNNING: i32 = 4;
    pub const REFUSED: i32 = 5;
}

/// Why a facade call did not do what was asked.
#[derive(Debug, thiserror::Error)]
pub enum LeadsError {
    #[error("{0}")]
    NotFound(String),
    #[error("{} contacts match {query:?}", .candidates.len())]
    Ambiguous { query: String, candidates: Vec<ContactSummary> },
    #[error("{0}")]
    Refused(String),
    /// The Muhatap app must be running for this (it owns the phone connection).
    #[error("{0}")]
    AppNotRunning(String),
    #[error("{0:#}")]
    Other(#[from] anyhow::Error),
}

impl LeadsError {
    pub fn code(&self) -> i32 {
        match self {
            Self::NotFound(_) => exit::NOT_FOUND,
            Self::Ambiguous { .. } => exit::AMBIGUOUS,
            Self::Refused(_) => exit::REFUSED,
            Self::AppNotRunning(_) => exit::APP_NOT_RUNNING,
            Self::Other(_) => exit::ERROR,
        }
    }
}

type Result<T, E = LeadsError> = std::result::Result<T, E>;

fn other(msg: impl Into<String>) -> LeadsError {
    LeadsError::Other(anyhow::anyhow!(msg.into()))
}

/// The short view of a contact used in lists and candidate sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSummary {
    /// Value of the id column (empty when not mapped).
    pub id: String,
    pub name: String,
    /// E.164 of the first number in the phone column (the raw text when it is not a number).
    pub phone: String,
    pub status: String,
    pub next_step: String,
    pub next_step_date: String,
}

/// Outcome of resolving a query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "match", rename_all = "snake_case")]
pub enum Resolved {
    One { contact: ContactSummary },
    Many { contacts: Vec<ContactSummary> },
    None,
}

/// Which contacts `list` returns.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFilter {
    /// Status equal to this (case and Turkish-letter insensitive).
    #[serde(default)]
    pub status: Option<String>,
    /// Text found in any column or in the digits of any number.
    #[serde(default)]
    pub search: Option<String>,
    /// Only contacts due today by the follow-up rules (`Followup::due_today`), in work order.
    #[serde(default)]
    pub due: bool,
    /// Only one follow-up section, in work order: a [`Section`] name (`awaiting`, `promised`, `followup`, `stale`,
    /// `onhold`, `scheduled`, `not_due`, `closed`), `nonumber` (active contacts without a number) or `all`.
    #[serde(default)]
    pub section: Option<String>,
}

/// The values `--section` accepts.
pub const SECTION_FILTERS: [&str; 10] =
    ["awaiting", "promised", "followup", "stale", "onhold", "scheduled", "not_due", "closed", "nonumber", "all"];

/// The fields `set` may change; `None` leaves a field alone, `Some("")` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub next_step: Option<String>,
    /// ISO date `YYYY-MM-DD`.
    #[serde(default)]
    pub next_step_date: Option<String>,
    /// The interest column's cell, several values comma-separated (the list tab's interest chips).
    #[serde(default)]
    pub interest: Option<String>,
}

/// One call's archive folder with the files that exist in it (absolute paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveInfo {
    pub folder: String,
    /// Local start, `YYYY-MM-DD HH:MM:SS`.
    pub start: String,
    /// `pending`, `done`, `no-recording` or `failed: …`; empty when `call.json` is missing.
    pub state: String,
    pub audio: Option<String>,
    pub transcript: Option<String>,
    pub live: Option<String>,
    pub summary: Option<String>,
}

/// Everything known about one contact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Detail {
    pub contact: ContactSummary,
    /// Every non-empty column of the contact's row.
    pub fields: BTreeMap<String, String>,
    /// Recent calls, newest first.
    pub calls: Vec<CallRecord>,
    /// Recent notes, newest first.
    pub notes: Vec<Note>,
    /// Archive folders, newest first.
    pub archives: Vec<ArchiveInfo>,
    /// The follow-up rules' verdict today.
    #[serde(default)]
    pub followup: Followup,
    /// Every contact event (calls.csv and the history file, deduplicated), oldest first: the timeline, and the input
    /// for previewing what the rules will do after a new event (`followup::evaluate`).
    #[serde(default)]
    pub events: Vec<ContactEvent>,
}

/// A transcript read from an archive folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptOut {
    pub folder: String,
    pub start: String,
    /// `transcript` (after-call) or `live`.
    pub kind: String,
    pub path: String,
    pub text: String,
}

/// Result of `add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddOutcome {
    /// False when the number was already in the contacts (nothing was written).
    pub created: bool,
    pub contact: ContactSummary,
}

/// One contact in the list tab: its summary plus the folded text of every column and the digits of every number, so
/// the UI can filter without asking the core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRow {
    pub summary: ContactSummary,
    pub search: String,
    /// Exact key for the list commands (see `Leads::resolve_key`): `id:<id>` when the id column is mapped and this id
    /// is set and unique, else `tel:<E.164>` when the first number is set and unique, else `row:<index>:<first number
    /// or folded name>`.
    pub key: String,
    /// The next-step date as ISO `YYYY-MM-DD` (read from ISO, `D.M.YYYY` or `D/M/YYYY`); empty when unset.
    pub due: String,
    /// The next-step date cell is set but is not a readable date.
    pub due_unreadable: bool,
    /// Values of the `contacts.shown` columns, in order (empty cells included), for the list card.
    #[serde(default)]
    pub shown: Vec<String>,
    /// Section, reason, next date and last contact by the follow-up rules, after the daily stale quota.
    #[serde(default)]
    pub followup: Followup,
    /// The contact has at least one readable phone number.
    #[serde(default)]
    pub has_number: bool,
    /// The first WhatsApp ID (`…@lid`) in the contact's phone columns: WhatsApp gave it instead of the number. The
    /// WhatsApp button of a contact without a number then opens WhatsApp without a chat ([`Leads::whatsapp_url`]).
    #[serde(default)]
    pub whatsapp_id: String,
}

/// One contact as `muhatap list --json` and the control socket's `list` return it: the summary's fields plus the
/// list key, the ISO date and the follow-up verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListItem {
    #[serde(flatten)]
    pub contact: ContactSummary,
    pub key: String,
    /// The next-step date as ISO `YYYY-MM-DD`; empty when unset or unreadable.
    pub due: String,
    pub due_unreadable: bool,
    pub has_number: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub whatsapp_id: String,
    pub section: Section,
    pub due_today: bool,
    /// Picked by today's old-leads quota: due while still stale, done once worked today (`Followup::quota`).
    pub quota: bool,
    /// The reason in the UI language.
    pub reason: String,
    /// The reason as data (`{"kind": "silent", "days": 21, "step": 2}`).
    pub reason_data: Reason,
    /// When the contact comes up next by the rules.
    pub next_date: Option<String>,
    pub attempts: u32,
    pub last_contact: Option<LastContactItem>,
}

/// The latest contact event in [`ListItem`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LastContactItem {
    /// Local time `YYYY-MM-DD HH:MM` (12:00 when the history row had no time, then `timed` is false).
    pub at: String,
    pub timed: bool,
    /// `phone`, `whatsapp`, `in-person` or `other`.
    pub channel: &'static str,
    /// `in` (they contacted us) or `out`.
    pub direction: &'static str,
    pub two_way: bool,
    pub summary: String,
}

impl ListItem {
    pub fn new(row: &ListRow, lang: UiLanguage) -> Self {
        let f = &row.followup;
        Self {
            contact: row.summary.clone(),
            key: row.key.clone(),
            due: row.due.clone(),
            due_unreadable: row.due_unreadable,
            has_number: row.has_number,
            whatsapp_id: row.whatsapp_id.clone(),
            section: f.section,
            due_today: f.due_today,
            quota: f.quota,
            reason: f.reason_text(lang),
            reason_data: f.reason.clone(),
            next_date: f.next_date.map(|d| d.format("%Y-%m-%d").to_string()),
            attempts: f.attempts,
            last_contact: f.last_contact.as_ref().map(|l| LastContactItem {
                at: l.at.format("%Y-%m-%d %H:%M").to_string(),
                timed: l.timed,
                channel: l.channel.as_str(),
                direction: l.dir.as_str(),
                two_way: l.two_way,
                summary: l.summary.clone(),
            }),
        }
    }
}

/// A call the user placed by hand (for example without a phone), logged from the list tab or with `muhatap log`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualCall {
    pub reached: bool,
    pub outcome: String,
    pub note: String,
    /// Next call, ISO `YYYY-MM-DD`, or empty.
    pub next_call: String,
    /// New status for the contact, or empty to let the outcome's effect decide (or leave it as it is).
    pub status: String,
    /// `phone` (or empty), `whatsapp` or `in-person`; empty takes the outcome effect's channel.
    #[serde(default)]
    pub channel: String,
}

/// What [`Leads::log_call`] did: the call is in the log; `contact_error` says why the contact itself (status or
/// next-step date) could not be written, so no caller can claim "saved" for a write that did not happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggedCall {
    pub record: CallRecord,
    pub contact_error: Option<String>,
}

/// A correction of one call record (see [`Leads::fix_call`]). `None` keeps a field; `Some("")` clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFix {
    /// Only for a call logged by hand: for the phone's own calls this comes from its call log.
    #[serde(default)]
    pub reached: Option<bool>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// ISO `YYYY-MM-DD`.
    #[serde(default)]
    pub next_call: Option<String>,
    /// Remove the record instead (not for a call with an archive folder).
    #[serde(default)]
    pub delete: bool,
}

/// What [`Leads::fix_call`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedCall {
    /// The record as it is now; `None` when it was removed.
    pub record: Option<CallRecord>,
    /// The contact's next-step date had to follow the corrected date but could not be written.
    pub contact_error: Option<String>,
}

/// A call logged by hand (`log`, the list tab): outgoing, with no duration and no archive folder.
pub fn is_manual_call(r: &CallRecord) -> bool {
    r.direction == Direction::Outgoing && r.duration_sec.is_none() && r.archive.trim().is_empty()
}

/// A request over the control socket. The data variants are answered by [`Leads::handle`]; `Ping`, `Status` and
/// `Call` need the running app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Status,
    Call {
        number: String,
    },
    List {
        #[serde(flatten)]
        filter: ListFilter,
    },
    Find {
        query: String,
    },
    Show {
        query: String,
    },
    Set {
        query: String,
        patch: Patch,
    },
    Note {
        query: String,
        text: String,
    },
    Add {
        number: String,
        name: String,
        interest: String,
        note: String,
    },
}

/// What `status` reports about the running app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub version: String,
    pub pid: u32,
    /// `connected`, `searching`, `needs_adb` or `failed`.
    pub connection: String,
    /// `connected`, `disconnected` (a phone was paired before) or `not_configured` (no phone integration in use).
    pub phone_state: String,
    /// Phone address while connected.
    pub phone: Option<String>,
    /// `disabled`, `not_installed`, `starting`, `ready` or `failed`.
    pub engine: String,
    /// The newest open call card, if any.
    pub card: Option<CardInfo>,
    pub contacts: usize,
    /// `call`, `dial` or `off`.
    pub dial_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardInfo {
    pub number: String,
    /// `ringing`, `active` or `ended`.
    pub phase: String,
}

/// One response line: `data` on success, `message` (and optional candidates in `data`) on failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    /// Process exit code the CLI should use (0 when `ok`).
    pub code: i32,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Value,
}

impl Response {
    pub fn ok(data: impl Serialize) -> Self {
        Self {
            ok: true,
            code: exit::OK,
            message: String::new(),
            data: serde_json::to_value(data).unwrap_or(Value::Null),
        }
    }

    pub fn err(code: i32, message: impl Into<String>) -> Self {
        Self { ok: false, code, message: message.into(), data: Value::Null }
    }

    pub fn with_data(mut self, data: impl Serialize) -> Self {
        self.data = serde_json::to_value(data).unwrap_or(Value::Null);
        self
    }

    pub fn from_error(e: &LeadsError) -> Self {
        let resp = Self::err(e.code(), e.to_string());
        match e {
            LeadsError::Ambiguous { candidates, .. } => resp.with_data(json!({ "candidates": candidates })),
            _ => resp,
        }
    }
}

/// Sorts rows in work order: section (awaiting, promised, follow-up, stale, on hold, scheduled, not due, closed), then
/// `Followup::order`, then folded name, then key. The order `muhatap list --due` prints and the "Bugün" list uses.
pub fn sort_work_order(rows: &mut [ListRow]) {
    rows.sort_by(|a, b| {
        (a.followup.section, a.followup.order)
            .cmp(&(b.followup.section, b.followup.order))
            .then_with(|| fold(&a.summary.name).cmp(&fold(&b.summary.name)))
            .then_with(|| a.key.cmp(&b.key))
    });
}

/// Lower-cases and folds Turkish letters so that `İ I ı i` compare equal, as do `ç ğ ö ş ü` and their ASCII forms.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            'İ' | 'I' | 'ı' | 'i' => out.push('i'),
            'Ç' | 'ç' => out.push('c'),
            'Ğ' | 'ğ' => out.push('g'),
            'Ö' | 'ö' => out.push('o'),
            'Ş' | 'ş' => out.push('s'),
            'Ü' | 'ü' => out.push('u'),
            other => out.extend(other.to_lowercase()),
        }
    }
    out
}

/// A permission cell that means "do not contact": the opt-out value itself, or that value as the first word of the
/// cell ("ret", "RET - 12.11", "no, never"), case and Turkish letters ignored. A plain prefix is not enough, so with
/// the English "no" a "not asked" or "none" is not an opt-out. A value that ends in a separator ("x-") still
/// matches as a prefix.
fn is_opt_out(cell: &str, value: &str) -> bool {
    let (value, cell) = (fold(value.trim()), fold(cell.trim()));
    let word_end = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
    !value.is_empty()
        && cell
            .strip_prefix(value.as_str())
            .is_some_and(|rest| word_end(value.chars().last()) || word_end(rest.chars().next()))
}

/// The day's old-lead picks ([`DayQuota`]) in the data folder, shared by the app and the CLI.
pub const QUOTA_FILE: &str = "quota.json";

/// The stored picks; `None` when there are none yet or the file cannot be read (logged; the next save replaces it).
fn read_quota(path: &Path) -> Option<DayQuota> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("followup: reading {} failed: {e}", path.display());
            return None;
        }
    };
    serde_json::from_str(&text).map_err(|e| log::warn!("followup: {} is not readable: {e}", path.display())).ok()
}

/// Replaces the stored picks atomically, so the app and the CLI never read half a file.
fn write_quota(path: &Path, quota: &DayQuota) -> anyhow::Result<()> {
    crate::store::write_replace(path, &serde_json::to_vec_pretty(quota)?)
}

/// Reads a date written as `YYYY-MM-DD`, `D.M.YYYY` or `D/M/YYYY` (one- or two-digit day and month). The one date
/// parser of the list tab and the CLI, so both agree on what is a date. Writes stay ISO.
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    let num = |p: &str, max: usize| -> Option<u32> {
        if (1..=max).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) { p.parse().ok() } else { None }
    };
    let year = |p: &str| if p.len() == 4 { num(p, 4).and_then(|y| i32::try_from(y).ok()) } else { None };
    let s = s.trim();
    for sep in ['-', '.', '/'] {
        let parts: Vec<&str> = s.split(sep).collect();
        let [a, b, c] = parts.as_slice() else { continue };
        let (y, m, d) =
            if sep == '-' { (year(a)?, num(b, 2)?, num(c, 2)?) } else { (year(c)?, num(b, 2)?, num(a, 2)?) };
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    None
}

/// The error text of a key that no longer matches the list (the core translates it for the user).
pub const STALE_KEY: &str = "the list changed; select the contact again";
/// The call record to correct is no longer in `calls.csv` as it was read.
pub const STALE_CALL: &str = "the call record changed since it was read; reload and try again";
const NO_DATE_COLUMN: &str = "the next-step date column is not mapped; the date is only in the call log";
const NO_STATUS_COLUMN: &str = "the status column is not mapped; the status is not saved";

const NUMBER_SEPARATORS: &str = " +()-./";

/// Whether the text reads as a phone number rather than a name or id: digits with the usual separators.
pub fn looks_like_number(q: &str) -> bool {
    let q = q.trim();
    q.chars().all(|c| c.is_ascii_digit() || NUMBER_SEPARATORS.contains(c)) && number::digits(q).len() >= 7
}

/// A search text that may be (part of) a number: digits and separators only.
fn looks_like_number_part(s: &str) -> bool {
    let s = s.trim();
    s.chars().any(|c| c.is_ascii_digit()) && s.chars().all(|c| c.is_ascii_digit() || NUMBER_SEPARATORS.contains(c))
}

/// The link that opens the chat of a WhatsApp ID (`<digits>@lid`) in WhatsApp on the computer:
/// `whatsapp://chatOpen?lid=<id>`. WhatsApp for Windows makes the same link for the chats of its own taskbar jump
/// list; it is not documented, and it opened such a chat on 27.11.2026 (WhatsApp 2.2645.101.0). No public link opens
/// a chat by such an ID.
pub fn whatsapp_chat_url(jid: &str) -> String {
    format!("whatsapp://chatOpen?lid={}", percent_encode(jid))
}

/// `whatsapp://send?phone=<digits>[&text=<percent-encoded>]` for any spelling of a number.
pub fn whatsapp_url(number_text: &str, default_cc: &str, text: Option<&str>) -> Result<String> {
    let e164 = number::to_e164(number_text, default_cc)
        .ok_or_else(|| other(format!("not a phone number: {number_text:?}")))?;
    let mut url = format!("whatsapp://send?phone={}", number::digits(&e164));
    if let Some(text) = text.filter(|t| !t.is_empty()) {
        url.push_str("&text=");
        url.push_str(&percent_encode(text));
    }
    Ok(url)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Contact events by the key that names their contact, built once per [`Leads::open_in`]. Looked up by the contact's
/// identity (id, number keys) rather than its row index, so a refreshed contact book cannot shift them.
#[derive(Default)]
struct EventIndex {
    /// Number key -> calls.csv events and history rows that named this number.
    by_number: BTreeMap<String, Vec<ContactEvent>>,
    /// Lower-case contact id -> history rows that named this id.
    by_id: BTreeMap<String, Vec<ContactEvent>>,
}

impl EventIndex {
    fn build(calls: &[CallRecord], history: &[HistoryEvent], ids: &[String], cc: &str) -> Self {
        let mut index = Self::default();
        for call in calls {
            let key = number::key(&call.number, cc);
            if let (false, Some(event)) = (key.is_empty(), ContactEvent::from_call(call)) {
                index.by_number.entry(key).or_default().push(event);
            }
        }
        for row in history {
            let id = row.contact.trim().to_lowercase();
            if ids.contains(&id) {
                index.by_id.entry(id).or_default().push(row.event.clone());
                continue;
            }
            let key = number::key(&row.contact, cc);
            if !key.is_empty() {
                index.by_number.entry(key).or_default().push(row.event.clone());
            }
        }
        index
    }

    fn add_call(&mut self, call: &CallRecord, cc: &str) {
        let key = number::key(&call.number, cc);
        if let (false, Some(event)) = (key.is_empty(), ContactEvent::from_call(call)) {
            self.by_number.entry(key).or_default().push(event);
        }
    }

    /// Follows a record rewritten in place in `calls.csv`, so this `Leads` sees what the file now says.
    fn replace_call(&mut self, old: &CallRecord, new: &CallRecord, cc: &str) {
        let (Some(before), Some(after)) = (ContactEvent::from_call(old), ContactEvent::from_call(new)) else { return };
        let events = self.by_number.get_mut(&number::key(&old.number, cc));
        if let Some(event) = events.and_then(|events| events.iter_mut().find(|e| **e == before)) {
            *event = after;
        }
    }

    /// Every event of a contact with this id and these number keys, deduplicated, oldest first.
    fn of(&self, id: &str, keys: &[String]) -> Vec<ContactEvent> {
        let mut events: Vec<ContactEvent> = Vec::new();
        if !id.is_empty()
            && let Some(found) = self.by_id.get(id)
        {
            events.extend(found.iter().cloned());
        }
        for key in keys {
            events.extend(self.by_number.get(key).into_iter().flatten().cloned());
        }
        dedup_events(&mut events);
        events
    }
}

pub struct Leads {
    cfg: Config,
    data_dir: PathBuf,
    book: ContactBook,
    calls: CallLog,
    notes: NoteLog,
    events: EventIndex,
    history: Option<HistoryInfo>,
}

impl Leads {
    /// Opens the data folder of `cfg` (as the app would).
    pub fn open(cfg: &Config, paths: &Paths) -> Result<Self> {
        Self::open_in(cfg, &cfg.data_dir(paths))
    }

    /// Loads the contacts, `calls.csv` and the optional history file once. A history file that cannot be read is a
    /// warning in [`Leads::history_info`], never an error.
    pub fn open_in(cfg: &Config, data_dir: &Path) -> Result<Self> {
        let book = ContactBook::load(data_dir, &cfg.contacts.for_profile(&cfg.profile), &cfg.default_country_code)?;
        let calls = CallLog::open(data_dir);
        let call_rows = calls.records_since("")?;
        let history = load_history(data_dir, &cfg.history);
        let id_col = cfg.contacts.id.trim();
        let ids: Vec<String> = if id_col.is_empty() {
            Vec::new()
        } else {
            book.rows().iter().map(|c| c.get(id_col).trim().to_lowercase()).filter(|id| !id.is_empty()).collect()
        };
        let events = EventIndex::build(&call_rows, &history.rows, &ids, &cfg.default_country_code);
        Ok(Self {
            cfg: cfg.clone(),
            data_dir: data_dir.to_path_buf(),
            book,
            calls,
            notes: NoteLog::open(data_dir),
            events,
            history: history.info,
        })
    }

    pub fn contacts_count(&self) -> usize {
        self.book.len()
    }

    /// Sync-conflict copies of the contacts file (worth a warning to the user).
    pub fn conflict_copies(&self) -> Vec<PathBuf> {
        self.book.conflict_copies()
    }

    pub fn default_country_code(&self) -> &str {
        self.cc()
    }

    /// The interface language of the config (texts of follow-up reasons in CLI output).
    pub fn ui_language(&self) -> UiLanguage {
        self.cfg.ui_language
    }

    /// State of the external history file; `None` when none is configured.
    pub fn history_info(&self) -> Option<HistoryInfo> {
        self.history.clone()
    }

    // ---- reading -------------------------------------------------------------------------------------------

    fn cc(&self) -> &str {
        &self.cfg.default_country_code
    }

    fn numbers_of(&self, c: &Contact) -> Vec<String> {
        let cols = std::iter::once(&self.cfg.contacts.phone).chain(&self.cfg.contacts.other_phones);
        cols.flat_map(|col| number::find_numbers(c.get(col))).collect()
    }

    /// WhatsApp IDs (`…@lid`) in the contact's phone columns, in order ([`number::whatsapp_ids`]).
    fn whatsapp_ids_of(&self, c: &Contact) -> Vec<String> {
        let cols = std::iter::once(&self.cfg.contacts.phone).chain(&self.cfg.contacts.other_phones);
        cols.flat_map(|col| number::whatsapp_ids(c.get(col))).collect()
    }

    /// The contact's first WhatsApp ID (`…@lid`), if any.
    pub fn whatsapp_id(&self, c: &Contact) -> Option<String> {
        self.whatsapp_ids_of(c).into_iter().next()
    }

    /// The contact has no phone number but a WhatsApp ID: it is reached on WhatsApp only.
    pub fn whatsapp_hides_number(&self, c: &Contact) -> bool {
        self.keys_of(c).is_empty() && !self.whatsapp_ids_of(c).is_empty()
    }

    /// Distinct number keys of the contact's phone columns.
    fn keys_of(&self, c: &Contact) -> Vec<String> {
        let mut keys: Vec<String> = Vec::new();
        for n in self.numbers_of(c) {
            let k = number::key(&n, self.cc());
            if !k.is_empty() && !keys.contains(&k) {
                keys.push(k);
            }
        }
        keys
    }

    fn summary(&self, c: &Contact) -> ContactSummary {
        let cols = &self.cfg.contacts;
        let first = number::find_numbers(c.get(&cols.phone)).into_iter().next();
        let phone = match first.as_deref().and_then(|n| number::to_e164(n, self.cc())) {
            Some(e) => e,
            None => c.get(&cols.phone).trim().to_string(),
        };
        let col = |name: &str| if name.trim().is_empty() { String::new() } else { c.get(name).trim().to_string() };
        ContactSummary {
            id: col(&cols.id),
            name: self.book.name_of(c),
            phone,
            status: col(&cols.status),
            next_step: col(&cols.next_step),
            next_step_date: col(&cols.next_step_date),
        }
    }

    /// Contacts matching `filter`, in file order (with `due` or `section`: in work order). Uses today's date.
    pub fn list(&self, filter: &ListFilter) -> Result<Vec<ContactSummary>> {
        self.list_on(filter, Local::now().date_naive())
    }

    pub fn list_on(&self, filter: &ListFilter, today: NaiveDate) -> Result<Vec<ContactSummary>> {
        Ok(self.list_rows_on(filter, today)?.into_iter().map(|row| row.summary).collect())
    }

    /// [`Leads::list`] with the list key, ISO date and follow-up verdict of each contact (the CLI's `list --json`).
    pub fn list_items(&self, filter: &ListFilter) -> Result<Vec<ListItem>> {
        self.list_items_on(filter, Local::now().date_naive())
    }

    pub fn list_items_on(&self, filter: &ListFilter, today: NaiveDate) -> Result<Vec<ListItem>> {
        let lang = self.cfg.ui_language;
        Ok(self.list_rows_on(filter, today)?.iter().map(|row| ListItem::new(row, lang)).collect())
    }

    /// The list rows matching `filter`. File order, or work order (section, then `Followup::order`, then name) when
    /// `due` or a section is asked for. An unknown section is refused.
    pub fn list_rows_on(&self, filter: &ListFilter, today: NaiveDate) -> Result<Vec<ListRow>> {
        let status = filter.status.as_deref().map(|s| fold(s.trim())).filter(|s| !s.is_empty());
        let search = filter.search.as_deref().map(|s| fold(s.trim())).filter(|s| !s.is_empty());
        let search_digits = filter
            .search
            .as_deref()
            .filter(|s| looks_like_number_part(s))
            .map(number::digits)
            .filter(|d| !d.is_empty());
        let section = filter.section.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        if let Some(s) = section
            && !SECTION_FILTERS.contains(&s)
        {
            return Err(other(format!("unknown section {s:?}: use one of {}", SECTION_FILTERS.join(", "))));
        }
        let mut out = Vec::new();
        for row in self.rows_on(today) {
            if let Some(want) = &status
                && &fold(&row.summary.status) != want
            {
                continue;
            }
            if let Some(q) = &search {
                let hit = row.search.contains(q.as_str())
                    || search_digits.as_ref().is_some_and(|d| number::digits(&row.search).contains(d.as_str()));
                if !hit {
                    continue;
                }
            }
            if filter.due && !row.followup.due_today {
                continue;
            }
            let in_section = match section {
                None => true,
                Some("nonumber") => !row.has_number && row.followup.section != Section::Closed,
                Some(s) => row.followup.section.as_str() == s,
            };
            if in_section {
                out.push(row);
            }
        }
        if filter.due || section.is_some() {
            sort_work_order(&mut out);
        }
        Ok(out)
    }

    /// The exact list key of every row, in file order (see [`ListRow::key`]).
    fn row_keys(&self) -> Vec<String> {
        let book = self.book.rows();
        let id_col = self.cfg.contacts.id.trim();
        let id_of = |c: &Contact| if id_col.is_empty() { String::new() } else { c.get(id_col).trim().to_lowercase() };
        // How many rows carry each id, and each number key (any of a row's numbers).
        let mut ids: BTreeMap<String, usize> = BTreeMap::new();
        let mut tels: BTreeMap<String, usize> = BTreeMap::new();
        for c in book {
            let id = id_of(c);
            if !id.is_empty() {
                *ids.entry(id).or_default() += 1;
            }
            for k in self.keys_of(c) {
                *tels.entry(k).or_default() += 1;
            }
        }
        book.iter()
            .enumerate()
            .map(|(i, c)| {
                let id = id_of(c);
                let first = self.first_e164(c);
                if !id.is_empty() && ids.get(&id) == Some(&1) {
                    format!("id:{}", c.get(id_col).trim())
                } else if let Some(e) = first.as_ref().filter(|e| tels.get(&number::key(e, self.cc())) == Some(&1)) {
                    format!("tel:{e}")
                } else {
                    format!("row:{i}:{}", self.row_tail(c))
                }
            })
            .collect()
    }

    /// The permission column says "do not contact" (see [`is_opt_out`]).
    fn opted_out(&self, c: &Contact) -> bool {
        let column = self.cfg.contacts.permission.trim();
        !column.is_empty() && is_opt_out(c.get(column), &self.cfg.profile.opt_out_value)
    }

    /// Every event of the contact (its id and all its numbers), oldest first.
    fn events_of(&self, c: &Contact) -> Vec<ContactEvent> {
        let id_col = self.cfg.contacts.id.trim();
        let id = if id_col.is_empty() { String::new() } else { c.get(id_col).trim().to_lowercase() };
        self.events.of(&id, &self.keys_of(c))
    }

    /// The engine's verdict for one contact, before the daily quota (which needs the whole list).
    fn followup_item(&self, c: &Contact, key: String, rules: &FollowupRules, today: NaiveDate) -> FollowupWithKey {
        let summary = self.summary(c);
        let events = self.events_of(c);
        let facts = ContactFacts {
            status: &summary.status,
            next_date: parse_date(&summary.next_step_date),
            next_step: &summary.next_step,
            opted_out: self.opted_out(c),
            // Reached on WhatsApp only, it still comes up when it is due.
            has_number: !self.keys_of(c).is_empty() || self.whatsapp_hides_number(c),
            events: &events,
        };
        FollowupWithKey::new(key, &facts, rules, today)
    }

    /// Follow-up verdicts of every contact on `today`, in file order (aligned with [`Leads::rows_on`]), after the
    /// daily old-leads quota. The day's picks are kept in [`QUOTA_FILE`] in the data folder, so the list, the card and
    /// the CLI bring up the same old leads all day (see [`apply_quota`]); this writes the file when the picks change.
    /// A file that cannot be read or written costs only that stability (logged), never the list.
    ///
    /// A history file that exists but could not be read (held open or being written by its program) leaves its
    /// events out, so old leads it would show as worked look untouched: then only the stored picks are applied and
    /// nothing is saved ([`apply_stored_quota`]), and the next complete read (the app retries in a few seconds) makes
    /// the day's picks. A missing history file is not retried and does not hold the picks back.
    pub fn followups_on(&self, today: NaiveDate) -> Vec<Followup> {
        let rules = FollowupRules::from(&self.cfg.profile);
        let mut all: Vec<FollowupWithKey> = self
            .book
            .rows()
            .iter()
            .zip(self.row_keys())
            .map(|(c, key)| self.followup_item(c, key, &rules, today))
            .collect();
        let path = self.data_dir.join(QUOTA_FILE);
        let stored = read_quota(&path);
        let incomplete = self.history.as_ref().is_some_and(|h| h.read_failed && h.modified.is_some());
        if incomplete {
            apply_stored_quota(&mut all, &rules, today, stored.as_ref());
            return all.into_iter().map(|item| item.followup).collect();
        }
        let quota = apply_quota(&mut all, &rules, today, stored.as_ref());
        if stored.as_ref() != Some(&quota)
            && let Err(e) = write_quota(&path, &quota)
        {
            log::warn!("followup: saving the day's old-lead picks failed: {e:#}");
        }
        all.into_iter().map(|item| item.followup).collect()
    }

    /// The follow-up verdict of one contact on `today`. The quota depends on the whole list, so the whole list is
    /// evaluated; a contact that is no longer in the file is evaluated alone.
    pub fn followup_for(&self, c: &Contact, today: NaiveDate) -> Followup {
        match self.book.rows().iter().position(|row| row == c) {
            Some(i) => self.followups_on(today).swap_remove(i),
            None => self.followup_item(c, String::new(), &FollowupRules::from(&self.cfg.profile), today).followup,
        }
    }

    /// Every contact as a list row, in file order. `search` holds the folded text of all columns and the digits of
    /// every number (as written and as E.164), so the UI can filter locally. Uses today's date for the follow-ups.
    pub fn rows(&self) -> Vec<ListRow> {
        self.rows_on(Local::now().date_naive())
    }

    /// [`Leads::rows`] with "today" pinned (tests, and a list that must not change its date mid-build).
    pub fn rows_on(&self, today: NaiveDate) -> Vec<ListRow> {
        let book = self.book.rows();
        let keys = self.row_keys();
        let followups = self.followups_on(today);
        book.iter()
            .zip(keys)
            .zip(followups)
            .map(|((c, key), followup)| {
                let hay = c.fields.values().map(String::as_str).collect::<Vec<_>>().join(" ");
                let mut search = fold(&hay);
                for n in self.numbers_of(c) {
                    search.push(' ');
                    search.push_str(&number::digits(&n));
                    if let Some(e) = number::to_e164(&n, self.cc()) {
                        search.push(' ');
                        search.push_str(&number::digits(&e));
                    }
                }
                let summary = self.summary(c);
                let date_text = summary.next_step_date.trim();
                let date = parse_date(date_text);
                let shown = self.cfg.contacts.shown.iter().map(|col| c.get(col).trim().to_string()).collect();
                ListRow {
                    key,
                    due: date.map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default(),
                    due_unreadable: !date_text.is_empty() && date.is_none(),
                    has_number: !self.keys_of(c).is_empty(),
                    whatsapp_id: self.whatsapp_ids_of(c).into_iter().next().unwrap_or_default(),
                    followup,
                    summary,
                    search,
                    shown,
                }
            })
            .collect()
    }

    /// The first number of the contact as E.164.
    fn first_e164(&self, c: &Contact) -> Option<String> {
        self.numbers_of(c).into_iter().find_map(|n| number::to_e164(&n, self.cc()))
    }

    /// The number a call or note about the contact is recorded under: the first usable number of any phone column
    /// (the main one first). Records are matched to contacts by number, so a contact whose main phone cell is empty
    /// but who has another number still gets its logged calls and notes; the raw main cell is the last resort.
    fn record_number(&self, c: &Contact, summary: &ContactSummary) -> String {
        self.first_e164(c).unwrap_or_else(|| summary.phone.clone())
    }

    /// What follows the index in a `row:` key: the first number's E.164, else the folded name.
    fn row_tail(&self, c: &Contact) -> String {
        self.first_e164(c).unwrap_or_else(|| fold(&self.book.name_of(c)))
    }

    /// The contact a list key names, exactly: `id:<id>`, `tel:<E.164>` or `row:<index>:<number or folded name>` as
    /// built by [`Leads::rows`]. No fuzzy fallback: a key that no longer matches (the list changed, the row at that
    /// index is another contact now) is `NotFound`, and a key that names several rows is `Ambiguous`.
    pub fn resolve_key(&self, key: &str) -> Result<&Contact> {
        let stale = || LeadsError::NotFound(STALE_KEY.to_string());
        let rows = self.book.rows();
        let key = key.trim();
        let hits: Vec<usize> = if let Some(id) = key.strip_prefix("id:") {
            let id_col = self.cfg.contacts.id.trim();
            let id = id.trim();
            if id_col.is_empty() || id.is_empty() {
                return Err(stale());
            }
            (0..rows.len()).filter(|&i| rows[i].get(id_col).trim().eq_ignore_ascii_case(id)).collect()
        } else if let Some(tel) = key.strip_prefix("tel:") {
            let k = number::key(tel.trim(), self.cc());
            if k.is_empty() {
                return Err(stale());
            }
            (0..rows.len()).filter(|&i| self.keys_of(&rows[i]).contains(&k)).collect()
        } else if let Some(rest) = key.strip_prefix("row:") {
            let (index, tail) = rest.split_once(':').ok_or_else(stale)?;
            let i: usize = index.parse().map_err(|_| stale())?;
            match rows.get(i) {
                Some(c) if self.row_tail(c) == tail => vec![i],
                _ => Vec::new(),
            }
        } else {
            return Err(LeadsError::NotFound(format!("{key:?} is not a list key (id:..., tel:... or row:...)")));
        };
        match hits.as_slice() {
            [] => Err(stale()),
            [one] => Ok(&rows[*one]),
            many => Err(LeadsError::Ambiguous {
                query: key.to_string(),
                candidates: many.iter().map(|&i| self.summary(&rows[i])).collect(),
            }),
        }
    }

    /// Whether the text names a contact by list key (see [`Leads::resolve_key`]).
    fn is_key(q: &str) -> bool {
        let q = q.trim();
        ["id:", "tel:", "row:"].iter().any(|p| q.starts_with(p))
    }

    /// Whether the status column is mapped.
    pub fn has_status_column(&self) -> bool {
        !self.cfg.contacts.status.trim().is_empty()
    }

    /// Whether the next-step date column is mapped.
    pub fn has_date_column(&self) -> bool {
        !self.cfg.contacts.next_step_date.trim().is_empty()
    }

    /// The short view of one contact (see [`ContactSummary`]).
    pub fn summary_of(&self, c: &Contact) -> ContactSummary {
        self.summary(c)
    }

    /// Statuses with their counts: the profile's statuses first, in the profile's order (0 when unused), then the
    /// other statuses found in the file, most common first. Empty when the status column is not mapped.
    pub fn statuses(&self) -> Vec<(String, usize)> {
        let col = self.cfg.contacts.status.trim();
        if col.is_empty() {
            return Vec::new();
        }
        let mut in_use: Vec<(String, usize)> = Vec::new();
        for c in self.book.rows() {
            let v = c.get(col).trim();
            if v.is_empty() {
                continue;
            }
            match in_use.iter_mut().find(|(s, _)| fold(s) == fold(v)) {
                Some((_, n)) => *n += 1,
                None => in_use.push((v.to_string(), 1)),
            }
        }
        in_use.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let mut out: Vec<(String, usize)> = Vec::new();
        for s in self.cfg.profile.statuses.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if out.iter().any(|(o, _)| fold(o) == fold(s)) {
                continue;
            }
            let n = in_use.iter().find(|(u, _)| fold(u) == fold(s)).map_or(0, |(_, n)| *n);
            out.push((s.to_string(), n));
        }
        for (s, n) in in_use {
            if !out.iter().any(|(o, _)| fold(o) == fold(&s)) {
                out.push((s, n));
            }
        }
        out
    }

    /// Whether `status` is one of the profile's statuses.
    pub fn is_profile_status(&self, status: &str) -> bool {
        self.cfg.profile.statuses.iter().any(|s| fold(s.trim()) == fold(status.trim()))
    }

    /// The profile's effect for `outcome` (case and Turkish letters ignored), if any.
    pub fn outcome_effect(&self, outcome: &str) -> Option<OutcomeEffect> {
        self.cfg.profile.effect(outcome).cloned()
    }

    /// The outcome requires a next date (the form and `muhatap log` refuse it without one).
    pub fn outcome_needs_date(&self, outcome: &str) -> bool {
        self.cfg.profile.needs_date(outcome)
    }

    /// The status an outcome's effect moves a contact in `current` to, in the spelling to write. `None` keeps the
    /// status: the effect names none, `only_from` does not match, or the status is not a profile status (ignored
    /// with a log line, so a config typo never blocks a save). A blank `current` is the first profile status, as in
    /// the follow-up rules, so "Talked" moves a contact added without a status on.
    fn effect_status(&self, effect: &OutcomeEffect, outcome: &str, current: &str) -> Option<String> {
        let status = effect.status.trim();
        let from = fold(status_or_first(&self.cfg.profile.statuses, current).trim());
        let from_ok = effect.only_from.is_empty() || effect.only_from.iter().any(|s| fold(s.trim()) == from);
        if status.is_empty() || !from_ok {
            return None;
        }
        if !self.is_profile_status(status) {
            log::warn!(
                "profile effect of outcome {:?}: status {status:?} is not in the profile; ignored",
                outcome.trim()
            );
            return None;
        }
        self.canonical_status(status).ok().filter(|s| fold(s) != fold(current.trim()))
    }

    /// The close-reason and permission cells an effect writes, for the columns that are mapped.
    fn effect_cells(&self, effect: &OutcomeEffect) -> Vec<(String, String)> {
        let cols = &self.cfg.contacts;
        let mut cells = Vec::new();
        if !effect.close_reason.trim().is_empty() && !cols.close_reason.trim().is_empty() {
            cells.push((cols.close_reason.clone(), effect.close_reason.trim().to_string()));
        }
        let opt_out = self.cfg.profile.opt_out_value.trim();
        if effect.opt_out && !cols.permission.trim().is_empty() && !opt_out.is_empty() {
            cells.push((cols.permission.clone(), opt_out.to_string()));
        }
        cells
    }

    /// Writes `pairs` (status, date) plus the effect's optional `cells` in one update. When that fails and there were
    /// optional cells (a mapped column the file lacks), the main pairs are written alone; the failures are returned.
    fn write_contact(&mut self, c: &Contact, pairs: &[(String, String)], cells: &[(String, String)]) -> Vec<String> {
        if pairs.is_empty() && cells.is_empty() {
            return Vec::new();
        }
        let key = match self.key_of(c) {
            Ok(key) => key,
            Err(e) => return vec![e.to_string()],
        };
        let all: Vec<(String, String)> = pairs.iter().chain(cells).cloned().collect();
        let Err(e) = self.book.update(&key, &all) else { return Vec::new() };
        if cells.is_empty() || pairs.is_empty() {
            return vec![format!("{e:#}")];
        }
        let mut problems = vec![format!("{e:#}")];
        if let Err(e) = self.book.update(&key, pairs) {
            problems.push(format!("{e:#}"));
        }
        problems
    }

    /// Applies the contact side of `outcome`'s effect after a call card note was saved: the status change
    /// (respecting `only_from`), the close reason and the opt-out, for the columns that are mapped. Nothing happens
    /// for an outcome without an effect. The call is already in the log, so failures are returned as text, not
    /// raised.
    pub fn apply_outcome_effect(&mut self, c: &Contact, outcome: &str) -> Option<String> {
        let effect = self.outcome_effect(outcome)?;
        let c = self.fresh(c);
        let current = self.summary(&c).status;
        let mut pairs = Vec::new();
        if let Some(status) = self.effect_status(&effect, outcome, &current)
            && self.has_status_column()
        {
            pairs.push((self.cfg.contacts.status.clone(), status));
        }
        let cells = self.effect_cells(&effect);
        let problems = self.write_contact(&c, &pairs, &cells);
        (!problems.is_empty()).then(|| problems.join("; "))
    }

    /// The spelling to write for `status`: the profile's (or the file's) spelling of the same status. With a profile
    /// list, a status that is neither in the list nor in the file is refused, so a typo does not start a new status.
    fn canonical_status(&self, status: &str) -> Result<String> {
        let status = status.trim();
        if status.is_empty() {
            return Ok(String::new());
        }
        let known = self.statuses();
        if let Some((s, _)) = known.iter().find(|(s, _)| fold(s) == fold(status)) {
            return Ok(s.clone());
        }
        if self.cfg.profile.statuses.iter().all(|s| s.trim().is_empty()) {
            return Ok(status.to_string());
        }
        let list: Vec<&str> = known.iter().map(|(s, _)| s.as_str()).collect();
        Err(other(format!(
            "{status:?} is not a status of this profile; use one of: {} (more can be added in Settings > Profile)",
            list.join(", ")
        )))
    }

    /// Indices of the rows `query` names: exact id, else number, else folded name substring.
    fn matches(&self, query: &str) -> Vec<usize> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        let rows = self.book.rows();
        let id_col = self.cfg.contacts.id.trim();
        if !id_col.is_empty() {
            let hits: Vec<usize> =
                (0..rows.len()).filter(|&i| rows[i].get(id_col).trim().eq_ignore_ascii_case(q)).collect();
            if !hits.is_empty() {
                return hits;
            }
        }
        if looks_like_number(q) {
            let key = number::key(q, self.cc());
            return (0..rows.len()).filter(|&i| !key.is_empty() && self.keys_of(&rows[i]).contains(&key)).collect();
        }
        let wanted = fold(q);
        (0..rows.len()).filter(|&i| fold(&self.book.name_of(&rows[i])).contains(&wanted)).collect()
    }

    pub fn resolve(&self, query: &str) -> Resolved {
        if Self::is_key(query) {
            match self.resolve_key(query) {
                Ok(c) => return Resolved::One { contact: self.summary(c) },
                Err(LeadsError::Ambiguous { candidates, .. }) => return Resolved::Many { contacts: candidates },
                Err(_) => {}
            }
        }
        let hits = self.matches(query);
        let rows = self.book.rows();
        match hits.as_slice() {
            [] => Resolved::None,
            [one] => Resolved::One { contact: self.summary(&rows[*one]) },
            many => Resolved::Many { contacts: many.iter().map(|&i| self.summary(&rows[i])).collect() },
        }
    }

    /// The one contact `query` names, or `NotFound` / `Ambiguous`.
    /// A query starting with `id:`, `tel:` or `row:` is tried as an exact list key first, so agents can reuse the
    /// keys they read from the JSON.
    pub fn resolve_one(&self, query: &str) -> Result<&Contact> {
        let mut key_error = None;
        if Self::is_key(query) {
            match self.resolve_key(query) {
                Ok(c) => return Ok(c),
                Err(e @ LeadsError::Ambiguous { .. }) => return Err(e),
                Err(e) => key_error = Some(e),
            }
        }
        let hits = self.matches(query);
        let rows = self.book.rows();
        match hits.as_slice() {
            [] => {
                Err(key_error.unwrap_or_else(|| LeadsError::NotFound(format!("no contact matches {:?}", query.trim()))))
            }
            [one] => Ok(&rows[*one]),
            many => Err(LeadsError::Ambiguous {
                query: query.trim().to_string(),
                candidates: many.iter().map(|&i| self.summary(&rows[i])).collect(),
            }),
        }
    }

    /// `resolve_one` as a summary.
    pub fn resolve_summary(&self, query: &str) -> Result<ContactSummary> {
        self.resolve_one(query).map(|c| self.summary(c))
    }

    /// Calls of the contact (any of its numbers), newest first.
    pub fn calls_of(&self, c: &Contact, limit: usize) -> Result<Vec<CallRecord>> {
        let mut all = Vec::new();
        for n in self.keys_of(c) {
            all.extend(self.calls.recent_for(&n, self.cc(), limit)?);
        }
        all.sort_by(|a, b| b.time.cmp(&a.time));
        all.truncate(limit);
        Ok(all)
    }

    /// Archive folders of the contact's numbers, newest first.
    pub fn archives_of(&self, c: &Contact) -> Vec<(CallFolder, DateTime<Local>)> {
        let keys = self.keys_of(c);
        let since = Local::now() - chrono::Duration::days(36_500);
        let mut found: Vec<_> = archive::list_folders(&self.data_dir, since)
            .into_iter()
            .filter(|l| !l.digits.is_empty() && keys.contains(&number::key(&l.digits, self.cc())))
            .map(|l| (l.folder, l.start))
            .collect();
        found.reverse();
        found
    }

    pub fn detail(&self, c: &Contact) -> Result<Detail> {
        self.detail_on(c, Local::now().date_naive())
    }

    /// [`Leads::detail`] with "today" pinned for the follow-up verdict.
    pub fn detail_on(&self, c: &Contact, today: NaiveDate) -> Result<Detail> {
        let abs = |f: &CallFolder, name: &str| f.has(name).then(|| f.file(name).display().to_string());
        let archives = self
            .archives_of(c)
            .into_iter()
            .map(|(f, start)| ArchiveInfo {
                folder: f.path().display().to_string(),
                start: start.format("%Y-%m-%d %H:%M:%S").to_string(),
                state: f.read_meta().map(|m| String::from(m.state)).unwrap_or_default(),
                audio: f.has_audio().then(|| f.audio().display().to_string()),
                transcript: abs(&f, "transcript.txt"),
                live: abs(&f, "live.txt"),
                summary: abs(&f, "summary.txt"),
            })
            .collect();
        let mut notes = Vec::new();
        for n in self.keys_of(c) {
            notes.extend(self.notes.recent_for(&n, self.cc(), 20)?);
        }
        notes.sort_by(|a, b| b.time.cmp(&a.time));
        notes.truncate(20);
        Ok(Detail {
            contact: self.summary(c),
            fields: c
                .fields
                .iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            calls: self.calls_of(c, 10)?,
            notes,
            archives,
            followup: self.followup_for(c, today),
            events: self.events_of(c),
        })
    }

    /// The newest transcript of the contact (optionally of one day `YYYY-MM-DD`); `live` reads `live.txt` instead.
    pub fn transcript(&self, c: &Contact, date: Option<&str>, live: bool) -> Result<TranscriptOut> {
        let (file, kind) = if live { ("live.txt", "live") } else { ("transcript.txt", "transcript") };
        let date = date.map(str::trim).filter(|d| !d.is_empty());
        for (folder, start) in self.archives_of(c) {
            if date.is_some_and(|d| start.format("%Y-%m-%d").to_string() != d) || !folder.has(file) {
                continue;
            }
            let path = folder.file(file);
            let text = std::fs::read_to_string(&path).map_err(|e| other(format!("reading {}: {e}", path.display())))?;
            return Ok(TranscriptOut {
                folder: folder.path().display().to_string(),
                start: start.format("%Y-%m-%d %H:%M:%S").to_string(),
                kind: kind.into(),
                path: path.display().to_string(),
                text,
            });
        }
        let hint = if live { "" } else { " (try --live for the live text)" };
        let when = date.map(|d| format!(" on {d}")).unwrap_or_default();
        Err(LeadsError::NotFound(format!("no {kind} found for {}{when}{hint}", self.book.name_of(c))))
    }

    // ---- writing -------------------------------------------------------------------------------------------

    fn key_of(&self, c: &Contact) -> Result<ContactKey> {
        let id_col = self.cfg.contacts.id.trim();
        if !id_col.is_empty() && !c.get(id_col).trim().is_empty() {
            return Ok(ContactKey::Id(c.get(id_col).trim().to_string()));
        }
        self.numbers_of(c)
            .into_iter()
            .next()
            .map(ContactKey::Phone)
            .ok_or_else(|| other("the contact has no phone number to address its row by"))
    }

    /// The contact's row as it is in the file now (`c` may have been read before a write).
    fn fresh(&mut self, c: &Contact) -> Contact {
        let _ = self.book.refresh();
        let Ok(key) = self.key_of(c) else { return c.clone() };
        let id_col = self.cfg.contacts.id.trim().to_string();
        let found = match &key {
            ContactKey::Id(id) => self.book.rows().iter().find(|r| r.get(&id_col).trim() == id),
            ContactKey::Phone(p) => self.book.find(p),
        };
        found.cloned().unwrap_or_else(|| c.clone())
    }

    /// Changes status, next step and next-step date of one contact. Refuses a column that is not mapped in the
    /// config or does not exist in the file; nothing is written then.
    ///
    /// This is the date-only write (the list tab's save without a call, `muhatap set`): a new date on or before
    /// today set after a call logged today also becomes that call's next-call date (see `promise_after_call`).
    pub fn update(&mut self, c: &Contact, patch: &Patch) -> Result<ContactSummary> {
        let before = parse_date(&self.summary(c).next_step_date);
        let updated = self.write_patch(c, patch)?;
        let date = patch.next_step_date.as_ref().and_then(|_| parse_date(&updated.next_step_date));
        if let Some(date) = date.filter(|d| Some(*d) != before) {
            self.promise_after_call(c, date, Local::now().date_naive());
        }
        Ok(updated)
    }

    /// A date on or before today written without a call, after the contact's call logged today: that call came
    /// before the promise, so it must not keep it. The follow-up rules count only contacts after the record whose
    /// next-call date is the contact's date (rule 3), so the date goes into today's newest record of the contact.
    /// Only a record logged by hand is changed (a call card replaces its own phone record by its old bytes later),
    /// and never a record of another day. A failed write is logged: it costs only that the earlier call keeps the
    /// promise, as before.
    fn promise_after_call(&mut self, c: &Contact, date: NaiveDate, today: NaiveDate) {
        if date > today {
            return;
        }
        // A few, sorted by time: a phone call is written when it ends, so the last row is not always the newest call.
        let newest = match self.calls_of(c, 5) {
            Ok(calls) => calls.into_iter().next(),
            Err(e) => {
                log::warn!("followup: reading the contact's calls for a same-day date failed: {e}");
                return;
            }
        };
        let iso = date.format("%Y-%m-%d").to_string();
        let of_today = |r: &CallRecord| ContactEvent::from_call(r).is_some_and(|e| e.at.date() == today);
        let Some(old) = newest.filter(|r| of_today(r) && is_manual_call(r) && r.next_call.trim() != iso) else {
            return;
        };
        let new = CallRecord { next_call: iso, ..old.clone() };
        match self.calls.replace(&old, Some(&new)) {
            Ok(true) => self.events.replace_call(&old, &new, &self.cfg.default_country_code),
            Ok(false) => log::warn!("followup: today's call record changed before its next-call date could be set"),
            Err(e) => log::warn!("followup: setting the next-call date of today's call failed: {e:#}"),
        }
    }

    /// Writes the patch to the contact's row; [`Leads::update`] without its follow-up of today's call.
    fn write_patch(&mut self, c: &Contact, patch: &Patch) -> Result<ContactSummary> {
        let cols = &self.cfg.contacts;
        let mut pairs: Vec<(String, String)> = Vec::new();
        for (what, column, value) in [
            ("status", &cols.status, &patch.status),
            ("next step", &cols.next_step, &patch.next_step),
            ("next-step date", &cols.next_step_date, &patch.next_step_date),
            ("interest", &cols.interest, &patch.interest),
        ] {
            let Some(value) = value else { continue };
            if column.trim().is_empty() {
                return Err(LeadsError::Refused(format!(
                    "the {what} column is not mapped in the config; cannot set it"
                )));
            }
            let mut value = value.trim().to_string();
            if what == "status" {
                value = self.canonical_status(&value)?;
            }
            if what == "next-step date" && !value.is_empty() {
                let date = NaiveDate::parse_from_str(&value, "%Y-%m-%d")
                    .map_err(|_| other(format!("{value:?} is not an ISO date (YYYY-MM-DD)")))?;
                value = date.format("%Y-%m-%d").to_string();
            }
            pairs.push((column.clone(), value));
        }
        if pairs.is_empty() {
            return Err(other("nothing to set: give --status, --next-step and/or --next-date"));
        }
        let key = self.key_of(c)?;
        let updated = self.book.update(&key, &pairs).map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("column") { LeadsError::Refused(msg) } else { LeadsError::Other(e) }
        })?;
        Ok(self.summary(&updated))
    }

    /// Sets the next-step date after a call or card note. Does nothing when `date` is empty; a bad date, or a date
    /// column that is not mapped, is an error.
    pub fn schedule(&mut self, c: &Contact, date: &str) -> Result<()> {
        let date = date.trim();
        if date.is_empty() {
            return Ok(());
        }
        NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map_err(|_| other(format!("{date:?} is not an ISO date (YYYY-MM-DD)")))?;
        if !self.has_date_column() {
            return Err(LeadsError::Refused(NO_DATE_COLUMN.into()));
        }
        self.write_patch(c, &Patch { next_step_date: Some(date.to_string()), ..Default::default() }).map(|_| ())
    }

    /// Logs a contact the user made by hand (a call dialled without a phone, a WhatsApp message, a meeting): an
    /// outgoing record without a duration or archive. Then the contact is written once: the status (the one given,
    /// else the outcome effect's), the next-step date (when `next_call` is set) and the effect's close reason and
    /// opt-out (when those columns are mapped).
    ///
    /// Refused before anything is written: a bad `next_call`, an unknown channel, a status typo, and an outcome
    /// whose effect needs a date when none is given. An empty date is left empty: the follow-up rules compute when
    /// the contact comes up next from the events. When the call is recorded but the contact could not be written
    /// (column not mapped, update failed), the reason is in [`LoggedCall::contact_error`]: the call is in the log, so
    /// a retry would duplicate it.
    pub fn log_call(&mut self, c: &Contact, call: &ManualCall) -> Result<LoggedCall> {
        let next = call.next_call.trim();
        if !next.is_empty() {
            NaiveDate::parse_from_str(next, "%Y-%m-%d")
                .map_err(|_| other(format!("{next:?} is not an ISO date (YYYY-MM-DD)")))?;
        }
        let outcome = call.outcome.trim();
        let effect = self.outcome_effect(outcome);
        if next.is_empty() && effect.as_ref().is_some_and(|e| e.needs_date) {
            return Err(LeadsError::Refused(format!(
                "the outcome {outcome:?} needs a next date: give --next-date YYYY-MM-DD"
            )));
        }
        let channel_text = if call.channel.trim().is_empty() {
            effect.as_ref().map_or("", |e| e.channel.as_str())
        } else {
            call.channel.as_str()
        };
        let channel = Channel::parse_user(channel_text).ok_or_else(|| {
            other(format!("{:?} is not a channel: use phone, whatsapp or in-person", channel_text.trim()))
        })?;
        let s = self.summary(c);
        // Checked before anything is written: a refused status must not leave a logged call behind.
        let asked_status = !call.status.trim().is_empty();
        let status = if !asked_status {
            effect.as_ref().and_then(|e| self.effect_status(e, outcome, &s.status)).unwrap_or_default()
        } else if self.has_status_column() {
            self.canonical_status(&call.status)?
        } else {
            call.status.trim().to_string()
        };
        let record = CallRecord {
            time: Local::now().format("%Y-%m-%d %H:%M").to_string(),
            number: self.record_number(c, &s),
            name: s.name.clone(),
            direction: Direction::Outgoing,
            duration_sec: None,
            reached: Some(call.reached),
            outcome: outcome.to_string(),
            note: call.note.trim().to_string(),
            next_call: next.to_string(),
            archive: String::new(),
            channel: channel.call_column().to_string(),
        };
        self.calls.append(&record)?;
        self.events.add_call(&record, &self.cfg.default_country_code);

        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut problems: Vec<String> = Vec::new();
        if !status.is_empty() && status != s.status.trim() {
            if self.has_status_column() {
                pairs.push((self.cfg.contacts.status.clone(), status));
            } else if asked_status {
                problems.push(NO_STATUS_COLUMN.into());
            }
        }
        if !next.is_empty() {
            if self.has_date_column() {
                pairs.push((self.cfg.contacts.next_step_date.clone(), next.to_string()));
            } else {
                problems.push(NO_DATE_COLUMN.into());
            }
        }
        let cells = effect.as_ref().map(|e| self.effect_cells(e)).unwrap_or_default();
        problems.extend(self.write_contact(c, &pairs, &cells));
        let contact_error = (!problems.is_empty()).then(|| problems.join("; "));
        Ok(LoggedCall { record, contact_error })
    }

    /// Corrects one of the contact's call records (`old`, as read from `calls.csv`), or removes it with
    /// `fix.delete`. Only that record's bytes change. When the next-call date changes and the contact's next-step
    /// date came from this call (it is empty in the record, or equal to the contact's date), the contact's date
    /// follows. Removing a record leaves the contact alone. A record that is no longer in the file is `NotFound`.
    pub fn fix_call(&mut self, c: &Contact, old: &CallRecord, fix: &CallFix) -> Result<FixedCall> {
        let key = number::key(&old.number, self.cc());
        if key.is_empty() || !self.keys_of(c).contains(&key) {
            return Err(LeadsError::Refused("that call record belongs to another number".into()));
        }
        if fix.delete {
            if !old.archive.trim().is_empty() {
                return Err(LeadsError::Refused(
                    "a call with an archive folder (recording, transcript) is not removed; correct its outcome or note"
                        .into(),
                ));
            }
            if !self.calls.replace(old, None)? {
                return Err(LeadsError::NotFound(STALE_CALL.into()));
            }
            return Ok(FixedCall { record: None, contact_error: None });
        }
        let mut new = old.clone();
        if let Some(reached) = fix.reached.filter(|r| old.reached != Some(*r)) {
            if !is_manual_call(old) {
                return Err(LeadsError::Refused(
                    "whether a phone call was reached comes from the phone's call log".into(),
                ));
            }
            new.reached = Some(reached);
        }
        if let Some(o) = &fix.outcome {
            new.outcome = o.trim().to_string();
        }
        if let Some(n) = &fix.note {
            new.note = n.trim().to_string();
        }
        if let Some(d) = &fix.next_call {
            let d = d.trim();
            new.next_call = if d.is_empty() {
                String::new()
            } else {
                let date = NaiveDate::parse_from_str(d, "%Y-%m-%d")
                    .map_err(|_| other(format!("{d:?} is not an ISO date (YYYY-MM-DD)")))?;
                date.format("%Y-%m-%d").to_string()
            };
        }
        if new == *old {
            return Err(other("nothing to change"));
        }
        if !self.calls.replace(old, Some(&new))? {
            return Err(LeadsError::NotFound(STALE_CALL.into()));
        }
        let mut contact_error = None;
        let fresh = self.fresh(c);
        let current = self.summary(&fresh).next_step_date;
        let followed = old.next_call.is_empty() || current.trim() == old.next_call.trim();
        if new.next_call != old.next_call && followed && self.has_date_column() {
            let patch = Patch { next_step_date: Some(new.next_call.clone()), ..Default::default() };
            if let Err(e) = self.write_patch(c, &patch) {
                contact_error = Some(e.to_string());
            }
        }
        Ok(FixedCall { record: Some(new), contact_error })
    }

    /// Appends a note about the contact to `notes.csv`.
    pub fn add_note(&self, c: &Contact, text: &str) -> Result<Note> {
        let text = text.trim();
        if text.is_empty() {
            return Err(other("the note is empty"));
        }
        let s = self.summary(c);
        let note = Note {
            time: Local::now().format("%Y-%m-%d %H:%M").to_string(),
            number: self.record_number(c, &s),
            name: s.name,
            note: text.to_string(),
            source: SOURCE.into(),
        };
        self.notes.append(&note)?;
        Ok(note)
    }

    /// Adds a contact (source "Muhatap CLI"); an existing number is returned unchanged with `created = false`.
    pub fn add(&mut self, number_text: &str, name: &str, interest: &str, note: &str) -> Result<AddOutcome> {
        self.add_from(number_text, name, interest, note, SOURCE)
    }

    /// [`Leads::add`] with the caller's own source text.
    pub fn add_from(
        &mut self,
        number_text: &str,
        name: &str,
        interest: &str,
        note: &str,
        source: &str,
    ) -> Result<AddOutcome> {
        let e164 = number::to_e164(number_text, self.cc())
            .ok_or_else(|| other(format!("not a phone number: {number_text:?}")))?;
        self.book.refresh()?;
        let created = self.book.find(&e164).is_none();
        let contact = self.book.add(&e164, name.trim(), interest.trim(), note.trim(), source)?;
        Ok(AddOutcome { created, contact: self.summary(&contact) })
    }

    /// WhatsApp link for a contact's first number.
    ///
    /// A contact WhatsApp knows only by an ID ([`Leads::whatsapp_hides_number`]) gets [`whatsapp_chat_url`], without
    /// the text.
    pub fn whatsapp_url(&self, c: &Contact, text: Option<&str>) -> Result<String> {
        match whatsapp_url(&self.summary(c).phone, self.cc(), text) {
            Err(e) if self.whatsapp_hides_number(c) => self.whatsapp_id(c).map(|id| whatsapp_chat_url(&id)).ok_or(e),
            url => url,
        }
    }

    /// Answers a data request (anything but `Ping`, `Status` and `Call`).
    pub fn handle(&mut self, req: &Request) -> Response {
        match self.handle_inner(req) {
            Ok(v) => Response::ok(v),
            Err(e) => Response::from_error(&e),
        }
    }

    fn handle_inner(&mut self, req: &Request) -> Result<Value> {
        Ok(match req {
            Request::List { filter } => json!(self.list_items(filter)?),
            Request::Find { query } => json!(self.resolve(query)),
            Request::Show { query } => {
                let c = self.resolve_one(query)?.clone();
                json!(self.detail(&c)?)
            }
            Request::Set { query, patch } => {
                let c = self.resolve_one(query)?.clone();
                json!(self.update(&c, patch)?)
            }
            Request::Note { query, text } => {
                let c = self.resolve_one(query)?.clone();
                json!(self.add_note(&c, text)?)
            }
            Request::Add { number, name, interest, note } => json!(self.add(number, name, interest, note)?),
            Request::Ping | Request::Status | Request::Call { .. } => {
                return Err(other("this request is answered by the running app"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &str = "id,phone,name,status,next_step,next_step_date,notes,interest,source\n\
        A001,+905321110001,\"İbrahim Yılmaz\",new,call back,2026-11-20,,2+1,\n\
        A002,0532 222 00 02,\"Ayşe Demir\",talked,send plan,2026-12-30,,3+1,\n\
        A003,+905333330003,\"Ayşe Kaya\",new,,,,,\n";

    /// The default config without a status list (statuses are free text), as most tests expect.
    fn free_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.profile.statuses.clear();
        cfg
    }

    fn setup() -> (tempfile::TempDir, Leads) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), CSV).unwrap();
        let mut cfg = free_cfg();
        cfg.contacts.id = "id".into();
        cfg.contacts.next_step_date = "next_step_date".into();
        let leads = Leads::open_in(&cfg, dir.path()).unwrap();
        (dir, leads)
    }

    fn names(r: &Resolved) -> Vec<String> {
        match r {
            Resolved::One { contact } => vec![contact.name.clone()],
            Resolved::Many { contacts } => contacts.iter().map(|c| c.name.clone()).collect(),
            Resolved::None => vec![],
        }
    }

    #[test]
    fn resolve_by_id_number_and_folded_name() {
        let (_d, l) = setup();
        assert_eq!(names(&l.resolve("a002")), ["Ayşe Demir"]);
        assert_eq!(names(&l.resolve("0532 111 00 01")), ["İbrahim Yılmaz"]);
        assert_eq!(names(&l.resolve("+90 532 222 00 02")), ["Ayşe Demir"]);
        // Turkish folding: dotted/dotless i and ASCII spellings all reach the same row.
        for q in ["ibrahim", "IBRAHIM", "İBRAHİM", "ıbrahım", "yilmaz", "YILMAZ"] {
            assert_eq!(names(&l.resolve(q)), ["İbrahim Yılmaz"], "{q}");
        }
        assert_eq!(names(&l.resolve("ayse")), ["Ayşe Demir", "Ayşe Kaya"]);
        assert!(matches!(l.resolve("ayse"), Resolved::Many { .. }));
        assert_eq!(l.resolve("zeynep"), Resolved::None);
        assert_eq!(l.resolve("   "), Resolved::None);
        assert_eq!(l.resolve("0555 000 00 00"), Resolved::None);
    }

    #[test]
    fn resolve_one_reports_candidates() {
        let (_d, l) = setup();
        assert!(l.resolve_one("kaya").is_ok());
        match l.resolve_one("ayşe") {
            Err(LeadsError::Ambiguous { candidates, .. }) => assert_eq!(candidates.len(), 2),
            other => panic!("{other:?}"),
        }
        assert_eq!(l.resolve_one("nobody").unwrap_err().code(), exit::NOT_FOUND);
    }

    #[test]
    fn list_filters_and_due() {
        let (_d, l) = setup();
        let today = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let all = l.list_on(&ListFilter::default(), today).unwrap();
        assert_eq!(all.len(), 3);
        let new = l.list_on(&ListFilter { status: Some("NEW".into()), ..Default::default() }, today).unwrap();
        assert_eq!(new.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["A001", "A003"]);
        // Due by the rules, in work order: A001's date has passed (promised); A003 was never reached (stale, picked by
        // the daily quota); A002's date is ahead.
        let due = l.list_items_on(&ListFilter { due: true, ..Default::default() }, today).unwrap();
        let got: Vec<_> = due.iter().map(|i| (i.contact.id.as_str(), i.section, i.quota)).collect();
        assert_eq!(got, [("A001", Section::Promised, false), ("A003", Section::Stale, true)]);
        let on_the_day = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(l.list_on(&ListFilter { due: true, ..Default::default() }, on_the_day).unwrap().len(), 3);
        let found = l.list_on(&ListFilter { search: Some("yilmaz".into()), ..Default::default() }, today).unwrap();
        assert_eq!(found.len(), 1);
        let by_digits = l.list_on(&ListFilter { search: Some("222 00".into()), ..Default::default() }, today).unwrap();
        assert_eq!(by_digits[0].id, "A002");
        assert_eq!(l.statuses(), [("new".to_string(), 2), ("talked".to_string(), 1)]);
        // Sections: a typo is refused, `all` is no filter.
        let section = |s: &str| l.list_on(&ListFilter { section: Some(s.into()), ..Default::default() }, today);
        assert_eq!(section("scheduled").unwrap().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["A002"]);
        assert_eq!(section("all").unwrap().len(), 3);
        assert_eq!(section("later").unwrap_err().code(), exit::ERROR);
    }

    #[test]
    fn the_day_s_old_lead_picks_are_kept_in_the_data_folder() {
        let dir = tempfile::tempdir().unwrap();
        let csv = "id,phone,name,next_step_date\nB1,0555 000 00 01,Ayşe Örnek,\nB2,0555 000 00 02,Ali Örnek,\n";
        std::fs::write(dir.path().join("contacts.csv"), csv).unwrap();
        let mut cfg = free_cfg();
        cfg.contacts.id = "id".into();
        cfg.contacts.next_step_date = "next_step_date".into();
        cfg.profile.followup.stale_per_day = 1;
        let due = |l: &Leads, day: NaiveDate| -> Vec<String> {
            let filter = ListFilter { due: true, ..Default::default() };
            l.list_on(&filter, day).unwrap().into_iter().map(|c| c.id).collect()
        };
        let stored = || -> DayQuota {
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(QUOTA_FILE)).unwrap()).unwrap()
        };
        let today = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let mut app = Leads::open_in(&cfg, dir.path()).unwrap();
        assert_eq!(due(&app, today), ["B1"]);
        assert_eq!(stored(), DayQuota { date: today, keys: vec!["id:B1".into()] });
        // B1 gets a date in the list, so it is not stale any more: the CLI, reading the files afresh, still brings
        // up no other old lead today.
        let b1 = app.resolve_one("B1").unwrap().clone();
        app.update(&b1, &Patch { next_step_date: Some("2026-12-01".into()), ..Default::default() }).unwrap();
        let cli = Leads::open_in(&cfg, dir.path()).unwrap();
        assert_eq!(due(&cli, today), Vec::<String>::new());
        // The next day picks again, and replaces the file; a broken file costs only the day's stability.
        let tomorrow = today + chrono::Duration::days(1);
        assert_eq!(due(&cli, tomorrow), ["B2"]);
        std::fs::write(dir.path().join(QUOTA_FILE), "{broken").unwrap();
        assert_eq!(due(&cli, tomorrow), ["B2"]);
        assert_eq!(stored(), DayQuota { date: tomorrow, keys: vec!["id:B2".into()] });
    }

    #[test]
    fn due_works_without_a_date_column_and_skips_rows_without_a_number() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), "phone,name\n0555 000 00 01,Ayşe Örnek\n,Ali Örnek\n").unwrap();
        let l = Leads::open_in(&free_cfg(), dir.path()).unwrap();
        let names = |filter: ListFilter| l.list(&filter).unwrap().into_iter().map(|c| c.name).collect::<Vec<_>>();
        assert_eq!(names(ListFilter { due: true, ..Default::default() }), ["Ayşe Örnek"]);
        assert_eq!(names(ListFilter { section: Some("nonumber".into()), ..Default::default() }), ["Ali Örnek"]);
        assert_eq!(
            names(ListFilter { section: Some("stale".into()), ..Default::default() }),
            ["Ali Örnek", "Ayşe Örnek"]
        );
    }

    #[test]
    fn set_changes_only_the_asked_fields() {
        let (d, mut l) = setup();
        let c = l.resolve_one("A003").unwrap().clone();
        let patch =
            Patch { status: Some("talked".into()), next_step_date: Some("2026-12-01".into()), ..Default::default() };
        let s = l.update(&c, &patch).unwrap();
        assert_eq!((s.status.as_str(), s.next_step_date.as_str()), ("talked", "2026-12-01"));
        let text = std::fs::read_to_string(d.path().join("contacts.csv")).unwrap();
        assert!(text.contains("A003,+905333330003,\"Ayşe Kaya\",talked,,2026-12-01,,,\n"), "{text}");
        assert!(text.contains("A001,+905321110001,\"İbrahim Yılmaz\",new,call back,2026-11-20,,2+1,\n"));
        // Bad date: nothing written.
        let bad = l.update(&c, &Patch { next_step_date: Some("25.11.2026".into()), ..Default::default() }).unwrap_err();
        assert_eq!(bad.code(), exit::ERROR);
        assert_eq!(l.update(&c, &Patch::default()).unwrap_err().code(), exit::ERROR);
    }

    #[test]
    fn set_refuses_unmapped_and_missing_columns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), "phone,name,status\n+905321110001,Ali,new\n").unwrap();
        let mut cfg = free_cfg();
        cfg.contacts.next_step_date.clear();
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        let c = l.resolve_one("ali").unwrap().clone();
        // The date column is not mapped at all. next_step is mapped by default and the file has no such column:
        // Muhatap adds it, like the status (import note 2).
        let unmapped =
            l.update(&c, &Patch { next_step_date: Some("2026-12-01".into()), ..Default::default() }).unwrap_err();
        assert_eq!(unmapped.code(), exit::REFUSED);
        assert!(unmapped.to_string().contains("not mapped"));
        let before = std::fs::read_to_string(dir.path().join("contacts.csv")).unwrap();
        assert_eq!(before, "phone,name,status\n+905321110001,Ali,new\n");
        assert_eq!(l.update(&c, &Patch { next_step: Some("x".into()), ..Default::default() }).unwrap().next_step, "x");
        assert!(l.update(&c, &Patch { status: Some("done".into()), ..Default::default() }).is_ok());
    }

    #[test]
    fn notes_are_appended_and_shown() {
        let (d, l) = setup();
        let c = l.resolve_one("A001").unwrap().clone();
        let n = l.add_note(&c, "  asked about the 2+1  ").unwrap();
        assert_eq!((n.number.as_str(), n.source.as_str()), ("+905321110001", SOURCE));
        assert!(l.add_note(&c, "  ").is_err());
        assert!(d.path().join("notes.csv").exists());
        let detail = l.detail(&c).unwrap();
        assert_eq!(detail.notes.len(), 1);
        assert_eq!(detail.notes[0].note, "asked about the 2+1");
        assert_eq!(detail.fields.get("interest").map(String::as_str), Some("2+1"));
    }

    #[test]
    fn add_reports_existing_numbers() {
        let (_d, mut l) = setup();
        let a = l.add("0544 444 00 04", "Mehmet", "1+1", "walk-in").unwrap();
        assert!(a.created);
        assert_eq!((a.contact.id.as_str(), a.contact.phone.as_str()), ("A004", "+905444440004"));
        let b = l.add("+90 544 444 00 04", "Other name", "", "").unwrap();
        assert!(!b.created);
        assert_eq!(b.contact.id, "A004");
        assert!(l.add("12", "x", "", "").is_err());
        assert_eq!(l.contacts_count(), 4);
    }

    #[test]
    fn rows_carry_folded_search_text() {
        let (_d, l) = setup();
        let rows = l.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].summary.id, "A001");
        assert!(rows[0].search.contains("ibrahim yilmaz"), "{}", rows[0].search);
        assert!(rows[0].search.contains("905321110001"));
        // A national spelling typed by the user finds the E.164 number, and the raw digits stay searchable.
        assert!(
            rows[1].search.contains("05322220002") && rows[1].search.contains("905322220002"),
            "{}",
            rows[1].search
        );
    }

    #[test]
    fn profile_statuses_come_first_and_stop_typos() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), CSV).unwrap();
        let mut cfg = Config::default();
        cfg.contacts.id = "id".into();
        cfg.profile.statuses = vec!["new".into(), "Görüşüldü".into(), "closed".into(), " ".into(), "NEW".into()];
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        let listed = [("new", 2), ("Görüşüldü", 0), ("closed", 0), ("talked", 1)].map(|(s, n)| (s.to_string(), n));
        assert_eq!(l.statuses(), listed, "profile order, then the file's others; blanks and repeats dropped");
        assert!(l.is_profile_status("NEW") && !l.is_profile_status("talked"));

        let c = l.resolve_one("A001").unwrap().clone();
        let set = |l: &mut Leads, s: &str| l.update(&c, &Patch { status: Some(s.into()), ..Default::default() });
        assert_eq!(set(&mut l, "gorusuldu").unwrap().status, "Görüşüldü", "folded to the profile's spelling");
        assert_eq!(set(&mut l, "TALKED").unwrap().status, "talked", "a status in the file stays valid");
        let err = set(&mut l, "closd").unwrap_err();
        assert!(err.to_string().contains("closed") && err.code() == exit::ERROR, "{err}");
        assert_eq!(set(&mut l, "").unwrap().status, "", "clearing is allowed");

        // A refused status logs no call.
        let bad = ManualCall { reached: true, status: "closd".into(), ..Default::default() };
        assert!(l.log_call(&c, &bad).is_err());
        assert!(l.calls_of(&c, 5).unwrap().is_empty());
        let ok = ManualCall { reached: true, status: "Closed".into(), ..Default::default() };
        assert_eq!(l.log_call(&c, &ok).unwrap().contact_error, None);
        assert_eq!(l.resolve_summary("A001").unwrap().status, "closed");
    }

    #[test]
    fn fix_call_corrects_or_removes_a_logged_call() {
        let (d, mut l) = setup();
        let c = l.resolve_one("A003").unwrap().clone();
        let call = ManualCall {
            reached: true,
            outcome: "interested".into(),
            next_call: "2026-12-05".into(),
            ..Default::default()
        };
        let old = l.log_call(&c, &call).unwrap().record;
        let date_of = |l: &Leads| l.resolve_summary("A003").unwrap().next_step_date;
        assert_eq!(date_of(&l), "2026-12-05");

        // Wrong outcome and date: the record changes and the contact's date follows, since it came from this call.
        let fix = CallFix {
            reached: Some(false),
            outcome: Some(" Sonra ara ".into()),
            next_call: Some("2026-12-09".into()),
            ..Default::default()
        };
        let fixed = l.fix_call(&c, &old, &fix).unwrap();
        let new = fixed.record.clone().unwrap();
        assert_eq!(
            (new.reached, new.outcome.as_str(), new.next_call.as_str()),
            (Some(false), "Sonra ara", "2026-12-09")
        );
        assert_eq!(fixed.contact_error, None);
        assert_eq!(date_of(&l), "2026-12-09");
        assert_eq!(l.calls_of(&c, 5).unwrap(), std::slice::from_ref(&new), "corrected in place, not appended");

        // The old copy is gone from the file; nothing to change and a bad date are errors.
        assert_eq!(l.fix_call(&c, &old, &fix).unwrap_err().code(), exit::NOT_FOUND);
        assert!(l.fix_call(&c, &new, &CallFix { note: Some(String::new()), ..Default::default() }).is_err());
        assert!(l.fix_call(&c, &new, &CallFix { next_call: Some("09.12.2026".into()), ..Default::default() }).is_err());

        // A date the user changed afterwards is left alone.
        l.update(&c, &Patch { next_step_date: Some("2027-01-10".into()), ..Default::default() }).unwrap();
        let later = l.fix_call(&c, &new, &CallFix { next_call: Some(String::new()), ..Default::default() }).unwrap();
        assert_eq!(date_of(&l), "2027-01-10");

        // Another contact's record is refused; a phone call keeps its `reached` and its archive.
        let other = l.resolve_one("A001").unwrap().clone();
        assert_eq!(
            l.fix_call(&other, &later.record.clone().unwrap(), &CallFix::default()).unwrap_err().code(),
            exit::REFUSED
        );
        let mut phone = later.record.clone().unwrap();
        phone.duration_sec = Some(30);
        phone.archive = "calls/2026-11/x".into();
        CallLog::open(d.path()).append(&phone).unwrap();
        assert_eq!(
            l.fix_call(&c, &phone, &CallFix { reached: Some(true), ..Default::default() }).unwrap_err().code(),
            exit::REFUSED
        );
        assert_eq!(
            l.fix_call(&c, &phone, &CallFix { delete: true, ..Default::default() }).unwrap_err().code(),
            exit::REFUSED
        );
        assert!(
            l.fix_call(&c, &phone, &CallFix { note: Some("asked for the plan".into()), ..Default::default() }).is_ok()
        );

        // A call logged by mistake is removed.
        let removed = l.fix_call(&c, &later.record.unwrap(), &CallFix { delete: true, ..Default::default() }).unwrap();
        assert_eq!(removed.record, None);
        assert_eq!(l.calls_of(&c, 5).unwrap().len(), 1);
    }

    #[test]
    fn log_call_appends_and_schedules() {
        let (d, mut l) = setup();
        let c = l.resolve_one("A003").unwrap().clone();
        let call = ManualCall {
            reached: true,
            outcome: "interested".into(),
            note: " wants a visit ".into(),
            next_call: "2026-12-05".into(),
            ..Default::default()
        };
        let logged = l.log_call(&c, &ManualCall { status: "visit".into(), ..call }).unwrap();
        let rec = logged.record;
        assert_eq!(logged.contact_error, None);
        assert_eq!((rec.direction, rec.duration_sec, rec.reached), (Direction::Outgoing, None, Some(true)));
        assert_eq!(
            (rec.number.as_str(), rec.note.as_str(), rec.archive.as_str()),
            ("+905333330003", "wants a visit", "")
        );
        let calls = l.calls_of(&c, 5).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].next_call, "2026-12-05");
        // Status and date are written together, in one row update.
        let csv = std::fs::read_to_string(d.path().join("contacts.csv")).unwrap();
        assert!(csv.contains("A003,+905333330003,\"Ayşe Kaya\",visit,,2026-12-05,"), "{csv}");

        // A bad date logs nothing; an empty date and an unchanged status leave the contact alone.
        let bad = ManualCall { next_call: "tomorrow".into(), status: "x".into(), ..Default::default() };
        assert_eq!(l.log_call(&c, &bad).unwrap_err().code(), exit::ERROR);
        assert_eq!(l.calls_of(&c, 5).unwrap().len(), 1);
        let same = ManualCall { reached: false, status: "visit".into(), ..Default::default() };
        let logged = l.log_call(&c, &same).unwrap();
        assert_eq!((logged.record.reached, logged.contact_error), (Some(false), None));
        let csv = std::fs::read_to_string(d.path().join("contacts.csv")).unwrap();
        assert!(csv.contains(",visit,,2026-12-05,"));
    }

    #[test]
    fn log_call_reports_an_unmapped_date_column() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), "phone,name,status\n+905321110001,Ali,new\n").unwrap();
        // Settings from before the date column was mapped by default.
        let mut cfg = free_cfg();
        cfg.contacts.next_step_date.clear();
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        let c = l.resolve_one("ali").unwrap().clone();
        let call = ManualCall { next_call: "2026-12-05".into(), status: "talked".into(), ..Default::default() };
        let logged = l.log_call(&c, &call).unwrap();
        // The call is recorded, the status (mapped) is written, the date is not, and the caller is told.
        assert_eq!(l.calls_of(&c, 5).unwrap().len(), 1);
        let err = logged.contact_error.unwrap();
        assert!(err.contains("next-step date column is not mapped"), "{err}");
        let csv = std::fs::read_to_string(dir.path().join("contacts.csv")).unwrap();
        assert!(csv.contains("Ali,talked"), "{csv}");
        // The same for the schedule after a card note.
        let e = l.schedule(&c, "2026-12-05").unwrap_err();
        assert_eq!(e.code(), exit::REFUSED);
        assert!(l.schedule(&c, "").is_ok());
        // Without a mapped status column the status cannot be written either.
        let mut cfg = free_cfg();
        cfg.contacts.status = String::new();
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        let c = l.resolve_one("ali").unwrap().clone();
        let logged = l.log_call(&c, &ManualCall { status: "done".into(), ..Default::default() }).unwrap();
        assert!(logged.contact_error.unwrap().contains("status column is not mapped"));
    }

    #[test]
    fn parse_date_formats() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day);
        assert_eq!(parse_date("2026-12-05"), d(2026, 12, 5));
        assert_eq!(parse_date(" 2026-1-5 "), d(2026, 1, 5));
        assert_eq!(parse_date("5.12.2026"), d(2026, 12, 5));
        assert_eq!(parse_date("05.12.2026"), d(2026, 12, 5));
        assert_eq!(parse_date("5.1.2026"), d(2026, 1, 5));
        assert_eq!(parse_date("5/1/2026"), d(2026, 1, 5));
        assert_eq!(parse_date("25/11/2026"), d(2026, 11, 25));
        for bad in
            ["", "tomorrow", "2026-13-01", "31.2.2026", "5.12.26", "5-12-2026", "5.12/2026", "2026.12.05", "1.2.3.2026"]
        {
            assert_eq!(parse_date(bad), None, "{bad:?}");
        }
    }

    /// A contact who wrote from an ad (27.11.2026): WhatsApp gave only `100000000000001@lid`, no number. Its
    /// 15 digits are no phone number; the row gets a WhatsApp button that opens WhatsApp, and it still comes up when
    /// due.
    #[test]
    fn a_contact_whatsapp_knows_only_by_an_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,other,name,status,next_step,next_step_date\n\
             A1,,WhatsApp 100000000000001@lid,Deniz,new,,1.1.2026\n\
             A2,,,Veli,new,,1.1.2026\n\
             A3,+905321110003,WhatsApp 111222333444555@lid,Can,new,,\n",
        )
        .unwrap();
        let mut cfg = free_cfg();
        cfg.contacts.id = "id".into();
        cfg.contacts.other_phones = vec!["other".into()];
        cfg.contacts.next_step_date = "next_step_date".into();
        let l = Leads::open_in(&cfg, dir.path()).unwrap();
        let rows = l.rows();
        let got: Vec<_> = rows.iter().map(|r| (r.has_number, r.whatsapp_id.as_str())).collect();
        assert_eq!(got, [(false, "100000000000001@lid"), (false, ""), (true, "111222333444555@lid")]);
        assert_eq!(rows[0].search.matches("100000000000001").count(), 1, "the id is no number: {}", rows[0].search);
        let deniz = l.resolve_one("Deniz").unwrap();
        assert!(l.whatsapp_hides_number(deniz));
        assert_eq!(l.whatsapp_url(deniz, Some("Merhaba")).unwrap(), "whatsapp://chatOpen?lid=100000000000001%40lid");
        let veli = l.resolve_one("Veli").unwrap();
        assert!(!l.whatsapp_hides_number(veli));
        assert!(l.whatsapp_url(veli, None).is_err());
        let can = l.resolve_one("Can").unwrap();
        assert!(!l.whatsapp_hides_number(can));
        assert_eq!(l.whatsapp_url(can, None).unwrap(), "whatsapp://send?phone=905321110003");
        // Due since January: Deniz comes up (on WhatsApp), Veli cannot be reached.
        let today = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let due: Vec<bool> = l.rows_on(today).iter().map(|r| r.followup.due_today).collect();
        assert_eq!(due[..2], [true, false]);
        let item = ListItem::new(&rows[0], UiLanguage::Tr);
        assert_eq!(item.whatsapp_id, "100000000000001@lid");
    }

    #[test]
    fn rows_fill_dates_and_unreadable_dates() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,name,status,next_step,next_step_date\n\
             A1,+905321110001,Ali,new,,5.12.2026\n\
             A2,+905321110002,Veli,new,,soon\n\
             A3,+905321110003,Can,new,,\n",
        )
        .unwrap();
        let mut cfg = free_cfg();
        cfg.contacts.id = "id".into();
        cfg.contacts.next_step_date = "next_step_date".into();
        let rows = Leads::open_in(&cfg, dir.path()).unwrap().rows();
        let got: Vec<_> = rows.iter().map(|r| (r.due.as_str(), r.due_unreadable)).collect();
        assert_eq!(got, [("2026-12-05", false), ("", true), ("", false)]);
        // Unmapped date column: nothing is due and nothing is unreadable.
        let mut unmapped = free_cfg();
        unmapped.contacts.next_step_date.clear();
        let rows = Leads::open_in(&unmapped, dir.path()).unwrap().rows();
        assert!(rows.iter().all(|r| r.due.is_empty() && !r.due_unreadable));
        // The follow-up rules read the same formats: only the readable date makes a promise.
        let l = Leads::open_in(&cfg, dir.path()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let promised =
            l.list_on(&ListFilter { section: Some("promised".into()), ..Default::default() }, today).unwrap();
        assert_eq!(promised.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["A1"]);
    }

    fn keyed(csv: &str, id: bool) -> (tempfile::TempDir, Leads) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("contacts.csv"), csv).unwrap();
        let mut cfg = free_cfg();
        if id {
            cfg.contacts.id = "id".into();
        }
        let l = Leads::open_in(&cfg, dir.path()).unwrap();
        (dir, l)
    }

    #[test]
    fn keys_prefer_id_then_number_then_row() {
        let (_d, l) = keyed(
            "id,phone,name\n\
             A1,+905321110001,Ali\n\
             a2,+905321110002,Veli\n\
             A2 ,+905321110003,Veli Ikinci\n\
             ,+905321110004,Can\n\
             ,+905321110004,Can Kopya\n\
             ,,Nur Yok\n\
             ,0532 111 00 07,Ece\n",
            true,
        );
        let k: Vec<String> = l.rows().into_iter().map(|r| r.key).collect();
        assert_eq!(k[0], "id:A1");
        // Duplicate id (trimmed, case-insensitive) falls back to the number.
        assert_eq!(k[1], "tel:+905321110002");
        assert_eq!(k[2], "tel:+905321110003");
        // Duplicate number falls back to the row position.
        assert_eq!(k[3], "row:3:+905321110004");
        assert_eq!(k[4], "row:4:+905321110004");
        // No number: the folded name. An id-less row with a unique number: tel.
        assert_eq!(k[5], "row:5:nur yok");
        assert_eq!(k[6], "tel:+905321110007");
        // Every key resolves back to its own row, except the ambiguous ids which fell back to numbers.
        let rows = l.rows();
        for (i, key) in k.iter().enumerate() {
            let c = l.resolve_key(key).unwrap();
            assert_eq!(l.summary_of(c).name, rows[i].summary.name, "{key}");
        }
    }

    #[test]
    fn keys_without_an_id_column_use_numbers() {
        let (_d, l) = keyed("phone,name\n+905321110001,Ali\n+905321110001,Ali Again\n+905321110002,Veli\n", false);
        let k: Vec<String> = l.rows().into_iter().map(|r| r.key).collect();
        assert_eq!(k, ["row:0:+905321110001", "row:1:+905321110001", "tel:+905321110002"]);
    }

    #[test]
    fn resolve_key_is_exact_and_notices_a_changed_list() {
        let (_d, l) = keyed("id,phone,name\nA1,+905321110001,Ali\n,+905321110002,Veli\n,+905321110003,Can\n", true);
        assert_eq!(l.resolve_key("id:a1").unwrap().get("name"), "Ali");
        assert_eq!(l.resolve_key("tel:+905321110002").unwrap().get("name"), "Veli");
        assert_eq!(l.resolve_key("tel:0532 111 00 03").unwrap().get("name"), "Can");
        // No fuzzy fallback: a name, an unknown id, an unknown number, a wrong prefix.
        for miss in ["Ali", "id:A9", "id:", "tel:+905559990000", "tel:", "row:9:x", "row:x", "row:0", "name:Ali"] {
            let e = l.resolve_key(miss).unwrap_err();
            assert!(matches!(e, LeadsError::NotFound(_)), "{miss}: {e}");
        }
        assert_eq!(l.resolve_key("id:A9").unwrap_err().to_string(), STALE_KEY);
        // A row key goes stale when another contact sits at that index.
        let (_d2, dup) = keyed("phone,name\n+905321110001,Ali\n+905321110001,Ali Again\n", false);
        let key = dup.rows()[1].key.clone();
        assert_eq!(dup.resolve_key(&key).unwrap().get("name"), "Ali Again");
        let (_d3, changed) = keyed("phone,name\n+905321110001,Ali\n+905321110009,Somebody Else\n", false);
        assert_eq!(changed.resolve_key(&key).unwrap_err().to_string(), STALE_KEY);
        // Two rows with the same id are ambiguous, not "the first".
        let (_d4, twins) = keyed("id,phone,name\nA1,+905321110001,Ali\nA1,+905321110002,Twin\n", true);
        assert!(matches!(twins.resolve_key("id:A1"), Err(LeadsError::Ambiguous { .. })));
        assert!(matches!(twins.resolve_one("id:A1"), Err(LeadsError::Ambiguous { .. })));
        // resolve_one takes keys first, and falls back to the usual query otherwise.
        assert_eq!(l.resolve_one("id:A1").unwrap().get("name"), "Ali");
        assert_eq!(l.resolve_one("tel:+905321110002").unwrap().get("name"), "Veli");
        assert_eq!(l.resolve_one("id:A9").unwrap_err().to_string(), STALE_KEY);
        assert_eq!(l.resolve_one("ali").unwrap().get("name"), "Ali");
    }

    #[test]
    fn archives_and_transcripts() {
        let (d, l) = setup();
        let c = l.resolve_one("A002").unwrap().clone();
        let start = Local::now() - chrono::Duration::days(1);
        let folder = CallFolder::locate(d.path(), start, "+905322220002");
        folder.ensure_dir().unwrap();
        folder.write_text("transcript.txt", "[00:01] Me: hello").unwrap();
        folder.write_text("live.txt", "live hello").unwrap();
        let other_person = CallFolder::locate(d.path(), start, "+905321110001");
        other_person.ensure_dir().unwrap();
        other_person.write_text("transcript.txt", "not for A002").unwrap();

        let t = l.transcript(&c, None, false).unwrap();
        assert_eq!(
            (t.kind.as_str(), t.text.as_str()),
            (
                "transcript",
                "[00:01] Me: hello
"
            )
        );
        assert_eq!(l.transcript(&c, None, true).unwrap().text.trim(), "live hello");
        let day = start.format("%Y-%m-%d").to_string();
        assert!(l.transcript(&c, Some(&day), false).is_ok());
        assert_eq!(l.transcript(&c, Some("2020-01-01"), false).unwrap_err().code(), exit::NOT_FOUND);
        let detail = l.detail(&c).unwrap();
        assert_eq!(detail.archives.len(), 1);
        assert!(detail.archives[0].transcript.is_some() && detail.archives[0].summary.is_none());
        let none = l.resolve_one("A003").unwrap().clone();
        assert_eq!(l.transcript(&none, None, false).unwrap_err().code(), exit::NOT_FOUND);
    }

    #[test]
    fn whatsapp_links() {
        assert_eq!(whatsapp_url("0532 111 00 01", "90", None).unwrap(), "whatsapp://send?phone=905321110001");
        assert_eq!(
            whatsapp_url("+905321110001", "90", Some("Merhaba, görüşelim mi?")).unwrap(),
            "whatsapp://send?phone=905321110001&text=Merhaba%2C%20g%C3%B6r%C3%BC%C5%9Felim%20mi%3F"
        );
        assert!(whatsapp_url("abc", "90", None).is_err());
    }

    #[test]
    fn request_and_response_round_trip() {
        let reqs = [
            Request::Ping,
            Request::Call { number: "+905321110001".into() },
            Request::List { filter: ListFilter { status: Some("new".into()), search: None, due: true, section: None } },
            Request::Set { query: "A001".into(), patch: Patch { status: Some("x".into()), ..Default::default() } },
        ];
        for r in reqs {
            let line = serde_json::to_string(&r).unwrap();
            assert!(!line.contains('\n'));
            assert_eq!(serde_json::from_str::<Request>(&line).unwrap(), r);
        }
        let (_d, mut l) = setup();
        let resp = l.handle(&Request::Find { query: "ayse".into() });
        assert!(resp.ok);
        assert_eq!(resp.data["match"], "many");
        let resp = l.handle(&Request::Note { query: "ayse".into(), text: "x".into() });
        assert_eq!(resp.code, exit::AMBIGUOUS);
        assert_eq!(resp.data["candidates"].as_array().map(Vec::len), Some(2));
        let resp = l.handle(&Request::Show { query: "nobody".into() });
        assert_eq!(resp.code, exit::NOT_FOUND);
    }

    /// The general English profile (statuses new, in talks, appointment, quote sent, won, lost) over a file with
    /// permission and close-reason columns.
    fn effects_setup(map_optional: bool) -> (tempfile::TempDir, Leads) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,name,status,next_step,next_step_date,permission,close_reason\n\
             B1,0555 000 00 01,Ayşe Örnek,new,,,,\n\
             B2,0555 000 00 02,Ali Örnek,appointment,,,,\n",
        )
        .unwrap();
        let mut cfg = Config {
            ui_language: UiLanguage::En,
            profile: crate::config::Profile::preset("general", UiLanguage::En).unwrap(),
            ..Config::default()
        };
        cfg.contacts.id = "id".into();
        cfg.contacts.next_step_date = "next_step_date".into();
        if map_optional {
            cfg.contacts.permission = "permission".into();
            cfg.contacts.close_reason = "close_reason".into();
        }
        let leads = Leads::open_in(&cfg, dir.path()).unwrap();
        (dir, leads)
    }

    fn logged(l: &mut Leads, id: &str, outcome: &str, reached: bool) -> Result<LoggedCall> {
        let c = l.resolve_one(id).unwrap().clone();
        l.log_call(&c, &ManualCall { reached, outcome: outcome.into(), ..Default::default() })
    }

    fn row_of(dir: &tempfile::TempDir, id: &str) -> String {
        let csv = std::fs::read_to_string(dir.path().join("contacts.csv")).unwrap();
        csv.lines().find(|l| l.starts_with(id)).unwrap_or_default().to_string()
    }

    #[test]
    fn log_call_applies_the_outcome_effect() {
        let (d, mut l) = effects_setup(true);
        // "Talked" moves only a new contact to "in talks" (only_from).
        assert_eq!(logged(&mut l, "B1", "talked", true).unwrap().contact_error, None);
        assert!(row_of(&d, "B1").contains(",in talks,"), "{}", row_of(&d, "B1"));
        assert_eq!(logged(&mut l, "B2", "Talked", true).unwrap().contact_error, None);
        assert!(row_of(&d, "B2").contains(",appointment,"));
        // An explicit status beats the effect.
        let c = l.resolve_one("B2").unwrap().clone();
        let call =
            ManualCall { reached: true, outcome: "Talked".into(), status: "quote sent".into(), ..Default::default() };
        l.log_call(&c, &call).unwrap();
        assert!(row_of(&d, "B2").contains(",quote sent,"));
        // "Not interested" closes with a reason.
        logged(&mut l, "B2", "Not interested", true).unwrap();
        assert_eq!(row_of(&d, "B2"), "B2,0555 000 00 02,Ali Örnek,lost,,,,not interested");
        // "Asked not to be contacted" writes the opt-out value; the rules then keep the contact closed for good.
        logged(&mut l, "B1", "asked not to be contacted", true).unwrap();
        assert_eq!(row_of(&d, "B1"), "B1,0555 000 00 01,Ayşe Örnek,lost,,,no,");
        let c = l.resolve_one("B1").unwrap().clone();
        let f = l.followup_for(&c, Local::now().date_naive());
        assert_eq!((f.section, f.reason), (Section::Closed, Reason::OptedOut));
        // "Sent a message" is logged on WhatsApp; a phone call keeps the channel cell empty.
        let rec = logged(&mut l, "B2", "Sent a message", false).unwrap().record;
        assert_eq!(rec.channel, "whatsapp");
        let rec = logged(&mut l, "B2", "No answer", false).unwrap().record;
        assert_eq!(rec.channel, "");
        let c = l.resolve_one("B2").unwrap().clone();
        let bad = ManualCall { channel: "fax".into(), ..Default::default() };
        assert_eq!(l.log_call(&c, &bad).unwrap_err().code(), exit::ERROR);
        let calls = std::fs::read_to_string(d.path().join("calls.csv")).unwrap();
        assert!(calls.lines().next().unwrap().ends_with(",archive,channel"), "{calls}");
        assert_eq!(calls.lines().count(), 1 + 7);
    }

    #[test]
    fn log_call_refuses_a_dated_outcome_without_a_date() {
        let (d, mut l) = effects_setup(true);
        let err = logged(&mut l, "B1", "Call back later", true).unwrap_err();
        assert_eq!(err.code(), exit::REFUSED);
        assert!(err.to_string().contains("--next-date"), "{err}");
        assert!(!d.path().join("calls.csv").exists(), "a refused log writes nothing");
        assert!(l.outcome_needs_date("call back LATER") && !l.outcome_needs_date("Talked"));
        let c = l.resolve_one("B1").unwrap().clone();
        let call = ManualCall {
            reached: true,
            outcome: "Call back later".into(),
            next_call: "2026-12-05".into(),
            ..Default::default()
        };
        assert_eq!(l.log_call(&c, &call).unwrap().contact_error, None);
        assert!(row_of(&d, "B1").contains(",2026-12-05,"));
    }

    #[test]
    fn opt_out_without_a_permission_column_still_closes() {
        let (d, mut l) = effects_setup(false);
        assert_eq!(logged(&mut l, "B1", "Asked not to be contacted", true).unwrap().contact_error, None);
        // The status changes; the unmapped permission and close-reason columns are left alone.
        assert_eq!(row_of(&d, "B1"), "B1,0555 000 00 01,Ayşe Örnek,lost,,,,");
        // The card path applies the same effect (the call itself is already logged there).
        let c = l.resolve_one("B2").unwrap().clone();
        assert_eq!(l.apply_outcome_effect(&c, "Not interested"), None);
        assert!(row_of(&d, "B2").contains(",lost,"));
        assert_eq!(l.apply_outcome_effect(&c, "No such outcome"), None);
    }

    #[test]
    fn a_blank_status_is_the_first_status() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,name,status\nB1,0555 000 00 01,Ayşe Örnek,\nB2,0555 000 00 02,Ali Örnek,\n",
        )
        .unwrap();
        let mut cfg = Config {
            ui_language: UiLanguage::En,
            profile: crate::config::Profile::preset("general", UiLanguage::En).unwrap(),
            ..Config::default()
        };
        cfg.contacts.id = "id".into();
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        // A blank row never called (an imported list): an old lead for the daily quota, not due all at once.
        let c = l.resolve_one("B2").unwrap().clone();
        let f = l.followup_for(&c, Local::now().date_naive());
        assert_eq!((f.section, f.reason), (Section::Stale, Reason::NeverReached));
        // "Talked" moves it on as from "new" (only_from), on the card and in `muhatap log`.
        logged(&mut l, "B1", "Talked", true).unwrap();
        assert_eq!(row_of(&dir, "B1"), "B1,0555 000 00 01,Ayşe Örnek,in talks");
        assert_eq!(l.apply_outcome_effect(&c, "Talked"), None);
        assert_eq!(row_of(&dir, "B2"), "B2,0555 000 00 02,Ali Örnek,in talks");
    }

    #[test]
    fn calls_and_notes_of_a_contact_with_only_another_number_reach_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "phone,work_phone,name,status\n,0555 000 00 01,Ayşe Örnek,yeni\n",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.contacts.other_phones = vec!["work_phone".into()];
        let mut l = Leads::open_in(&cfg, dir.path()).unwrap();
        let c = l.resolve_one("ayşe").unwrap().clone();
        let today = Local::now().date_naive();
        assert_eq!(l.followup_for(&c, today).reason, Reason::New);
        let call = ManualCall { reached: false, outcome: "Açmadı".into(), ..Default::default() };
        assert_eq!(l.log_call(&c, &call).unwrap().record.number, "+905550000001");
        assert_eq!(l.calls_of(&c, 5).unwrap().len(), 1);
        // The try reaches the rules: no longer a new lead.
        let f = l.followup_for(&c, today);
        assert_eq!((f.attempts, f.due_today), (1, false), "{f:?}");
        assert_eq!(l.add_note(&c, "iş yerinden arandı").unwrap().number, "+905550000001");
        assert_eq!(l.detail(&c).unwrap().notes.len(), 1);
    }

    #[test]
    fn opt_out_is_the_value_as_a_word_not_any_prefix() {
        for (cell, value, out) in [
            ("no", "no", true),
            (" No ", "no", true),
            ("no, never", "no", true),
            ("NO - 12.11", "no", true),
            ("not asked", "no", false),
            ("none", "no", false),
            ("", "no", false),
            ("yes", "no", false),
            ("RET", "ret", true),
            ("ret (12.11)", "ret", true),
            ("returned", "ret", false),
            ("x-2026", "x-", true),
            ("anything", " ", false),
        ] {
            assert_eq!(is_opt_out(cell, value), out, "{cell:?} / {value:?}");
        }
    }

    #[test]
    fn history_and_calls_reach_the_contact_by_id_and_by_number() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,name,status\nC1,0555 000 00 01,Ayşe Örnek,in talks\nC2,0555 000 00 02,Ali Örnek,new\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("history.csv"),
            "who;date;time;channel;direction;result;summary\n\
             c1;2026-11-10;10:00;telefon;giden;;3+1 sordu\n\
             0555 000 00 02;2026-11-18;09:00;telefon;giden;cevapsız;\n\
             0555 000 00 02;2026-11-19;21:30;WhatsApp;gelen;;kat planı istedi\n",
        )
        .unwrap();
        // The same outgoing try of C2 was also recorded by Muhatap, a minute later: it counts once.
        CallLog::open(dir.path())
            .append(&CallRecord {
                time: "2026-11-18 09:01".into(),
                number: "+905550000002".into(),
                name: "Ali Örnek".into(),
                direction: Direction::Outgoing,
                duration_sec: Some(0),
                reached: Some(false),
                outcome: "No answer".into(),
                note: String::new(),
                next_call: String::new(),
                archive: String::new(),
                channel: String::new(),
            })
            .unwrap();
        let mut cfg =
            Config { profile: crate::config::Profile::preset("general", UiLanguage::En).unwrap(), ..Config::default() };
        cfg.contacts.id = "id".into();
        cfg.history.file = "history.csv".into();
        cfg.history.contact = "who".into();
        let l = Leads::open_in(&cfg, dir.path()).unwrap();
        assert_eq!(l.history_info().map(|h| (h.skipped_rows, h.error)), Some((0, None)));
        let today = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let f = l.followups_on(today);
        // C1: talked ten days ago, "in talks" follows up at 7 days.
        assert_eq!((f[0].section, &f[0].reason), (Section::FollowUp, &Reason::Silent { days: 10, step: 1 }));
        assert_eq!(f[0].last_contact.as_ref().map(|c| c.summary.as_str()), Some("3+1 sordu"));
        // C2: one try (history and calls.csv merged), then they wrote on WhatsApp.
        assert_eq!(f[1].section, Section::AwaitingReply);
        assert!(matches!(f[1].reason, Reason::WroteUs { channel: Channel::WhatsApp, .. }));
        let c2 = l.resolve_one("C2").unwrap().clone();
        let detail = l.detail_on(&c2, today).unwrap();
        assert_eq!(detail.events.len(), 2, "{:?}", detail.events);
        assert_eq!(detail.followup, f[1]);
        let items = l.list_items_on(&ListFilter { due: true, ..Default::default() }, today).unwrap();
        let json = serde_json::to_value(&items).unwrap();
        assert_eq!(json[0]["id"], "C2");
        assert_eq!(json[0]["section"], "awaiting");
        assert_eq!(json[0]["key"], "id:C2");
        assert_eq!(json[0]["last_contact"]["channel"], "whatsapp");
        assert_eq!(json[0]["last_contact"]["direction"], "in");
        assert_eq!(json[0]["reason_data"]["kind"], "wrote_us");
        assert_eq!(json[1]["section"], "followup");
    }

    #[test]
    fn picks_wait_for_a_history_file_that_could_not_be_read() {
        // H1 got a quote and visited the office two days ago (only the history file says so); H2 is an old lead.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("contacts.csv"),
            "id,phone,name,status\nH1,0555 000 00 01,Ayşe Örnek,quote sent\nH2,0555 000 00 02,Ali Örnek,in talks\n",
        )
        .unwrap();
        let mut cfg =
            Config { profile: crate::config::Profile::preset("general", UiLanguage::En).unwrap(), ..Config::default() };
        cfg.contacts.id = "id".into();
        cfg.history.file = "history.csv".into();
        cfg.history.contact = "who".into();
        cfg.profile.followup.stale_per_day = 1;
        let today = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
        let picks = |l: &Leads| -> Vec<String> {
            let due = l.list_items_on(&ListFilter { due: true, ..Default::default() }, today).unwrap();
            due.into_iter().filter(|i| i.quota).map(|i| i.contact.id).collect()
        };
        // The history file exists but cannot be read (a folder stands in for a file its program holds): without its
        // visit H1 looks untouched and would take the day's only slot. Nothing is picked or saved from that read.
        std::fs::create_dir(dir.path().join("history.csv")).unwrap();
        let first = Leads::open_in(&cfg, dir.path()).unwrap();
        assert!(first.history_info().is_some_and(|h| h.read_failed), "{:?}", first.history_info());
        assert_eq!(picks(&first), Vec::<String>::new());
        assert!(!dir.path().join(QUOTA_FILE).exists());
        // The retry reads the visit: H1 is not an old lead, and the slot goes to H2.
        std::fs::remove_dir(dir.path().join("history.csv")).unwrap();
        std::fs::write(
            dir.path().join("history.csv"),
            "who;date;time;channel;direction;result;summary\nH1;2026-11-18;10:00;office;out;;visited\n",
        )
        .unwrap();
        let retry = Leads::open_in(&cfg, dir.path()).unwrap();
        assert_eq!(retry.followups_on(today)[0].section, Section::NotDue);
        assert_eq!(picks(&retry), ["H2"]);
        let stored: DayQuota =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(QUOTA_FILE)).unwrap()).unwrap();
        assert_eq!(stored, DayQuota { date: today, keys: vec!["id:H2".into()] });
        // A later read that fails again keeps the day's picks as they are.
        std::fs::remove_file(dir.path().join("history.csv")).unwrap();
        std::fs::create_dir(dir.path().join("history.csv")).unwrap();
        assert_eq!(picks(&Leads::open_in(&cfg, dir.path()).unwrap()), ["H2"]);
    }

    /// The `calls.csv` record of a call to B1 or B2 (of [`effects_setup`]) at `time`, logged by hand unless
    /// `duration` is given (a phone call written by a call card).
    fn record_at(number: &str, time: &str, duration: Option<u32>) -> CallRecord {
        CallRecord {
            time: time.into(),
            number: number.into(),
            name: String::new(),
            direction: Direction::Outgoing,
            duration_sec: duration,
            reached: Some(true),
            outcome: "Talked".into(),
            note: String::new(),
            next_call: String::new(),
            archive: String::new(),
            channel: String::new(),
        }
    }

    fn date_patch(date: &str) -> Patch {
        Patch { next_step_date: Some(date.into()), ..Default::default() }
    }

    #[test]
    fn a_same_day_date_set_after_a_logged_call_is_not_kept_by_that_call() {
        let (d, mut l) = effects_setup(false);
        let today = Local::now().date_naive();
        let iso = today.format("%Y-%m-%d").to_string();
        let promised = |f: &Followup| f.section == Section::Promised && f.due_today;
        // The list tab: "Talked" is logged without a date, then the forgotten date (today) is saved on its own.
        logged(&mut l, "B1", "Talked", true).unwrap();
        let b1 = l.resolve_one("B1").unwrap().clone();
        l.update(&b1, &date_patch(&iso)).unwrap();
        assert!(promised(&l.followups_on(today)[0]), "{:?}", l.followups_on(today)[0]);
        let b1 = l.resolve_one("B1").unwrap().clone();
        assert_eq!(l.calls_of(&b1, 5).unwrap()[0].next_call, iso, "the call record carries the promise");
        // An agent: `muhatap log B2 --outcome Talked`, then `muhatap set B2 --next-date <today>`, each a fresh read.
        let cfg = l.cfg.clone();
        logged(&mut Leads::open_in(&cfg, d.path()).unwrap(), "B2", "Talked", true).unwrap();
        let set = Request::Set { query: "B2".into(), patch: date_patch(&iso) };
        assert!(Leads::open_in(&cfg, d.path()).unwrap().handle(&set).ok);
        let after = Leads::open_in(&cfg, d.path()).unwrap().followups_on(today);
        assert!(promised(&after[0]) && promised(&after[1]), "{after:?}");
        // A call after the date was set keeps it.
        logged(&mut l, "B1", "Talked", true).unwrap();
        assert_ne!(Leads::open_in(&cfg, d.path()).unwrap().followups_on(today)[0].section, Section::Promised);
    }

    #[test]
    fn a_date_only_write_changes_only_today_s_hand_logged_record() {
        let (d, l) = effects_setup(false);
        let today = Local::now().date_naive();
        let iso = today.format("%Y-%m-%d").to_string();
        let calls_csv = |d: &tempfile::TempDir| std::fs::read(CallLog::open(d.path()).path()).unwrap();
        // B1's newest record is from yesterday, B2's is a phone call a call card wrote today: neither changes.
        let yesterday = (today - chrono::Duration::days(1)).format("%Y-%m-%d 10:00").to_string();
        l.calls.append(&record_at("+905550000001", &yesterday, None)).unwrap();
        let now = Local::now().format("%Y-%m-%d %H:%M").to_string();
        l.calls.append(&record_at("+905550000002", &now, Some(60))).unwrap();
        let before = calls_csv(&d);
        for id in ["B1", "B2"] {
            let mut fresh = Leads::open_in(&l.cfg, d.path()).unwrap();
            let c = fresh.resolve_one(id).unwrap().clone();
            fresh.update(&c, &date_patch(&iso)).unwrap();
        }
        assert_eq!(calls_csv(&d), before);
        // Today's date was set before the call: saving it again, or a date ahead, is no promise made after the call.
        let (d, mut l) = effects_setup(false);
        let tomorrow = (today + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        let set = |l: &mut Leads, date: &str| {
            let b1 = l.resolve_one("B1").unwrap().clone();
            l.update(&b1, &date_patch(date)).unwrap();
        };
        set(&mut l, &iso);
        logged(&mut l, "B1", "Talked", true).unwrap();
        let before = calls_csv(&d);
        set(&mut l, &iso);
        set(&mut l, &tomorrow);
        assert_eq!(calls_csv(&d), before);
        assert_eq!(l.calls_of(&l.resolve_one("B1").unwrap().clone(), 1).unwrap()[0].next_call, "");
        // Moved back to today after the call, it is.
        set(&mut l, &iso);
        assert_eq!(l.calls_of(&l.resolve_one("B1").unwrap().clone(), 1).unwrap()[0].next_call, iso);
    }
}
