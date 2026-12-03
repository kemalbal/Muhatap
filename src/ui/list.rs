//! The "Kişiler" tab, built around three questions: who do I call today, why, and what happened last time. The first
//! version, with drop-downs and a separate detail panel, was too busy to work through a day of calls, so everything
//! here is chips, rows and one form.
//!
//! - On top: one search box (Ctrl+F; × and Esc clear it) and "+ Kişi ekle"; one muted progress line ("Bugün 7 kişiyle
//!   görüşüldü · 17 kişi kaldı", and how old the external history file is); the work-queue chips with counts
//!   (Bugün, Eski adaylar, Bekleyen, Numarasız, Tümü) and, under Tümü only, the status chips and the sort switch.
//! - Bugün is cut into small sections in work order: awaiting a reply, promised for today, follow-up and the daily
//!   share of stale leads, then the folded "contacted today" list. Who is due and why is the follow-up engine's
//!   verdict (`crate::followup`, carried in [`ListRow::followup`]); this tab only groups and paints it.
//! - Each contact is one row of constant height, and only the rows in sight are widgets: name, status and when; why
//!   today; the last contact; the labelled shown columns and the next step; Call, WhatsApp and Copy.
//! - A click (or Enter) opens the row in place: the last two entries of the timeline, then one form (how, reached or
//!   not and the outcome, what was said, the next call date, the next step, the status and the interests) saved with
//!   one button (Ctrl+Enter). Picking an outcome applies the profile's effect to the form, so one pick is one fact.
//!
//! Everything the user does is returned as [`Command`]s; the data comes from [`AppState::list`] and
//! [`AppState::detail`]. OWNER: ui agent.

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{Datelike, Duration as Dur, Local, NaiveDate, NaiveDateTime, Timelike, Weekday};
use eframe::egui;
use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    Align, Align2, Color32, CornerRadius, FontFamily, FontId, Galley, Id, Key, Layout, Margin, Modifiers, Rect,
    RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, Vec2, pos2,
};

use super::card::{duration_text, fmt_date, open_folder, parse_next_call};
use super::i18n::t;
use super::theme::{self, ACCENT, BG, BOX, BOX_HOVER, GREEN, LINE, MUTED, ON_ACCENT, RED, TEXT, WARN};
use crate::config::{Config, DialMode, Profile, UiLanguage};
use crate::core::{AppState, Command, Connection, DetailView, ListOp, ListSnapshot, Notice};
use crate::followup::{
    Channel, ContactEvent, ContactFacts, Dir, EventSource, Followup, FollowupRules, LastContact, Reason, Section,
    evaluate, summary_text,
};
use crate::leads::{ArchiveInfo, CallFix, ContactSummary, Detail, ListRow, ManualCall, Patch, fold, is_manual_call};
use crate::paths::Paths;
use crate::phone::number;
use crate::store::{CallRecord, Direction, Note};

/// Height of a closed row: name, reason, last contact and the pills with the buttons.
const ROW_H: f32 = 122.0;
/// Height of a section header inside "Bugün".
const HEADER_H: f32 = 30.0;
/// Space between two rows.
const CARD_GAP: f32 = 8.0;
/// Rounding of a row.
const CARD_R: u8 = 6;
/// How long a notice stays visible.
const NOTICE_SECS: u64 = 5;
/// Unanswered tries after which the form suggests putting the lead on hold (the end of the default ladder).
const HOLD_AFTER_TRIES: u32 = 6;
/// Rows at least this wide show the number on the copy button.
const WIDE_ROW: f32 = 700.0;
/// How long a copy button reads "Kopyalandı".
const COPIED_MS: u64 = 1500;
/// The search box, so Ctrl+F can focus it.
const SEARCH_ID: &str = "list-search";
/// The history file is "old" (amber) after this long without a change.
const HISTORY_OLD_HOURS: i64 = 24;

// ---- pure helpers ------------------------------------------------------------------------------------------------

/// Indexes of the rows that match, in file order.
///
/// - `query`: substring of the folded text of any column. A query made of digits also matches the digits of every
///   number, ignoring a leading 0, so "0532 111" finds +90532111….
/// - `status`: only this status (empty = all).
/// - `due`: only contacts the follow-up rules put on today's list ([`Followup::due_today`]) that were not already
///   contacted on `today` (`YYYY-MM-DD`; any other text skips that check).
pub fn filter_rows(rows: &[ListRow], query: &str, status: &str, due: bool, today: &str) -> Vec<usize> {
    let q = fold(query.trim());
    let digits = phone_digits(query);
    let status = fold(status.trim());
    let day = NaiveDate::parse_from_str(today.trim(), "%Y-%m-%d").ok();
    rows.iter()
        .enumerate()
        .filter(|(_, r)| {
            if !status.is_empty() && fold(r.summary.status.trim()) != status {
                return false;
            }
            if due && (!r.followup.due_today || day.is_some_and(|d| touched_on(&r.followup, d))) {
                return false;
            }
            matches_query(r, &q, digits.as_deref())
        })
        .map(|(i, _)| i)
        .collect()
}

fn matches_query(r: &ListRow, folded: &str, digits: Option<&str>) -> bool {
    folded.is_empty() || r.search.contains(folded) || digits.is_some_and(|d| r.search.contains(d))
}

/// The digits of a query that looks like a phone number, without leading zeros.
fn phone_digits(query: &str) -> Option<String> {
    let q = query.trim();
    if q.is_empty() || !q.chars().all(|c| c.is_ascii_digit() || " +()-./".contains(c)) {
        return None;
    }
    let d: String = q.chars().filter(char::is_ascii_digit).collect();
    let d = d.trim_start_matches('0');
    (!d.is_empty()).then(|| d.to_string())
}

/// We reached out to the contact on `today`, or talked: the latest event is from that day and is ours, or a two-way
/// call or meeting. This is the engine's own test (`ContactEvent::answers_them`): a message from them is two-way in
/// the history file but answers nothing, and a contact the engine puts under "Cevap bekliyor" is never done. Such a
/// contact leaves the day's work and is listed under "Bugün görüşülenler".
pub fn touched_on(f: &Followup, today: NaiveDate) -> bool {
    f.section != Section::AwaitingReply
        && f.last_contact.as_ref().is_some_and(|c| {
            c.at.date() == today
                && (c.dir == Dir::Out || (c.two_way && matches!(c.channel, Channel::Phone | Channel::InPerson)))
        })
}

/// What became of a write the tab sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Its own notice has not come yet, however long that takes: another command's notice says nothing about it.
    Waiting,
    /// The core confirmed this very write: the form can go.
    Done,
    /// Its own notice came and does not confirm it: keep what the user typed.
    Failed,
}

/// Decides what the write sent as [`Command::List`] `id` came to: only the notice carrying that id answers it.
pub fn settle(id: u64, op: ListOp, notice: Option<&Notice>) -> Settled {
    match notice {
        Some(n) if n.id == id && n.done == Some(op) => Settled::Done,
        Some(n) if n.id == id => Settled::Failed,
        _ => Settled::Waiting,
    }
}

/// A date typed the way people type it (`5.12.2026`, `5/12/2026`, ISO, `5.12`, "yarın", `+3`, "+3 gün", "+1 hafta",
/// as the quick buttons read). A year before 2000 is a typo ("5.12.202"), not a date.
fn parse_date(text: &str, today: NaiveDate) -> Option<NaiveDate> {
    let lower = text.trim().to_lowercase();
    let text = match lower.strip_prefix('+').map(str::trim_start) {
        Some(rest) => {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            let n: i64 = digits.parse().ok()?;
            let days = match rest[digits.len()..].trim().trim_end_matches('.') {
                "" | "g" | "gün" | "gun" | "d" | "day" | "days" => n,
                "hafta" | "w" | "week" | "weeks" => n.checked_mul(7)?,
                _ => return None,
            };
            format!("+{days}")
        }
        None => lower,
    };
    parse_next_call(&text, today).filter(|d| d.year() >= 2000)
}

/// [`parse_date`] as `YYYY-MM-DD`.
fn iso_date(text: &str, today: NaiveDate) -> Option<String> {
    parse_date(text, today).map(fmt_date)
}

/// A date field's text for comparing it with another: as ISO when it reads as a date at all (also a year the form
/// would refuse, so an old stored date is no change), else as typed.
fn date_key(text: &str, today: NaiveDate) -> String {
    let d = parse_date(text, today).or_else(|| parse_next_call(text, today));
    d.map_or_else(|| text.trim().to_string(), fmt_date)
}

/// A date in full, so a typo in the year or a "D.M" that rolled into next year shows: "25.11.2027 Perşembe".
fn full_day(d: NaiveDate, l: UiLanguage) -> String {
    format!("{} {}", date_for_field(&fmt_date(d), l), weekday(l, d))
}

/// A date field is fine when empty or a date.
fn date_valid(text: &str, today: NaiveDate) -> bool {
    text.trim().is_empty() || iso_date(text, today).is_some()
}

/// A stored date (ISO) the way the form shows it: `05.12.2026` in Turkish; any other text as it is.
fn date_for_field(stored: &str, l: UiLanguage) -> String {
    match NaiveDate::parse_from_str(stored.trim(), "%Y-%m-%d") {
        Ok(d) if l == UiLanguage::Tr => d.format("%d.%m.%Y").to_string(),
        Ok(d) => fmt_date(d),
        Err(_) => stored.trim().to_string(),
    }
}

fn same(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

fn weekday(l: UiLanguage, d: NaiveDate) -> &'static str {
    t(
        l,
        match d.weekday() {
            Weekday::Mon => "day.mon",
            Weekday::Tue => "day.tue",
            Weekday::Wed => "day.wed",
            Weekday::Thu => "day.thu",
            Weekday::Fri => "day.fri",
            Weekday::Sat => "day.sat",
            Weekday::Sun => "day.sun",
        },
    )
}

const MONTHS: [&str; 12] = [
    "list.mon_1",
    "list.mon_2",
    "list.mon_3",
    "list.mon_4",
    "list.mon_5",
    "list.mon_6",
    "list.mon_7",
    "list.mon_8",
    "list.mon_9",
    "list.mon_10",
    "list.mon_11",
    "list.mon_12",
];

/// "12 Ara" / "12 Dec", with the year when it is not this year's.
fn short_day(d: NaiveDate, today: NaiveDate, l: UiLanguage) -> String {
    let month = t(l, MONTHS[d.month0() as usize]);
    if d.year() == today.year() { format!("{} {month}", d.day()) } else { format!("{} {month} {}", d.day(), d.year()) }
}

/// "29.11 Cuma" / "29 Nov Friday": a day near today with its weekday.
fn day_week(d: NaiveDate, today: NaiveDate, l: UiLanguage) -> String {
    let day = if l == UiLanguage::Tr {
        if d.year() == today.year() { d.format("%d.%m").to_string() } else { d.format("%d.%m.%Y").to_string() }
    } else {
        short_day(d, today, l)
    };
    format!("{day} {}", weekday(l, d))
}

/// `{n}` filled in.
fn with_n(l: UiLanguage, key: &str, n: impl std::fmt::Display) -> String {
    t(l, key).replace("{n}", &n.to_string())
}

/// `{n}` filled in, with the singular text when `n` is 1 ("1 day late", not "1 days late").
fn plural(l: UiLanguage, n: i64, many: &str, one: &str) -> String {
    if n == 1 { t(l, one).replace("{n}", "1") } else { with_n(l, many, n) }
}

/// How long ago, the way people say it: "az önce", "12 dk önce", "3 saat önce", "dün 14:05", "3 gün önce". An event
/// without a time of day reads "bugün" / "dün" / "3 gün önce".
fn ago(at: NaiveDateTime, timed: bool, now: NaiveDateTime, l: UiLanguage) -> String {
    let days = now.date().signed_duration_since(at.date()).num_days();
    match days {
        d if d < 0 => short_day(at.date(), now.date(), l),
        0 if !timed => t(l, "list.ago_today").to_string(),
        0 => match (now - at).num_minutes() {
            m if m < 1 => t(l, "list.ago_now").to_string(),
            m if m < 60 => with_n(l, "list.ago_min", m),
            m => with_n(l, "list.ago_hours", m / 60),
        },
        1 if timed => t(l, "list.ago_yesterday_at").replace("{time}", &at.format("%H:%M").to_string()),
        1 => t(l, "list.ago_yesterday").to_string(),
        d => with_n(l, "list.ago_days", d),
    }
}

/// A moment as a day and a clock: "bugün 09:12", "dün 18:40", "24.11 18:40".
fn clock_day(at: NaiveDateTime, now: NaiveDateTime, l: UiLanguage) -> String {
    let time = at.format("%H:%M").to_string();
    match now.date().signed_duration_since(at.date()).num_days() {
        0 => t(l, "list.clock_today").replace("{time}", &time),
        1 => t(l, "list.ago_yesterday_at").replace("{time}", &time),
        _ if l == UiLanguage::Tr => at.format("%d.%m %H:%M").to_string(),
        _ => at.format("%b %-d %H:%M").to_string(),
    }
}

/// Why the contact is on the list, with "🙏 ile cevap verdi · " in front when the cadence counts from a courtesy reply.
fn reason_text(f: &Followup, now: NaiveDateTime, l: UiLanguage) -> String {
    f.with_reply(reason_core(f, now, l), l)
}

/// The engine's reason in one short line, with relative times ("WhatsApp'tan yazdı, cevap verilmedi · 2 saat önce").
fn reason_core(f: &Followup, now: NaiveDateTime, l: UiLanguage) -> String {
    let today = now.date();
    let day = |d: &NaiveDate| day_week(*d, today, l);
    match &f.reason {
        Reason::Closed => t(l, "list.why_closed").to_string(),
        Reason::OptedOut => t(l, "list.why_opted_out").to_string(),
        Reason::MissedCall { at } => t(l, "list.why_missed").replace("{ago}", &ago(*at, true, now, l)),
        Reason::WroteUs { channel, at } => {
            let key = if *channel == Channel::WhatsApp { "list.why_wrote_wa" } else { "list.why_wrote" };
            t(l, key).replace("{ago}", &ago(*at, true, now, l))
        }
        Reason::Promised { date, overdue_days, .. } if *overdue_days > 0 => {
            plural(l, *overdue_days, "list.why_promised_late", "list.why_promised_late_one")
                .replace("{date}", &short_day(*date, today, l))
        }
        Reason::Promised { .. } => t(l, "list.why_promised").to_string(),
        Reason::ConfirmAppointment { date } => t(l, "list.why_confirm").replace("{date}", &day(date)),
        Reason::Scheduled { date } => t(l, "list.why_scheduled").replace("{date}", &day(date)),
        Reason::New => t(l, "list.why_new").to_string(),
        Reason::Unreached { attempt, last_try_at } => {
            with_n(l, "list.why_unreached", attempt).replace("{ago}", &ago(*last_try_at, true, now, l))
        }
        Reason::UnreachedUntil { attempt, date } => {
            with_n(l, "list.why_unreached_until", attempt).replace("{date}", &day(date))
        }
        Reason::GaveUpUnreached { attempts, .. } => with_n(l, "list.why_gave_up", attempts),
        Reason::Silent { days, step } => {
            plural(l, *days, "list.why_silent", "list.why_silent_one").replace("{step}", &step.to_string())
        }
        Reason::SilentUntil { date } => t(l, "list.why_silent_until").replace("{date}", &day(date)),
        Reason::CadenceDone { days } => plural(l, *days, "list.why_cadence_done", "list.why_cadence_done_one"),
        Reason::MessageDue { days } => with_n(l, "list.why_message_due", days),
        Reason::OnHoldUntil { date } => t(l, "list.why_on_hold_until").replace("{date}", &day(date)),
        Reason::NeverReached => t(l, "list.why_never").to_string(),
        Reason::NothingDue => t(l, "list.why_nothing").to_string(),
    }
}

/// The glyph of a channel. Only glyphs the bundled fonts have: the handshake and ⧉ are missing from them.
fn channel_icon(c: Channel) -> &'static str {
    match c {
        Channel::Phone => "\u{1f4de}",
        Channel::WhatsApp => "\u{1f4ac}",
        Channel::InPerson => "\u{1f465}",
        Channel::Other => "\u{2709}",
    }
}

/// "giden · ulaşıldı", "cevapsız arama", "gelen", "yüz yüze".
fn contact_kind(channel: Channel, dir: Dir, two_way: bool, l: UiLanguage) -> String {
    let (out, inn) = (t(l, "list.dir_out"), t(l, "list.dir_in"));
    match (channel, dir) {
        (Channel::Phone, Dir::Out) if two_way => format!("{out} \u{b7} {}", t(l, "list.reached_short")),
        (Channel::Phone, Dir::Out) => format!("{out} \u{b7} {}", t(l, "list.not_reached_short")),
        (Channel::Phone, Dir::In) if !two_way => t(l, "list.missed").to_string(),
        (Channel::InPerson, _) => t(l, "list.in_person").to_string(),
        (_, Dir::Out) => out.to_string(),
        (_, Dir::In) => inn.to_string(),
    }
}

/// The row's third line: "Son temas: 3 gün önce · 📞 giden · ulaşıldı — fiyat sordu", or amber "Hiç temas yok".
fn last_text(c: Option<&LastContact>, now: NaiveDateTime, l: UiLanguage) -> (String, Color32) {
    let Some(c) = c else { return (t(l, "list.never").to_string(), WARN) };
    let mut s = format!(
        "{}: {} \u{b7} {} {}",
        t(l, "list.last"),
        ago(c.at, c.timed, now, l),
        channel_icon(c.channel),
        contact_kind(c.channel, c.dir, c.two_way, l)
    );
    if !c.summary.trim().is_empty() {
        s.push_str(" \u{2014} ");
        s.push_str(c.summary.trim());
    }
    (s, MUTED)
}

/// The colour of a row's section while it is on today's list: red awaiting, amber promised, accent follow-up, grey
/// for the stale quota. `None` for everything else (not due, done today, closed).
fn tone(f: &Followup, touched: bool) -> Option<Color32> {
    group_of_followup(f, touched).map(Group::color)
}

/// The right end of a row's first line: "✔ bugün", "3 gün gecikti", "Bugün", "Yarın", "12 Ara".
fn when_label(row: &ListRow, touched: bool, today: NaiveDate, l: UiLanguage) -> (String, Color32) {
    let f = &row.followup;
    if touched {
        return (t(l, "list.touched_today").to_string(), GREEN);
    }
    if row.due_unreadable {
        return (row.summary.next_step_date.trim().to_string(), WARN);
    }
    if let Reason::Promised { overdue_days, .. } = f.reason
        && overdue_days > 0
    {
        return (plural(l, overdue_days, "list.days_late", "list.days_late_one"), RED);
    }
    if f.due_today {
        return (t(l, "list.due_today").to_string(), ACCENT);
    }
    if matches!(f.reason, Reason::MessageDue { .. }) {
        return (t(l, "list.message_due_short").to_string(), WARN);
    }
    match f.next_date {
        _ if f.section == Section::Closed => (String::new(), MUTED),
        Some(d) if d == today + Dur::days(1) => (t(l, "list.due_tomorrow").to_string(), TEXT),
        Some(d) if d > today => (short_day(d, today, l), MUTED),
        _ => (String::new(), MUTED),
    }
}

/// A column header as a pill label: the interest column in the interface language, others as the user wrote them,
/// with a capital first letter ("proje" → "Proje").
fn column_label(col: &str, config: &Config, l: UiLanguage) -> String {
    let interest = config.contacts.interest.trim();
    if !interest.is_empty() && fold(col.trim()) == fold(interest) {
        return t(l, "list.interest").to_string();
    }
    let col = col.trim().replace('_', " ");
    let mut chars = col.chars();
    match chars.next() {
        Some('i') if l == UiLanguage::Tr => format!("\u{130}{}", chars.as_str()),
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The time of a `calls.csv` / `notes.csv` row (`YYYY-MM-DD HH:MM`, seconds allowed).
fn parse_time(s: &str) -> Option<NaiveDateTime> {
    let s = s.trim();
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M"))
        .ok()
}

/// A single timestamp, retaining the year for older records.
fn stamp_text(at: Option<NaiveDateTime>, raw: &str, now: NaiveDateTime, l: UiLanguage) -> String {
    let Some(at) = at else { return raw.trim().to_string() };
    if matches!((now.date() - at.date()).num_days(), 0 | 1) {
        return clock_day(at, now, l);
    }
    format!("{} · {}", short_day(at.date(), now.date(), l), at.format("%H:%M"))
}

// ---- the list model ----------------------------------------------------------------------------------------------

/// The work-queue chips. Everything but Bugün is one plain list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
enum Chip {
    #[default]
    Today,
    Stale,
    OnHold,
    NoNumber,
    All,
}

/// The order of Tümü.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
enum Sort {
    /// By when the contact comes up next (overdue first); undated ones by last contact.
    #[default]
    Date,
    /// The most recent contact first; never contacted last.
    LastContact,
    Name,
}

/// The sections of Bugün, in work order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Group {
    Awaiting,
    Promised,
    FollowUp,
    Quota,
    /// Contacted today; folded at the end.
    Touched,
}

impl Group {
    fn label(self, l: UiLanguage) -> &'static str {
        t(
            l,
            match self {
                Self::Awaiting => "list.sec_awaiting",
                Self::Promised => "list.sec_promised",
                Self::FollowUp => "list.sec_followup",
                Self::Quota => "list.sec_quota",
                Self::Touched => "list.sec_touched",
            },
        )
    }

    fn color(self) -> Color32 {
        match self {
            Self::Awaiting => RED,
            Self::Promised => WARN,
            Self::FollowUp => ACCENT,
            Self::Quota => MUTED,
            Self::Touched => GREEN,
        }
    }
}

/// The Bugün section of a contact that is still to be done today.
fn group_of_followup(f: &Followup, touched: bool) -> Option<Group> {
    if touched || !f.due_today {
        return None;
    }
    match f.section {
        Section::AwaitingReply => Some(Group::Awaiting),
        Section::Promised => Some(Group::Promised),
        Section::FollowUp => Some(Group::FollowUp),
        Section::Stale if f.quota => Some(Group::Quota),
        _ => None,
    }
}

/// One line of the shown list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Header(Group, usize),
    Row(usize),
}

/// Counts for the chips and the progress line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    /// Still to be done today (the four Bugün sections).
    due: usize,
    /// Contacted today.
    touched: usize,
    stale: usize,
    on_hold: usize,
    /// Active contacts without a number.
    no_number: usize,
    all: usize,
    /// Coming up tomorrow (for the "all done" panel).
    tomorrow: usize,
}

/// What every view of one snapshot shares; rebuilt when the snapshot or the day changes.
struct Model {
    key: (u64, NaiveDate),
    /// Folded names, for sorting without allocating.
    names: Vec<String>,
    touched: Rc<Vec<bool>>,
    counts: Counts,
}

impl Model {
    fn build(list: &ListSnapshot, today: NaiveDate) -> Self {
        let rows = &list.rows;
        let touched: Vec<bool> = rows.iter().map(|r| touched_on(&r.followup, today)).collect();
        let mut c = Counts { all: rows.len(), ..Counts::default() };
        let tomorrow = today + Dur::days(1);
        for (r, &done) in rows.iter().zip(&touched) {
            let f = &r.followup;
            c.due += usize::from(group_of_followup(f, done).is_some());
            c.touched += usize::from(done);
            c.stale += usize::from(f.section == Section::Stale);
            c.on_hold += usize::from(f.section == Section::OnHold);
            c.no_number += usize::from(!r.has_number && f.section != Section::Closed);
            c.tomorrow += usize::from(
                !f.due_today
                    && f.next_date == Some(tomorrow)
                    && !matches!(f.section, Section::OnHold | Section::Closed),
            );
        }
        Self {
            key: (list.revision, today),
            names: rows.iter().map(|r| fold(&r.summary.name)).collect(),
            touched: Rc::new(touched),
            counts: c,
        }
    }

    /// Work order: section, then the engine's order inside it, then name, then file order.
    fn work_cmp(&self, rows: &[ListRow], a: usize, b: usize) -> Ordering {
        let (x, y) = (&rows[a].followup, &rows[b].followup);
        (x.section, x.order).cmp(&(y.section, y.order)).then_with(|| self.names[a].cmp(&self.names[b])).then(a.cmp(&b))
    }

    /// Tümü by date: when the contact comes up next, overdue first; then the undated ones, never contacted first
    /// (the newest added first), then by last contact, newest first. Closed contacts last.
    fn date_cmp(&self, rows: &[ListRow], a: usize, b: usize) -> Ordering {
        let (x, y) = (&rows[a].followup, &rows[b].followup);
        let closed = |f: &Followup| f.section == Section::Closed;
        closed(x).cmp(&closed(y)).then_with(|| match (x.next_date, y.next_date) {
            (Some(p), Some(q)) => p.cmp(&q).then_with(|| self.work_cmp(rows, a, b)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => {
                let at = |f: &Followup| f.last_contact.as_ref().map(|c| c.at);
                match (at(x), at(y)) {
                    (None, None) => b.cmp(&a),
                    (None, Some(_)) => Ordering::Less,
                    (Some(_), None) => Ordering::Greater,
                    (Some(p), Some(q)) => q.cmp(&p).then(b.cmp(&a)),
                }
            }
        })
    }

    /// The most recent contact first; never contacted last, the newest added first.
    fn last_cmp(rows: &[ListRow], a: usize, b: usize) -> Ordering {
        let at = |i: usize| rows[i].followup.last_contact.as_ref().map(|c| c.at);
        at(b).cmp(&at(a)).then(b.cmp(&a))
    }
}

/// Everything that decides which rows are shown, and in what order.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ViewKey {
    revision: u64,
    today: NaiveDate,
    query: String,
    chip: Chip,
    status: Option<String>,
    sort: Sort,
    selected: Option<String>,
    touched_open: bool,
}

/// The shown list of one view. A query searches the whole list whatever chip is on. The open row stays in the list
/// even when it no longer matches the view (its status or date was just changed), so it does not vanish under the
/// user's hand.
fn build_items(rows: &[ListRow], m: &Model, v: &ViewKey) -> Vec<Item> {
    let work = |idx: &mut Vec<usize>| idx.sort_by(|&a, &b| m.work_cmp(rows, a, b));
    let mut items = Vec::new();
    let searching = !v.query.trim().is_empty();
    if searching {
        let (q, digits) = (fold(v.query.trim()), phone_digits(&v.query));
        let mut idx: Vec<usize> = (0..rows.len()).filter(|&i| matches_query(&rows[i], &q, digits.as_deref())).collect();
        work(&mut idx);
        items.extend(idx.into_iter().map(Item::Row));
    }
    match v.chip {
        _ if searching => {}
        Chip::Today => {
            let groups = [Group::Awaiting, Group::Promised, Group::FollowUp, Group::Quota];
            let mut parts: [Vec<usize>; 4] = Default::default();
            for (i, r) in rows.iter().enumerate() {
                if let Some(g) = group_of_followup(&r.followup, m.touched[i])
                    && let Some(p) = groups.iter().position(|x| *x == g)
                {
                    parts[p].push(i);
                }
            }
            for (g, mut idx) in groups.into_iter().zip(parts) {
                if idx.is_empty() {
                    continue;
                }
                work(&mut idx);
                items.push(Item::Header(g, idx.len()));
                items.extend(idx.into_iter().map(Item::Row));
            }
            let mut done: Vec<usize> = (0..rows.len()).filter(|&i| m.touched[i]).collect();
            if !done.is_empty() {
                done.sort_by(|&a, &b| Model::last_cmp(rows, a, b));
                items.push(Item::Header(Group::Touched, done.len()));
                if v.touched_open {
                    items.extend(done.into_iter().map(Item::Row));
                }
            }
        }
        Chip::Stale | Chip::NoNumber => {
            let keep = |r: &ListRow| match v.chip {
                Chip::Stale => r.followup.section == Section::Stale,
                _ => !r.has_number && r.followup.section != Section::Closed,
            };
            let mut idx: Vec<usize> = (0..rows.len()).filter(|&i| keep(&rows[i])).collect();
            work(&mut idx);
            items.extend(idx.into_iter().map(Item::Row));
        }
        Chip::OnHold => {
            let mut idx: Vec<usize> =
                (0..rows.len()).filter(|&i| rows[i].followup.section == Section::OnHold).collect();
            let later = |i: usize| !matches!(rows[i].followup.reason, Reason::MessageDue { .. });
            idx.sort_by(|&a, &b| later(a).cmp(&later(b)).then_with(|| m.work_cmp(rows, a, b)));
            items.extend(idx.into_iter().map(Item::Row));
        }
        Chip::All => {
            let status = v.status.as_deref().map(|s| fold(s.trim()));
            let mut idx: Vec<usize> = (0..rows.len())
                .filter(|&i| status.as_ref().is_none_or(|s| fold(rows[i].summary.status.trim()) == *s))
                .collect();
            match v.sort {
                Sort::Date => idx.sort_by(|&a, &b| m.date_cmp(rows, a, b)),
                Sort::LastContact => idx.sort_by(|&a, &b| Model::last_cmp(rows, a, b)),
                Sort::Name => idx.sort_by(|&a, &b| m.names[a].cmp(&m.names[b]).then(a.cmp(&b))),
            }
            items.extend(idx.into_iter().map(Item::Row));
        }
    }
    if let Some(sel) = v.selected.as_ref().and_then(|k| rows.iter().position(|r| r.key == *k))
        && !items.contains(&Item::Row(sel))
    {
        items.push(Item::Row(sel));
    }
    items
}

/// The row indexes of the shown list, in order (the headers left out).
fn row_indexes(items: &[Item]) -> Vec<usize> {
    items
        .iter()
        .filter_map(|it| match it {
            Item::Row(i) => Some(*i),
            Item::Header(..) => None,
        })
        .collect()
}

// ---- the form ----------------------------------------------------------------------------------------------------

/// How a contact happened, as the form's "Nasıl?" switch offers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum How {
    #[default]
    Phone,
    WhatsApp,
    InPerson,
}

impl How {
    fn channel(self) -> Channel {
        match self {
            Self::Phone => Channel::Phone,
            Self::WhatsApp => Channel::WhatsApp,
            Self::InPerson => Channel::InPerson,
        }
    }
}

/// Which of the contact's columns the form may write: the ones mapped in the settings. A mapped column the file
/// lacks is added by Muhatap on the first write (status, date, next step, interest), so a save never carries a field
/// the core refuses; an unmapped one is not offered at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Caps {
    status: bool,
    date: bool,
    next_step: bool,
    interest: bool,
}

/// Why the date field stops a save.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateProblem {
    /// The outcome needs a next call date and the field is empty.
    Missing,
    /// The text is not a date (or the outcome needs one and the stored text is not one).
    Unreadable,
    /// The day has passed: almost always a typo in the year.
    Past,
}

impl DateProblem {
    /// The line under the field.
    fn text(self, l: UiLanguage) -> &'static str {
        t(
            l,
            match self {
                Self::Missing => "list.date_needed",
                Self::Unreadable => "list.date_format",
                Self::Past => "list.date_past",
            },
        )
    }
}

/// How [`date_field`] shows its text, besides the day the text reads as.
#[derive(Debug, Clone, Copy, Default)]
struct DateLook {
    /// The text is empty or a date; red when not.
    ok: bool,
    /// A day before today: amber, with the day in full.
    past: bool,
    /// An unreadable stored date left as it was ([`Form::date_kept`]): amber, "Tarih okunamadı" on hover, and not the
    /// field's own reading of it, which the save does not use ("20.11" is not next year's 20.11).
    kept: bool,
    /// The outcome needs a date.
    required: bool,
}

/// The contact's stored values the form was filled with, to see what changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Stored {
    status: String,
    next_step: String,
    /// ISO, or the unreadable text of the cell.
    date: String,
    interests: Vec<String>,
}

/// The one form of the open contact: how it went, and the contact's own fields.
#[derive(Debug, Default)]
struct Form {
    how: How,
    reached: Option<bool>,
    outcome: String,
    note: String,
    status: String,
    next_step: String,
    /// As typed; the stored date is shown as `05.12.2026` (Turkish) or ISO.
    date: String,
    interests: Vec<String>,
    orig: Stored,
    /// The status the form showed before an outcome's effect picked one: put back when the outcome is unpicked.
    status_auto: Option<String>,
    /// The user picked the status by hand: it is sent even when it equals the stored one, so an outcome's effect
    /// cannot override it.
    status_pinned: bool,
    /// The overdue date a logged contact emptied (the rules take over), put back when nothing is logged any more.
    date_stash: Option<String>,
}

impl Form {
    fn load(c: &ContactSummary, date: &str, interests: Vec<String>, l: UiLanguage) -> Self {
        let orig =
            Stored { status: c.status.clone(), next_step: c.next_step.clone(), date: date.to_string(), interests };
        Self {
            status: orig.status.clone(),
            next_step: orig.next_step.clone(),
            date: date_for_field(date, l),
            interests: orig.interests.clone(),
            orig,
            ..Self::default()
        }
    }

    /// A newer copy of the same contact: each stored field follows it unless the user changed that field.
    fn refresh(&mut self, c: &ContactSummary, date: &str, interests: Vec<String>, l: UiLanguage, today: NaiveDate) {
        let new =
            Stored { status: c.status.clone(), next_step: c.next_step.clone(), date: date.to_string(), interests };
        if !self.status_changed() && !self.status_pinned {
            self.status = new.status.clone();
        }
        if !self.step_changed() {
            self.next_step = new.next_step.clone();
        }
        if !self.date_changed(today) && self.date_stash.is_none() {
            self.date = date_for_field(&new.date, l);
        }
        if !self.interest_changed() {
            self.interests = new.interests.clone();
        }
        self.orig = new;
    }

    fn status_changed(&self) -> bool {
        !same(&self.status, &self.orig.status)
    }

    fn step_changed(&self) -> bool {
        !same(&self.next_step, &self.orig.next_step)
    }

    /// Compared as dates, so `05.12.2026` in the field equals the stored `2026-12-05`. A stored value the store cannot
    /// read is compared as text, so typing it in full ("20.11.2027" for "20.11") is a change.
    fn date_changed(&self, today: NaiveDate) -> bool {
        if self.stored_unreadable() {
            return !same(&self.date, &self.orig.date);
        }
        date_key(&self.date, today) != date_key(&self.orig.date, today)
    }

    /// The stored date is set but the store cannot read it ("20.11" without a year, "20.11.26"): the row shows it as
    /// unreadable, so the form must not make a date of it either (next year's 20.11, or a past day).
    fn stored_unreadable(&self) -> bool {
        let d = self.orig.date.trim();
        !d.is_empty() && crate::leads::parse_date(d).is_none()
    }

    /// An unreadable stored date left as it was: it stays unreadable everywhere in the form, so it is not sent, not
    /// rolled into next year and not refused as a past day; the cell keeps it until the user types a date.
    fn date_kept(&self) -> bool {
        self.stored_unreadable() && same(&self.date, &self.orig.date)
    }

    fn interest_changed(&self) -> bool {
        let key = |v: &[String]| {
            let mut v: Vec<String> = v.iter().map(|s| fold(s.trim())).collect();
            v.sort();
            v
        };
        key(&self.interests) != key(&self.orig.interests)
    }

    /// Saving records a contact: a result was picked, or the contact was a message or a meeting. Never for a call
    /// dialled through the phone: its call card records it.
    fn logs_contact(&self, dialled: bool) -> bool {
        !dialled && (self.reached.is_some() || self.how != How::Phone)
    }

    /// Reached or not, as it is logged: a meeting is reached; a message nobody answered yet is not.
    fn reached_value(&self) -> bool {
        self.reached.unwrap_or(self.how == How::InPerson)
    }

    /// Unsaved input. The "Nasıl?" switch alone is not input: opening WhatsApp from a row and then leaving is fine.
    fn dirty(&self, today: NaiveDate) -> bool {
        self.reached.is_some()
            || !self.outcome.is_empty()
            || !self.note.trim().is_empty()
            || self.status_changed()
            || self.step_changed()
            || (self.date_changed(today) && self.date_stash.is_none())
            || self.interest_changed()
    }

    /// The outcome's effect asks for a date and the save would log it.
    fn needs_date(&self, profile: &Profile, dialled: bool) -> bool {
        self.logs_contact(dialled) && profile.needs_date(&self.outcome)
    }

    /// Why the date stops this save, if it does. An unreadable stored date that was not touched does not block saving
    /// the rest (also where the field would read it as a past day); a typed one must be a date; an outcome that needs
    /// a date must have a readable one; and a date this save writes (typed, or kept with a logged contact) must not be
    /// before today.
    fn date_problem(&self, today: NaiveDate, needs_date: bool, dialled: bool) -> Option<DateProblem> {
        let typed = self.date_changed(today);
        let read = if self.date_kept() { None } else { parse_date(&self.date, today) };
        match read {
            Some(d) if d < today && (typed || self.logs_contact(dialled)) => Some(DateProblem::Past),
            Some(_) => None,
            None if self.date.trim().is_empty() => needs_date.then_some(DateProblem::Missing),
            None => (typed || needs_date).then_some(DateProblem::Unreadable),
        }
    }

    /// The outcome chips the form shows now: the reached ones for a meeting or a reached contact, the others for a
    /// try nobody answered; none before Ulaştım / Ulaşamadım is picked, and none for a call the call card records.
    fn outcome_options<'a>(&self, p: &'a Profile, dialled: bool) -> Option<&'a [String]> {
        match (dialled, self.how, self.reached) {
            (true, ..) => None,
            (_, How::InPerson, _) | (_, _, Some(true)) => Some(&p.outcomes_reached),
            (_, _, Some(false)) => Some(&p.outcomes_not_reached),
            _ => None,
        }
    }

    /// What Save sends is what the form shows: an outcome whose chip is gone (the "Nasıl?" switch left Yüz yüze, the
    /// contact was dialled) is unpicked, and its status effect is put back. A dialled call's result is the call
    /// card's, so the form keeps no result of its own then.
    fn drop_hidden_outcome(&mut self, p: &Profile, statuses: &[(String, usize)], has_status: bool, dialled: bool) {
        let shown = self.outcome_options(p, dialled).is_some_and(|o| o.contains(&self.outcome));
        if !self.outcome.is_empty() && !shown {
            self.set_outcome("", p, statuses, has_status);
        }
        if dialled {
            self.reached = None;
        }
    }

    /// Picks an outcome (empty: none) and applies its effect to the form: the status it moves the contact to, and
    /// WhatsApp for "Mesaj attım". The previous outcome's status is put back first.
    fn set_outcome(&mut self, outcome: &str, profile: &Profile, statuses: &[(String, usize)], has_status: bool) {
        if let Some(before) = self.status_auto.take() {
            self.status = before;
        }
        self.outcome = outcome.to_string();
        let Some(effect) = profile.effect(outcome) else { return };
        if fold(effect.channel.trim()) == "whatsapp" && self.how == How::Phone {
            self.how = How::WhatsApp;
        }
        if !has_status || self.status_pinned {
            return;
        }
        let target = effect.status.trim();
        let from_ok = effect.only_from.is_empty()
            || effect.only_from.iter().any(|s| fold(s.trim()) == fold(self.orig.status.trim()));
        let known = profile.statuses.iter().any(|s| fold(s.trim()) == fold(target));
        if target.is_empty() || !from_ok || !known || fold(target) == fold(self.status.trim()) {
            return;
        }
        let spelled = statuses.iter().find(|(s, _)| fold(s) == fold(target)).map_or(target, |(s, _)| s.as_str());
        self.status_auto = Some(std::mem::replace(&mut self.status, spelled.to_string()));
    }

    /// The user picked a status chip.
    fn pick_status(&mut self, status: &str) {
        self.status = status.to_string();
        self.status_auto = None;
        self.status_pinned = true;
    }

    /// A logged contact handles the date it was promised for: an overdue (or today's) date the user did not touch
    /// is emptied, so the rules compute the next one; it comes back when nothing is logged any more. The stored date
    /// is read as the store reads it: one it cannot read is no promise of a day.
    fn sync_date(&mut self, dialled: bool, today: NaiveDate) {
        let stored = crate::leads::parse_date(&self.orig.date);
        if self.logs_contact(dialled) {
            if self.date_stash.is_none() && stored.is_some_and(|d| d <= today) && !self.date_changed(today) {
                self.date_stash = Some(std::mem::take(&mut self.date));
            }
        } else if let Some(old) = self.date_stash.take()
            && self.date.trim().is_empty()
        {
            self.date = old;
        }
    }

    /// What one press of Save sends, in order; unmapped columns are never sent.
    ///
    /// - A logged contact: the call (with the status and the date the field shows, changed or not, so an outcome
    ///   that needs a date gets the one kept for it; never an unreadable stored date left as it was) and, when the
    ///   next step, the interests or an emptied date changed too, one update for them.
    /// - Nothing logged: the text as a note, and one update of whatever stored field changed.
    fn plan(&self, key: &str, caps: Caps, dialled: bool, today: NaiveDate) -> Vec<Command> {
        let status =
            (caps.status && (self.status_changed() || self.status_pinned)).then(|| self.status.trim().to_string());
        let date = (caps.date && self.date_changed(today)).then(|| {
            let d = self.date.trim();
            iso_date(d, today).unwrap_or_else(|| d.to_string())
        });
        let step = (caps.next_step && self.step_changed()).then(|| self.next_step.trim().to_string());
        let interest = (caps.interest && self.interest_changed()).then(|| self.interests.join(", "));
        let note = self.note.trim().to_string();
        let key = key.to_string();
        let mut out = Vec::new();
        if self.logs_contact(dialled) {
            let cleared = date.as_deref() == Some("");
            let shown = (caps.date && !self.date_kept()).then(|| iso_date(&self.date, today)).flatten();
            let call = ManualCall {
                reached: self.reached_value(),
                outcome: self.outcome.clone(),
                note,
                next_call: shown.unwrap_or_default(),
                status: status.unwrap_or_default(),
                channel: self.how.channel().call_column().to_string(),
            };
            out.push(Command::LogCall { key: key.clone(), call });
            let patch = Patch { status: None, next_step: step, next_step_date: cleared.then(String::new), interest };
            if patch != Patch::default() {
                out.push(Command::UpdateContact { key, patch });
            }
        } else {
            if !note.is_empty() {
                out.push(Command::AddNote { key: key.clone(), text: note });
            }
            let status = status.filter(|_| self.status_changed());
            let patch = Patch { status, next_step: step, next_step_date: date, interest };
            if patch != Patch::default() {
                out.push(Command::UpdateContact { key, patch });
            }
        }
        out
    }

    /// The event this save would add, for previewing what the rules do next.
    fn event(&self, now: NaiveDateTime) -> ContactEvent {
        let reached = self.reached_value();
        ContactEvent {
            at: now,
            timed: true,
            channel: self.how.channel(),
            dir: Dir::Out,
            two_way: reached,
            attempt: !reached,
            summary: summary_text(&self.outcome, &self.note),
            source: EventSource::MuhatapCall,
            // The preview runs only while the date is empty.
            next_call: None,
            courtesy: None,
        }
    }
}

/// The interests in an interest cell: comma-separated.
fn split_interests(cell: &str) -> Vec<String> {
    cell.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// A cell of the contact's row by column name (case and Turkish letters ignored).
fn field<'a>(d: &'a Detail, column: &str) -> &'a str {
    let col = fold(column.trim());
    if col.is_empty() {
        return "";
    }
    d.fields.iter().find(|(k, _)| fold(k.trim()) == col).map_or("", |(_, v)| v.as_str())
}

/// What the rules will do when the date is left empty: "Boş bırakırsan sıradaki: 29.11 Cuma, 3. deneme".
fn preview_text(f: &Followup, today: NaiveDate, l: UiLanguage) -> String {
    match (f.section, f.next_date) {
        (Section::Closed, _) => t(l, "list.next_closed").to_string(),
        (_, Some(d)) if d <= today => t(l, "list.next_today").to_string(),
        (_, Some(d)) => {
            let mut when = day_week(d, today, l);
            if let Reason::UnreachedUntil { attempt, .. } = f.reason {
                when.push_str(&with_n(l, "list.next_try", attempt));
            }
            t(l, "list.next_rule").replace("{when}", &when)
        }
        (Section::Stale, None) => t(l, "list.next_stale").to_string(),
        _ => t(l, "list.next_none").to_string(),
    }
}

/// The rules gave up on the contact: every try of the ladder was made, or the follow-ups ran out.
fn gave_up(f: &Followup) -> bool {
    matches!(f.reason, Reason::GaveUpUnreached { .. } | Reason::CadenceDone { .. }) || f.attempts >= HOLD_AFTER_TRIES
}

/// What a sent write carried, so its part of the form is cleared once the core confirms it.
#[derive(Debug, Default)]
struct Sent {
    /// The note text of the call or the note.
    note: String,
    /// The status, next step, date and interests as written, for the fields the write carried.
    status: Option<String>,
    next_step: Option<String>,
    date: Option<String>,
    interest: Option<String>,
}

/// The correction form of one call record in the history.
struct FixForm {
    old: CallRecord,
    reached: Option<bool>,
    outcome: String,
    note: String,
    next_call: String,
    /// "Remove" was pressed once; the next press removes the record.
    confirm_delete: bool,
}

impl FixForm {
    fn open(r: &CallRecord, l: UiLanguage) -> Self {
        Self {
            old: r.clone(),
            reached: r.reached,
            outcome: r.outcome.clone(),
            note: r.note.clone(),
            next_call: date_for_field(&r.next_call, l),
            confirm_delete: false,
        }
    }

    fn changed(&self, today: NaiveDate) -> bool {
        let o = &self.old;
        self.reached != o.reached
            || !same(&self.outcome, &o.outcome)
            || !same(&self.note, &o.note)
            || date_key(&self.next_call, today) != date_key(&o.next_call, today)
    }

    /// The correction: every field as the form shows it (`reached` only for a call logged by hand).
    fn fix(&self, today: NaiveDate) -> CallFix {
        let next = self.next_call.trim();
        CallFix {
            reached: if is_manual_call(&self.old) { self.reached } else { None },
            outcome: Some(self.outcome.trim().to_string()),
            note: Some(self.note.trim().to_string()),
            next_call: Some(iso_date(next, today).unwrap_or_else(|| next.to_string())),
            delete: false,
        }
    }
}

/// What a list command asked the core for, so its notice can settle it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    /// A write of one of the forms: its notice clears that form, or keeps it.
    Write(ListOp),
    /// A call through the phone to this contact: a refusal gives the form its result chips back.
    Dial(String),
    /// Anything else (opening WhatsApp): the notice is only shown.
    Other,
}

/// The list command sent to the core and not answered yet.
#[derive(Debug)]
struct Waiting {
    /// Its [`Command::List`] id, which its notice carries.
    id: u64,
    asked: Asked,
}

/// A contact dialled through the phone: its call card records the call, so the form hides the result until the
/// record is in the contact's history, the dial failed, or the user says they did not call.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Dialled {
    key: String,
    at: NaiveDateTime,
    /// The contact's outgoing phone records from the dial's minute on that its history already had at dial time (an
    /// earlier call or a call logged by hand in the same minute): the call card's record is one more.
    before: usize,
}

/// The tab's forms, for sending Ctrl+Enter to the one the cursor is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FormKind {
    /// The open contact's form.
    Main,
    /// The correction of a call record.
    Fix,
    /// "+ Kişi ekle".
    Add,
}

impl FormKind {
    /// The names of the form's text fields (see [`field_id`]).
    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Main => &["note", "date", "step"],
            Self::Fix => &["note", "date"],
            Self::Add => &["number", "name", "note"],
        }
    }
}

/// The id of text field `name` of `form` for contact `key` ("" for the add form).
fn field_id(form: FormKind, name: &str, key: &str) -> Id {
    Id::new(("list-field", form, name, key))
}

/// The start of `t`'s minute: `calls.csv` keeps minutes, so a record says no more than that.
/// A redial within this time of an earlier dial whose record has not come yet counts from that dial (see
/// [`ListUi::dial`]); an older one was never confirmed on the phone and is forgotten.
const REDIAL_JOINS: Dur = Dur::minutes(5);

fn minute_of(t: NaiveDateTime) -> NaiveDateTime {
    t.with_second(0).and_then(|t| t.with_nanosecond(0)).unwrap_or(t)
}

/// The outgoing phone calls in the contact's history from the minute of `since` on (`calls.csv` keeps minutes).
fn calls_since(d: &Detail, since: NaiveDateTime) -> usize {
    let from = minute_of(since);
    d.calls
        .iter()
        .filter(|c| {
            c.direction == Direction::Outgoing
                && Channel::from_call_column(&c.channel) == Channel::Phone
                && parse_time(&c.time).is_some_and(|t| t >= from)
        })
        .count()
}

/// The call card's record of the dialled call is in the contact's history: one more outgoing phone call from the
/// dial's minute on than there was at dial time, so an earlier record of the same minute does not count.
fn call_recorded(d: &Detail, dial: &Dialled) -> bool {
    calls_since(d, dial.at) > dial.before
}

#[derive(Default)]
struct AddForm {
    number: String,
    name: String,
    interest: String,
    note: String,
}

/// One entry of the open contact's timeline.
enum Entry<'a> {
    Call(&'a CallRecord, Option<&'a ArchiveInfo>),
    Note(&'a Note),
    /// From the external history file.
    Event(&'a ContactEvent),
    /// An archive folder without its call record.
    Archive(&'a ArchiveInfo),
}

/// Whether `a` is the archive folder of call `c`: by its folder, else by its start minute.
fn archive_of(c: &CallRecord, a: &ArchiveInfo) -> bool {
    let rel = c.archive.trim().replace('\\', "/");
    if !rel.is_empty() {
        return a.folder.replace('\\', "/").trim_end_matches('/').ends_with(rel.trim_end_matches('/'));
    }
    a.start.get(..16).is_some_and(|s| c.time.get(..16) == Some(s))
}

/// Calls, notes, external history events and archive folders, merged, newest first.
fn timeline(d: &Detail) -> Vec<(Option<NaiveDateTime>, Entry<'_>)> {
    let mut used = vec![false; d.archives.len()];
    let mut out = Vec::new();
    for c in &d.calls {
        let a = (0..d.archives.len()).find(|&i| !used[i] && archive_of(c, &d.archives[i]));
        if let Some(i) = a {
            used[i] = true;
        }
        out.push((parse_time(&c.time), Entry::Call(c, a.map(|i| &d.archives[i]))));
    }
    out.extend(d.notes.iter().map(|n| (parse_time(&n.time), Entry::Note(n))));
    out.extend(d.events.iter().filter(|e| e.source == EventSource::History).map(|e| (Some(e.at), Entry::Event(e))));
    out.extend(
        d.archives.iter().zip(&used).filter(|(_, u)| !**u).map(|(a, _)| (parse_time(&a.start), Entry::Archive(a))),
    );
    out.sort_by_key(|e| std::cmp::Reverse(e.0));
    out
}

// ---- the tab -----------------------------------------------------------------------------------------------------

/// Everything the tab needs besides its own state.
pub struct ListEnv<'a> {
    pub lang: UiLanguage,
    pub config: &'a Config,
}

/// What Call can do on this computer right now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Dial {
    /// A phone is connected and dialling is on.
    Ready,
    /// Not now; the text says why (phone not connected yet, dialling off in Settings).
    Off(String),
    /// No phone at all: the list is where hand-dialled calls are logged.
    Manual,
}

impl Dial {
    fn of(st: &AppState, config: &Config, l: UiLanguage) -> Self {
        if !config.phone.enabled || st.connection == Connection::Off {
            return Self::Manual;
        }
        match &st.connection {
            Connection::Connected { .. } if config.phone.dial_mode == DialMode::Off => {
                Self::Off(t(l, "list.dial_mode_off").to_string())
            }
            Connection::Connected { .. } => Self::Ready,
            Connection::Failed { reason, .. } => Self::Off(reason.text(l)),
            Connection::Searching => Self::Off(t(l, "list.dial_searching").to_string()),
            Connection::NeedsAdb | Connection::Off => Self::Off(t(l, "list.dial_no_phone").to_string()),
        }
    }
}

/// What a row paints with, computed once per frame.
struct RowCtx<'a> {
    l: UiLanguage,
    now: NaiveDateTime,
    cc: &'a str,
    has_status: bool,
    /// Pill labels of the `contacts.shown` columns, in order.
    labels: Vec<String>,
    dial: Dial,
    wide: bool,
    /// The row whose number was just copied: its copy button says so for a moment.
    copied: Option<String>,
}

/// What a click on a row asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowAction {
    None,
    Toggle,
    Call,
    /// Phone-less: "Aradım" opens the form to log a hand-dialled call.
    Called,
    WhatsApp,
    Copy,
}

/// Keys pressed this frame that the tab acts on.
#[derive(Debug, Default, Clone, Copy)]
struct Keys {
    find: bool,
    /// Ctrl+Enter, for the form the cursor is in (the open contact's when it is in no text field).
    save: Option<FormKind>,
    dial: bool,
    up: bool,
    down: bool,
    enter: bool,
    esc: bool,
}

struct Cache {
    key: ViewKey,
    items: Rc<Vec<Item>>,
}

/// State of the tab.
#[derive(Default)]
pub struct ListUi {
    query: String,
    chip: Chip,
    /// Under Tümü: only this status.
    status: Option<String>,
    sort: Sort,
    /// The first non-empty list was looked at; an empty Bugün then fell back to Tümü, once (0.8).
    chip_resolved: bool,
    /// "Bugün görüşülenler" is unfolded.
    touched_open: bool,
    model: Option<Model>,
    cache: Option<Cache>,
    /// Key of the open contact.
    selected: Option<String>,
    /// Key of the row the arrow keys are on.
    cursor: Option<String>,
    /// Scroll the cursor row into view.
    scroll_cursor: bool,
    /// After a save closed the row: put the cursor on the row now at this place in the list.
    cursor_at: Option<usize>,
    /// The list revision the selection was last checked against.
    rows_checked: u64,
    /// The contact the core had open that was last taken as the selection.
    adopted: Option<String>,
    /// Scroll the open row into view (it was opened by the core, not by a click).
    reveal: bool,
    add_open: bool,
    add: AddForm,
    form: Form,
    sent_call: Option<Sent>,
    sent_note: Option<Sent>,
    sent_update: Option<Sent>,
    /// The rest of one Save, sent one at a time: each waits for the previous write's confirmation, and goes only if
    /// that one went through.
    queue: Vec<Command>,
    /// List commands waiting for their turn (see [`ListUi::pump`]).
    outbox: VecDeque<(Asked, Command)>,
    /// The list command sent and not answered yet.
    waiting: Option<Waiting>,
    /// The id of the last list command sent.
    last_id: u64,
    /// A Save is going out from this place in the list; when all of it is confirmed and nothing new was typed, the
    /// row closes.
    closing: Option<usize>,
    /// Which loaded detail the form was filled from: (key, revision).
    seen: Option<(String, u64)>,
    /// The last good detail, shown while a reload fails (the file is held by another program for a moment).
    last_detail: Option<Arc<DetailView>>,
    /// A call record being corrected.
    fixing: Option<FixForm>,
    /// Newest notice `seq` seen.
    latest_seq: u64,
    /// Notices up to this `seq` are hidden: the user sent a command after them.
    hide_upto: u64,
    notice_seq: u64,
    notice_at: Option<Instant>,
    /// Newest notice whose `select` was acted on.
    select_seq: u64,
    /// Another contact was asked for while this one has unsaved input: its key, until the user decides.
    switch_to: Option<String>,
    /// The form of this contact opens with this "Nasıl?" (the row's WhatsApp button).
    preset: Option<(String, How)>,
    /// Contacts dialled through the phone, whichever row is open: their call cards record the calls, so their forms
    /// hide the result. Kept apart from the open row, so closing or switching rows never brings the result back
    /// while the call goes on.
    dialled: Vec<Dialled>,
    /// Ctrl+Enter was pressed for this form: it saves when it can.
    save_key: Option<FormKind>,
    /// The row whose number was copied, and when: its button reads "Kopyalandı" for a moment.
    copied: Option<(String, Instant)>,
    /// Under Tümü: the statuses that are not in the profile are shown (folded into "Diğer (n)" otherwise).
    others_open: bool,
    import_request: bool,
    /// The contacts file the list reads, for the welcome panel: the (data folder, file) it was built from, and it.
    contacts_path: Option<((Option<PathBuf>, String), PathBuf)>,
}

impl ListUi {
    pub fn ui(&mut self, ui: &mut Ui, st: &AppState, env: &ListEnv, out: &mut Vec<Command>) {
        let l = env.lang;
        let sent_before = out.len();
        let now = Local::now().naive_local();
        let today = now.date();
        let list = st.list.clone();
        self.latest_seq = st.list_notice.as_ref().map_or(0, |n| n.seq);
        self.settle_pending(st, today);
        // The core names a contact to show (one just added, or the one a number already belonged to).
        if let Some(n) = &st.list_notice
            && n.seq > self.select_seq
        {
            self.select_seq = n.seq;
            if let Some(k) = n.select.clone() {
                self.request_select(k, today, out);
                self.reveal = true;
            }
        }
        if self.rows_checked != list.revision {
            self.rows_checked = list.revision;
            if self.selected.as_ref().is_some_and(|k| !list.rows.iter().any(|r| r.key == *k)) {
                self.deselect();
            }
        }
        // A contact the core opened by itself (for example at start) becomes the open row, once.
        if let Some(d) = &st.detail
            && self.adopted.as_deref() != Some(d.key.as_str())
        {
            self.adopted = Some(d.key.clone());
            if self.selected.is_none() && list.rows.iter().any(|r| r.key == d.key) {
                self.selected = Some(d.key.clone());
                self.cursor = Some(d.key.clone());
            }
        }

        if self.model.as_ref().is_none_or(|m| m.key != (list.revision, today)) {
            self.model = Some(Model::build(&list, today));
        }
        let counts = self.model.as_ref().map(|m| m.counts).unwrap_or_default();
        if !self.chip_resolved && !list.rows.is_empty() && !st.loading {
            // Resolved once, never per frame: the list must not flip between Tümü and Bugün under the user's hand.
            self.chip_resolved = true;
            if self.chip == Chip::Today && counts.due == 0 && counts.touched == 0 {
                self.chip = Chip::All;
            }
        }
        let keys = self.read_keys(ui);
        let items = self.items(&list, today);
        if let Some(pos) = self.cursor_at.take() {
            let rows = row_indexes(&items);
            if let Some(&i) = rows.get(pos.min(rows.len().saturating_sub(1))) {
                self.cursor = Some(list.rows[i].key.clone());
                self.scroll_cursor = true;
            }
        }
        let rc = RowCtx {
            l,
            now,
            cc: &env.config.default_country_code,
            has_status: list.has_status,
            labels: env.config.contacts.shown.iter().map(|c| column_label(c, env.config, l)).collect(),
            dial: Dial::of(st, env.config, l),
            wide: ui.available_width() >= WIDE_ROW,
            copied: self.copied_key(ui),
        };
        self.apply_keys(ui, keys, &list, &items, &rc, today, out);

        self.search_bar(ui, l);
        self.progress(ui, &list, counts, now, l);
        self.chips(ui, &list, counts, env, today);
        self.notice(ui, st);
        self.banners(ui, &list, l);
        self.switch_bar(ui, l, out);
        if self.add_open {
            self.add_form(ui, env);
        }
        ui.add_space(4.0);
        if list.rows.is_empty() {
            if st.loading {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| ui.label(theme::muted(t(l, "list.loading"))));
            } else if list.error.is_none() {
                self.welcome(ui, env);
            }
        } else {
            self.rows(ui, st, &items, counts, &rc, env, out);
        }
        self.pump(out);
        if out.len() > sent_before {
            self.hide_upto = self.latest_seq;
        }
    }

    /// The key of the row whose number was copied less than [`COPIED_MS`] ago.
    fn copied_key(&self, ui: &Ui) -> Option<String> {
        let (key, at) = self.copied.as_ref()?;
        let left = Duration::from_millis(COPIED_MS).saturating_sub(at.elapsed());
        if left.is_zero() {
            return None;
        }
        ui.ctx().request_repaint_after(left);
        Some(key.clone())
    }

    /// The user asked for the import dialog from the welcome panel; the app opens it and clears this.
    pub fn take_import_request(&mut self) -> bool {
        std::mem::take(&mut self.import_request)
    }

    /// The shown list, rebuilt only when the snapshot, the day, the query, the chip, the status, the sort, the open
    /// row or the fold changes.
    fn items(&mut self, list: &ListSnapshot, today: NaiveDate) -> Rc<Vec<Item>> {
        let key = ViewKey {
            revision: list.revision,
            today,
            query: self.query.trim().to_string(),
            chip: self.chip,
            status: if self.chip == Chip::All { self.status.clone() } else { None },
            sort: self.sort,
            selected: self.selected.clone(),
            touched_open: self.touched_open,
        };
        if let Some(c) = self.cache.as_ref().filter(|c| c.key == key) {
            return c.items.clone();
        }
        let Some(model) = self.model.as_ref() else { return Rc::default() };
        let items = Rc::new(build_items(&list.rows, model, &key));
        self.cache = Some(Cache { key, items: items.clone() });
        items
    }

    fn read_keys(&mut self, ui: &Ui) -> Keys {
        let ctx = ui.ctx();
        // The arrows and Enter belong to the list unless a text field other than the search box has the keyboard.
        let search = Id::new(SEARCH_ID);
        let field = ctx.memory(|m| m.focused()).filter(|&id| TextEdit::load_state(ctx, id).is_some());
        let typing = field.is_some_and(|id| id != search);
        // Ctrl+Enter saves the form the cursor is in; from no text field at all (a chip click takes the focus), the
        // correction or the add form while one is open, else the open contact's.
        let save_to = match field {
            None => Some(self.unfocused_form()),
            Some(id) => [FormKind::Main, FormKind::Fix, FormKind::Add].into_iter().find(|&f| self.owns(f, id)),
        };
        ctx.input_mut(|i| Keys {
            find: i.consume_key(Modifiers::COMMAND, Key::F),
            save: i.consume_key(Modifiers::COMMAND, Key::Enter).then_some(save_to).flatten(),
            dial: i.consume_key(Modifiers::COMMAND, Key::D),
            up: !typing && i.consume_key(Modifiers::NONE, Key::ArrowUp),
            down: !typing && i.consume_key(Modifiers::NONE, Key::ArrowDown),
            enter: !typing && i.consume_key(Modifiers::NONE, Key::Enter),
            esc: i.key_pressed(Key::Escape),
        })
    }

    /// The form Ctrl+Enter saves when no text field has the keyboard: the one the user opened on top of the contact's
    /// form (the correction first, then "+ Kişi ekle"), so a chip picked there is not saved as a contact of the main
    /// form.
    fn unfocused_form(&self) -> FormKind {
        if self.fixing.is_some() {
            FormKind::Fix
        } else if self.add_open {
            FormKind::Add
        } else {
            FormKind::Main
        }
    }

    /// Text field `id` is one of `form`'s.
    fn owns(&self, form: FormKind, id: Id) -> bool {
        let key = if form == FormKind::Add { "" } else { self.selected.as_deref().unwrap_or("") };
        form.fields().iter().any(|name| field_id(form, name, key) == id)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_keys(
        &mut self,
        ui: &Ui,
        keys: Keys,
        list: &ListSnapshot,
        items: &[Item],
        rc: &RowCtx,
        today: NaiveDate,
        out: &mut Vec<Command>,
    ) {
        if keys.find {
            ui.ctx().memory_mut(|m| m.request_focus(Id::new(SEARCH_ID)));
        }
        if keys.esc {
            if !self.query.is_empty() {
                self.query.clear();
            } else if self.selected.is_some() && !self.has_unsaved(today) {
                self.deselect();
            }
        }
        if keys.up || keys.down {
            let rows = row_indexes(items);
            let at = self.cursor.as_ref().and_then(|k| rows.iter().position(|&i| list.rows[i].key == *k));
            let next = match (at, keys.down) {
                (None, _) => Some(0),
                (Some(p), true) => Some((p + 1).min(rows.len().saturating_sub(1))),
                (Some(p), false) => Some(p.saturating_sub(1)),
            };
            if let Some(&i) = next.and_then(|p| rows.get(p)) {
                self.cursor = Some(list.rows[i].key.clone());
                self.scroll_cursor = true;
            }
        }
        if keys.enter {
            // The cursor counts only on a shown row the search (if any) found: the open row stays in the list while
            // searching, and a cursor left on a row the search hides would open it out of sight.
            let rows = row_indexes(items);
            let (q, digits) = (fold(self.query.trim()), phone_digits(&self.query));
            let found = |i: &&usize| matches_query(&list.rows[**i], &q, digits.as_deref());
            let at_cursor =
                self.cursor.as_ref().and_then(|k| rows.iter().filter(found).find(|&&i| list.rows[i].key == *k));
            if let Some(&i) = at_cursor.or_else(|| rows.iter().find(found)) {
                let k = list.rows[i].key.clone();
                self.cursor = Some(k.clone());
                self.request_select(k, today, out);
            }
        }
        if keys.dial
            && rc.dial == Dial::Ready
            && let Some(k) = self.selected.clone().or_else(|| self.cursor.clone())
            && list.rows.iter().any(|r| r.key == k && r.has_number)
        {
            self.dial(k, rc.now, out);
        }
        self.save_key = keys.save;
    }

    /// Unsaved input in the open contact's form or in a correction.
    fn has_unsaved(&self, today: NaiveDate) -> bool {
        if self.selected.is_none() || self.seen.is_none() {
            return false;
        }
        self.form.dirty(today) || self.fixing.as_ref().is_some_and(|f| f.changed(today))
    }

    /// Opens another contact; with unsaved input the user is asked first (see [`ListUi::switch_bar`]).
    fn request_select(&mut self, key: String, today: NaiveDate, out: &mut Vec<Command>) {
        if self.selected.as_deref() == Some(key.as_str()) {
            return;
        }
        if self.has_unsaved(today) {
            self.switch_to = Some(key);
        } else {
            self.switch_to = None;
            self.select(key.clone());
            out.push(Command::LoadDetail { key });
        }
    }

    /// The question shown while a switch waits: leave the unsaved input, or stay.
    fn switch_bar(&mut self, ui: &mut Ui, l: UiLanguage, out: &mut Vec<Command>) {
        let Some(key) = self.switch_to.clone() else { return };
        theme::panel(ui, |ui| {
            ui.label(RichText::new(t(l, "list.unsaved")).color(ACCENT));
            ui.horizontal(|ui| {
                if theme::button(ui, t(l, "list.unsaved_leave")).clicked() {
                    self.switch_to = None;
                    self.select(key.clone());
                    out.push(Command::LoadDetail { key: key.clone() });
                }
                if theme::primary_button(ui, t(l, "list.unsaved_stay")).clicked() {
                    self.switch_to = None;
                    if self.preset.as_ref().is_some_and(|(k, _)| *k == key) {
                        self.preset = None;
                    }
                }
            });
        });
    }

    fn select(&mut self, key: String) {
        self.cursor = Some(key.clone());
        self.selected = Some(key);
        self.seen = None;
        self.form = Form::default();
        self.fixing = None;
        self.closing = None;
    }

    fn deselect(&mut self) {
        self.selected = None;
        self.seen = None;
        self.form = Form::default();
        self.fixing = None;
        self.closing = None;
        self.switch_to = None;
    }

    /// Dials the contact through the phone and opens its row; the call card will record the call, so the contact's
    /// form hides the result from now on, also when the row opens only after the user decided about unsaved input.
    fn dial(&mut self, key: String, now: NaiveDateTime, out: &mut Vec<Command>) {
        self.enqueue(Asked::Dial(key.clone()), Command::DialContact { key: key.clone() });
        // The history shown last for this contact: its records from the dial's minute on are not this call's.
        let known = self.last_detail.as_ref().filter(|v| v.key == key).and_then(|v| v.detail.as_ref());
        // A recent dial of this contact whose record has not come yet (R3): its card writes that record only when
        // this call's card replaces it, stamped with the minute that call was answered on the phone, which may be
        // after the first press of Ara. So this dial counts from the earlier one and waits for one record more than
        // it knew. A dial the core took always gets a card and so a record; at worst the flag waits for "Aramadım".
        let replaced = self.dialled.iter().find(|d| d.key == key && now - d.at <= REDIAL_JOINS).cloned();
        self.dialled.retain(|d| d.key != key);
        let (at, before) = match replaced {
            Some(old) => (old.at, known.map_or(0, |d| calls_since(d, old.at)).max(old.before + 1)),
            None => (now, known.map_or(0, |d| calls_since(d, now))),
        };
        self.dialled.push(Dialled { key: key.clone(), at, before });
        self.request_select(key, now.date(), out);
    }

    fn is_dialled(&self, key: &str) -> bool {
        self.dialled.iter().any(|d| d.key == key)
    }

    /// Ends the dial of `key` once its call card's record is in the shown history `d`: the form is for the next
    /// contact again.
    fn end_recorded_dial(&mut self, key: &str, d: &Detail) {
        if self.dialled.iter().any(|x| x.key == key && call_recorded(d, x)) {
            self.dialled.retain(|x| x.key != key);
        }
    }

    /// Queues a list command; [`ListUi::pump`] sends it in its turn.
    fn enqueue(&mut self, asked: Asked, cmd: Command) {
        self.outbox.push_back((asked, cmd));
    }

    /// Sends the next list command once the core answered the last one. The core runs commands one after another,
    /// so this costs no time, and each notice then answers the one command out: a slow write is never overtaken by
    /// another command's notice, and the tab never has to guess from a timeout.
    fn pump(&mut self, out: &mut Vec<Command>) {
        if self.waiting.is_some() {
            return;
        }
        let Some((asked, cmd)) = self.outbox.pop_front() else { return };
        self.last_id += 1;
        let id = self.last_id;
        self.waiting = Some(Waiting { id, asked });
        out.push(Command::List { id, cmd: Box::new(cmd) });
    }

    /// A write of `op` is out or waiting for its turn.
    fn in_flight(&self, op: ListOp) -> bool {
        let is = |a: &Asked| *a == Asked::Write(op);
        self.waiting.as_ref().is_some_and(|w| is(&w.asked)) || self.outbox.iter().any(|(a, _)| is(a))
    }

    /// A write of the open contact's form is out or waiting: Save says "Kaydediliyor…" until it is answered.
    fn form_writing(&self) -> bool {
        !self.queue.is_empty() || [ListOp::Call, ListOp::Note, ListOp::Update].into_iter().any(|op| self.in_flight(op))
    }

    /// Settles the command out when its own notice came: clears the part of the form a confirmed write carried and
    /// sends the next write of the same Save, or keeps the rest of the Save in the form when it failed. Closes the
    /// row once the whole Save went through.
    fn settle_pending(&mut self, st: &AppState, today: NaiveDate) {
        let form_op = |op: ListOp| matches!(op, ListOp::Call | ListOp::Note | ListOp::Update);
        let notice = st.list_notice.as_ref();
        let answered = self.waiting.as_ref().is_some_and(|w| notice.is_some_and(|n| n.id == w.id));
        if answered && let (Some(w), Some(n)) = (self.waiting.take(), notice) {
            match w.asked {
                Asked::Write(op) => match settle(w.id, op, Some(n)) {
                    Settled::Done => {
                        self.finish(op);
                        if form_op(op) && !self.queue.is_empty() {
                            let next = self.queue.remove(0);
                            self.dispatch(next);
                        }
                    }
                    Settled::Failed | Settled::Waiting => {
                        if form_op(op) {
                            // The rest of that Save stays in the form: the user sees what is still unsaved and
                            // presses Save again.
                            self.queue.clear();
                            self.closing = None;
                        }
                    }
                },
                // A dial the core refused or that failed: the form offers the result again.
                Asked::Dial(key) if !n.ok => self.dialled.retain(|d| d.key != key),
                Asked::Dial(_) | Asked::Other => {}
            }
        }
        if let Some(pos) = self.closing
            && !self.form_writing()
        {
            self.closing = None;
            if !self.form.dirty(today) && self.fixing.is_none() && st.list_notice.as_ref().is_none_or(|n| n.ok) {
                // The work on this contact is done: close it and go on with the row that takes its place.
                self.deselect();
                self.cursor_at = Some(pos);
            }
        }
    }

    fn finish(&mut self, op: ListOp) {
        let sent = match op {
            ListOp::Call => {
                let f = &mut self.form;
                f.reached = None;
                f.outcome.clear();
                f.how = How::Phone;
                f.status_auto = None;
                f.status_pinned = false;
                f.date_stash = None;
                self.sent_call.take()
            }
            ListOp::Note => self.sent_note.take(),
            ListOp::Update => {
                self.form.status_pinned = false;
                self.sent_update.take()
            }
            ListOp::Add => {
                self.add = AddForm::default();
                self.add_open = false;
                None
            }
            ListOp::Fix => {
                self.fixing = None;
                None
            }
        };
        let Some(s) = sent else { return };
        let f = &mut self.form;
        if !s.note.is_empty() && f.note.trim() == s.note {
            f.note.clear();
        }
        // What was written is now the stored value; the next copy of the contact confirms it.
        if let Some(v) = s.status {
            f.orig.status = v;
        }
        if let Some(v) = s.next_step {
            f.orig.next_step = v;
        }
        if let Some(v) = s.date {
            f.orig.date = v;
        }
        if let Some(v) = s.interest {
            f.orig.interests = split_interests(&v);
        }
    }

    /// Sends one Save: the first write now, the rest one by one as each is confirmed.
    fn send(&mut self, plan: Vec<Command>, pos: Option<usize>) {
        let mut plan = plan.into_iter();
        if let Some(first) = plan.next() {
            self.dispatch(first);
        }
        self.queue = plan.collect();
        self.closing = pos;
    }

    /// Sends one write of the form and remembers what it carried.
    fn dispatch(&mut self, cmd: Command) {
        let op = match &cmd {
            Command::LogCall { call, .. } => {
                self.sent_call = Some(Sent {
                    note: call.note.clone(),
                    status: (!call.status.is_empty()).then(|| call.status.clone()),
                    date: (!call.next_call.is_empty()).then(|| call.next_call.clone()),
                    ..Sent::default()
                });
                ListOp::Call
            }
            Command::AddNote { text, .. } => {
                self.sent_note = Some(Sent { note: text.clone(), ..Sent::default() });
                ListOp::Note
            }
            Command::UpdateContact { patch, .. } => {
                self.sent_update = Some(Sent {
                    note: String::new(),
                    status: patch.status.clone(),
                    next_step: patch.next_step.clone(),
                    date: patch.next_step_date.clone(),
                    interest: patch.interest.clone(),
                });
                ListOp::Update
            }
            _ => {
                self.enqueue(Asked::Other, cmd);
                return;
            }
        };
        self.enqueue(Asked::Write(op), cmd);
    }

    // ---- top of the tab ----------------------------------------------------------------------------------------

    fn search_bar(&mut self, ui: &mut Ui, l: UiLanguage) {
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 130.0).max(160.0);
            let r = ui.add(
                TextEdit::singleline(&mut self.query)
                    .id(Id::new(SEARCH_ID))
                    .hint_text(theme::muted(t(l, "list.search_hint")))
                    .font(FontId::proportional(15.0))
                    .margin(Margin { left: 8, right: 30, top: 6, bottom: 6 })
                    .desired_width(w),
            );
            if !self.query.is_empty() {
                // Painted over the box's right margin, so it takes no room in the row.
                let at = Rect::from_center_size(pos2(r.rect.right() - 16.0, r.rect.center().y), Vec2::splat(22.0));
                let clear = ui.interact(at, Id::new("list-search-clear"), Sense::click());
                let label = t(l, "list.clear_search");
                clear.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
                let color = if clear.hovered() { TEXT } else { MUTED };
                ui.painter().text(at.center(), Align2::CENTER_CENTER, "\u{d7}", FontId::proportional(18.0), color);
                if clear.on_hover_text(label).clicked() {
                    self.query.clear();
                }
            }
            if theme::chip(ui, t(l, "list.add_btn"), self.add_open).clicked() {
                self.add_open = !self.add_open;
            }
        });
    }

    /// "Bugün 7 kişiyle görüşüldü · 17 kişi kaldı" and, with a history file, how old it is.
    fn progress(&mut self, ui: &mut Ui, list: &ListSnapshot, c: Counts, now: NaiveDateTime, l: UiLanguage) {
        if list.rows.is_empty() && list.history.is_none() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if !list.rows.is_empty() {
                let text = t(l, "list.progress")
                    .replace("{done}", &c.touched.to_string())
                    .replace("{left}", &c.due.to_string());
                ui.label(theme::hint(text));
            }
            let Some(h) = &list.history else { return };
            if !list.rows.is_empty() {
                ui.label(theme::hint("\u{b7}"));
            }
            match h.modified {
                Some(m) => {
                    let at = m.naive_local();
                    let old = (now - at).num_hours() >= HISTORY_OLD_HOURS;
                    let text = t(l, "list.history_file").replace("{when}", &clock_day(at, now, l));
                    let r = ui.label(RichText::new(text).size(13.0).color(if old { WARN } else { MUTED }));
                    let mut tip = Vec::new();
                    if old {
                        tip.push(t(l, "list.history_old").to_string());
                    }
                    if h.skipped_rows > 0 {
                        let n = i64::try_from(h.skipped_rows).unwrap_or(i64::MAX);
                        tip.push(plural(l, n, "list.history_skipped", "list.history_skipped_one"));
                    }
                    if !tip.is_empty() {
                        r.on_hover_text(tip.join("\n"));
                    }
                }
                None => {
                    let r = ui.label(RichText::new(t(l, "list.history_unreadable")).size(13.0).color(WARN));
                    if let Some(e) = &h.error {
                        r.on_hover_text(e.as_str());
                    }
                }
            }
        });
    }

    /// The work-queue chips and, under Tümü, the status chips and the sort switch. A chip whose count is 0 is
    /// hidden, except Bugün, Tümü and the one that is on.
    fn chips(&mut self, ui: &mut Ui, list: &ListSnapshot, c: Counts, env: &ListEnv, today: NaiveDate) {
        let l = env.lang;
        if list.rows.is_empty() {
            return;
        }
        ui.add_space(2.0);
        if !self.query.trim().is_empty() {
            let found = self.cache.as_ref().map_or(0, |c| c.items.len());
            ui.label(theme::hint(with_n(l, "list.found", found)));
            return;
        }
        let mut picked = None;
        ui.horizontal_wrapped(|ui| {
            for (chip, key, n) in [
                (Chip::Today, "list.chip_today", c.due),
                (Chip::Stale, "list.chip_stale", c.stale),
                (Chip::OnHold, "list.chip_on_hold", c.on_hold),
                (Chip::NoNumber, "list.chip_no_number", c.no_number),
                (Chip::All, "list.chip_all", c.all),
            ] {
                let on = self.chip == chip;
                if n == 0 && !on && !matches!(chip, Chip::Today | Chip::All) {
                    continue;
                }
                if theme::chip(ui, &format!("{} ({n})", t(l, key)), on).clicked() && !on {
                    picked = Some(chip);
                }
            }
        });
        if let Some(p) = picked {
            self.chip = p;
            self.chip_resolved = true;
            if p != Chip::All {
                self.status = None;
            }
            // Another chip is another list: the open row closes, unless it holds unsaved input.
            if !self.has_unsaved(today) {
                self.deselect();
            }
        }
        if self.chip != Chip::All {
            return;
        }
        let closed = &env.config.profile.closed_statuses;
        let is_closed = |s: &str| closed.iter().any(|c| fold(c.trim()) == fold(s.trim()));
        let profile = &env.config.profile.statuses;
        // With no statuses in the profile every status in the file is the user's own: none is "other".
        let in_profile =
            |s: &str| profile.is_empty() || is_closed(s) || profile.iter().any(|p| fold(p.trim()) == fold(s.trim()));
        if list.has_status {
            let mut status_pick = None;
            let mut toggle_others = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::hint(t(l, "list.status_label")));
                let shown = list.statuses.iter().filter(|(s, n)| !s.trim().is_empty() && *n > 0);
                let (known, other): (Vec<_>, Vec<_>) = shown.partition(|(s, _)| in_profile(s));
                let (open, done): (Vec<_>, Vec<_>) = known.into_iter().partition(|(s, _)| !is_closed(s));
                let on = |s: &str| self.status.as_deref().is_some_and(|x| fold(x) == fold(s));
                let mut chip = |ui: &mut Ui, s: &String, n: &usize| {
                    let text = format!("{s} ({n})");
                    let r = if is_closed(s) && !on(s) { dim_chip(ui, &text) } else { theme::chip(ui, &text, on(s)) };
                    if r.clicked() {
                        status_pick = Some(if on(s) { None } else { Some(s.clone()) });
                    }
                };
                for (s, n) in open.into_iter().chain(done) {
                    chip(ui, s, n);
                }
                if other.is_empty() {
                    return;
                }
                let picked_other = other.iter().any(|(s, _)| on(s));
                let total: usize = other.iter().map(|(_, n)| *n).sum();
                let label = format!("{} ({total})", t(l, "list.status_other"));
                if dim_chip(ui, &label).clicked() && !picked_other {
                    toggle_others = true;
                }
                if self.others_open || picked_other {
                    for (s, n) in other {
                        chip(ui, s, n);
                    }
                }
            });
            if toggle_others {
                self.others_open = !self.others_open;
            }
            if let Some(p) = status_pick {
                self.status = p;
                if !self.has_unsaved(today) {
                    self.deselect();
                }
            }
        }
        ui.horizontal(|ui| {
            ui.label(theme::hint(t(l, "list.sort_label")));
            ui.spacing_mut().item_spacing.x = 2.0;
            for (sort, key) in
                [(Sort::Date, "list.sort_date"), (Sort::LastContact, "list.sort_last"), (Sort::Name, "list.sort_name")]
            {
                if theme::chip(ui, t(l, key), self.sort == sort).clicked() {
                    self.sort = sort;
                }
            }
        });
    }

    /// The latest message, green or red. A good one goes after a few seconds; an error stays until the user sends
    /// the next command.
    fn notice(&mut self, ui: &mut Ui, st: &AppState) {
        let Some(n) = &st.list_notice else { return };
        if n.seq != self.notice_seq {
            self.notice_seq = n.seq;
            self.notice_at = Some(Instant::now());
        }
        if n.seq <= self.hide_upto {
            return;
        }
        if n.ok {
            let Some(at) = self.notice_at else { return };
            let left = Duration::from_secs(NOTICE_SECS).saturating_sub(at.elapsed());
            if left.is_zero() {
                return;
            }
            ui.ctx().request_repaint_after(left);
        }
        // A toast at the bottom of the tab: the rows do not jump down and back up after every save.
        let color = if n.ok { GREEN } else { RED };
        let at = pos2(ui.max_rect().center().x, ui.max_rect().bottom() - 14.0);
        egui::Area::new(Id::new("list-notice"))
            .order(egui::Order::Foreground)
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(at)
            .interactable(false)
            .show(ui.ctx(), |ui| {
                egui::Frame::new()
                    .fill(BOX_HOVER)
                    .stroke(Stroke::new(1.0_f32, color))
                    .corner_radius(theme::radius())
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_max_width(520.0);
                        ui.label(RichText::new(&n.text).color(color));
                    });
            });
    }

    /// The contacts file could not be read (the last good rows stay), and sync-conflict copies next to it.
    fn banners(&mut self, ui: &mut Ui, list: &ListSnapshot, l: UiLanguage) {
        if let Some(e) = &list.error {
            ui.label(RichText::new(t(l, "list.read_error")).color(WARN)).on_hover_text(e.as_str());
        }
        if !list.conflict_copies.is_empty() {
            let text = t(l, "list.conflicts").replace("{files}", &list.conflict_copies.join(", "));
            ui.label(RichText::new(text).size(13.0).color(WARN));
        }
    }

    fn add_form(&mut self, ui: &mut Ui, env: &ListEnv) {
        let l = env.lang;
        let id = |name| field_id(FormKind::Add, name, "");
        theme::panel(ui, |ui| {
            ui.label(theme::section(t(l, "list.add_title")));
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::hint(t(l, "list.number")));
                ui.add(
                    TextEdit::singleline(&mut self.add.number)
                        .id(id("number"))
                        .hint_text(theme::muted("0555 000 00 00"))
                        .desired_width(160.0),
                );
                ui.label(theme::hint(t(l, "list.name")));
                ui.add(TextEdit::singleline(&mut self.add.name).id(id("name")).desired_width(200.0));
            });
            if !env.config.profile.interests.is_empty() {
                ui.label(theme::hint(t(l, "list.interest")));
                chip_row(ui, &env.config.profile.interests, &mut self.add.interest);
            }
            ui.label(theme::hint(t(l, "list.note")));
            ui.add(TextEdit::singleline(&mut self.add.note).id(id("note")).desired_width(f32::INFINITY));
            ui.horizontal(|ui| {
                let ok = !self.add.number.trim().is_empty() && !self.in_flight(ListOp::Add);
                let key_save = ok && self.save_key == Some(FormKind::Add);
                if ui.add_enabled(ok, primary(t(l, "list.add"))).clicked() || key_save {
                    self.save_key = None;
                    let f = &self.add;
                    let cmd = Command::AddListContact {
                        number: f.number.trim().to_string(),
                        name: f.name.trim().to_string(),
                        interest: f.interest.clone(),
                        note: f.note.trim().to_string(),
                    };
                    self.enqueue(Asked::Write(ListOp::Add), cmd);
                }
                if theme::button(ui, t(l, "common.cancel")).clicked() {
                    self.add_open = false;
                }
            });
        });
    }

    /// No contacts at all: what to do next, and which file is read.
    fn welcome(&mut self, ui: &mut Ui, env: &ListEnv) {
        let l = env.lang;
        let path = self.contacts_file(env.config);
        ui.add_space(12.0);
        theme::panel(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::bold(t(l, "list.welcome_title")).size(19.0));
            ui.label(theme::muted(t(l, "list.welcome_text")));
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if theme::primary_button(ui, t(l, "list.add_btn")).clicked() {
                    self.add_open = true;
                }
                if theme::button(ui, t(l, "list.import_btn")).clicked() {
                    self.import_request = true;
                }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::hint(t(l, "list.reading_from")));
                let shown = path.display().to_string();
                let shown = if cfg!(windows) { shown.replace('/', "\\") } else { shown };
                ui.label(RichText::new(shown).size(13.0).color(TEXT));
                if ui.link(RichText::new(t(l, "list.open_folder")).size(13.0)).clicked()
                    && let Some(dir) = path.parent()
                {
                    open_folder(dir);
                }
            });
        });
    }

    /// The contacts file as the core reads it: absolute, or under the data folder.
    fn contacts_file(&mut self, config: &Config) -> PathBuf {
        let stamp = (config.data_dir.clone(), config.contacts.file.clone());
        if let Some((k, p)) = &self.contacts_path
            && *k == stamp
        {
            return p.clone();
        }
        let file = PathBuf::from(config.contacts.file.trim());
        let path = if file.is_absolute() {
            file
        } else {
            let dir = config.data_dir.clone().or_else(|| Paths::detect().ok().map(|p| config.data_dir(&p)));
            dir.unwrap_or_default().join(file)
        };
        self.contacts_path = Some((stamp, path.clone()));
        path
    }

    // ---- the rows ----------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn rows(
        &mut self,
        ui: &mut Ui,
        st: &AppState,
        items: &[Item],
        counts: Counts,
        rc: &RowCtx,
        env: &ListEnv,
        out: &mut Vec<Command>,
    ) {
        let l = rc.l;
        let list = st.list.clone();
        let searching = !self.query.trim().is_empty();
        let touched = self.model.as_ref().map(|m| m.touched.clone()).unwrap_or_default();
        let today_done = !searching && self.chip == Chip::Today && counts.due == 0;
        if !today_done && items.is_empty() {
            self.empty_state(ui, l);
            return;
        }
        ScrollArea::vertical().id_salt("list-rows").auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            if today_done {
                self.today_done(ui, counts, l);
            }
            let w = ui.available_width();
            let clip = ui.clip_rect();
            // Rows out of sight only take their space, summed up and allocated at once: a long list costs nothing.
            let mut skip = 0.0_f32;
            let mut pos = 0;
            for item in items {
                let top = ui.cursor().min.y + skip;
                match *item {
                    Item::Header(g, n) => {
                        if top > clip.bottom() || top + HEADER_H < clip.top() {
                            skip += HEADER_H;
                            continue;
                        }
                        flush(ui, &mut skip, w);
                        if header_ui(ui, g, n, self.touched_open, l) {
                            self.touched_open = !self.touched_open;
                        }
                    }
                    Item::Row(i) => {
                        let at = pos;
                        pos += 1;
                        let row = &list.rows[i];
                        let open = self.selected.as_deref() == Some(row.key.as_str());
                        let cursor = self.cursor.as_deref() == Some(row.key.as_str());
                        let rect = Rect::from_min_size(pos2(ui.cursor().min.x, top), Vec2::new(w, ROW_H));
                        if cursor && self.scroll_cursor {
                            self.scroll_cursor = false;
                            ui.scroll_to_rect(rect, None);
                        }
                        if !open && (rect.top() > clip.bottom() || rect.bottom() < clip.top()) {
                            skip += ROW_H + CARD_GAP;
                            continue;
                        }
                        flush(ui, &mut skip, w);
                        let done = touched.get(i).copied().unwrap_or(false);
                        let (act, rect) = row_ui(ui, row, rc, done, open, cursor);
                        if open && self.reveal {
                            self.reveal = false;
                            ui.scroll_to_rect(rect, Some(Align::TOP));
                        }
                        self.act(ui, act, row, open, rc, out);
                        if open && self.selected.as_deref() == Some(row.key.as_str()) {
                            self.body(ui, st, row, at, rc, env);
                        }
                        ui.add_space(CARD_GAP);
                    }
                }
            }
            flush(ui, &mut skip, w);
        });
    }

    fn act(&mut self, ui: &Ui, act: RowAction, row: &ListRow, open: bool, rc: &RowCtx, out: &mut Vec<Command>) {
        let key = row.key.clone();
        let today = rc.now.date();
        match act {
            RowAction::None => {}
            RowAction::Toggle if open => {
                if !self.has_unsaved(today) {
                    self.deselect();
                }
            }
            RowAction::Toggle | RowAction::Called => {
                self.cursor = Some(key.clone());
                self.request_select(key, today, out);
            }
            RowAction::Call => self.dial(key, rc.now, out),
            RowAction::WhatsApp => {
                // Opening the chat records nothing: the form says to press Save once the message is sent.
                self.enqueue(Asked::Other, Command::OpenWhatsApp { key: key.clone() });
                if open && self.seen.as_ref().is_some_and(|(k, _)| *k == key) {
                    self.form.how = How::WhatsApp;
                } else {
                    self.preset = Some((key.clone(), How::WhatsApp));
                    self.request_select(key, today, out);
                }
            }
            RowAction::Copy => {
                ui.ctx().copy_text(number::display(&row.summary.phone, rc.cc));
                self.copied = Some((key, Instant::now()));
            }
        }
    }

    /// Text in place of the rows when the view is empty.
    fn empty_state(&mut self, ui: &mut Ui, l: UiLanguage) {
        ui.add_space(20.0);
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            if !self.query.trim().is_empty() {
                ui.label(theme::muted(t(l, "list.search_empty").replace("{q}", self.query.trim())));
                if theme::button(ui, t(l, "list.clear_search")).clicked() {
                    self.query.clear();
                }
            } else if self.chip == Chip::All && self.status.is_some() {
                ui.label(theme::muted(t(l, "list.status_empty")));
            } else {
                ui.label(theme::muted(t(l, "list.chip_empty")));
            }
        });
    }

    /// Bugün is done: say so, say how many come tomorrow, and offer everyone.
    fn today_done(&mut self, ui: &mut Ui, c: Counts, l: UiLanguage) {
        ui.add_space(14.0);
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.label(theme::bold(t(l, "list.today_done")).size(17.0));
            ui.label(theme::muted(with_n(l, "list.tomorrow_n", c.tomorrow)));
            if theme::button(ui, &format!("{} ({})", t(l, "list.show_all"), c.all)).clicked() {
                self.chip = Chip::All;
                self.chip_resolved = true;
            }
        });
        ui.add_space(18.0);
    }

    // ---- the open row ------------------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn body(&mut self, ui: &mut Ui, st: &AppState, row: &ListRow, pos: usize, rc: &RowCtx, env: &ListEnv) {
        let r = CornerRadius { nw: 0, ne: 0, sw: CARD_R, se: CARD_R };
        egui::Frame::new()
            .fill(BOX)
            .stroke(Stroke::new(1.0_f32, ACCENT))
            .corner_radius(r)
            .inner_margin(Margin { left: 16, right: 14, top: 10, bottom: 12 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                self.body_inner(ui, st, row, pos, rc, env);
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn body_inner(&mut self, ui: &mut Ui, st: &AppState, row: &ListRow, pos: usize, rc: &RowCtx, env: &ListEnv) {
        let l = rc.l;
        let key = row.key.as_str();
        let today = rc.now.date();
        let current = st.detail.as_ref().filter(|d| d.key == key);
        if let Some(v) = current.filter(|v| v.detail.is_some()) {
            self.last_detail = Some(v.clone());
        }
        let view = match current {
            Some(v) if v.detail.is_some() => v.clone(),
            Some(v) => match self.last_detail.as_ref().filter(|d| d.key == key) {
                // A reload that failed for a moment: keep working on the last good copy.
                Some(last) => {
                    let r = ui.label(RichText::new(t(l, "list.detail_retry")).size(13.0).color(WARN));
                    if let Some(e) = &v.error {
                        r.on_hover_text(e.as_str());
                    }
                    last.clone()
                }
                None => {
                    let r = ui.label(RichText::new(t(l, "list.detail_error")).color(WARN));
                    if let Some(e) = &v.error {
                        r.on_hover_text(e.as_str());
                    }
                    return;
                }
            },
            None => {
                ui.label(theme::muted(t(l, "list.loading")));
                return;
            }
        };
        let Some(d) = &view.detail else { return };
        let cols = &env.config.contacts;
        // Refill the form when the contact or a newer copy of it arrives.
        let stamp = (key.to_string(), view.revision);
        if self.seen.as_ref() != Some(&stamp) {
            let date = if row.due.is_empty() { d.contact.next_step_date.as_str() } else { row.due.as_str() };
            let interests = split_interests(field(d, &cols.interest));
            if self.seen.as_ref().is_some_and(|(k, _)| k == key) {
                self.form.refresh(&d.contact, date, interests, l, today);
            } else {
                self.form = Form::load(&d.contact, date, interests, l);
                if let Some((k, how)) = &self.preset
                    && k == key
                {
                    self.form.how = *how;
                    self.preset = None;
                }
            }
            self.seen = Some(stamp);
        }

        self.history(ui, d, key, rc, env);
        ui.add_space(6.0);
        egui::Frame::new()
            .fill(theme::BG)
            .stroke(Stroke::new(1.5_f32, theme::DARK.history_outline))
            .corner_radius(theme::radius())
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.heading(theme::section(t(l, "list.new_entry")));
                ui.add_space(4.0);
                self.form_ui(ui, st, row, d, pos, rc, env);
            });
        other_fields(ui, d, env.config, l);
    }

    /// The form: how, the result, what was said, the next call, the next step, the status and the interests.
    #[allow(clippy::too_many_arguments)]
    fn form_ui(
        &mut self,
        ui: &mut Ui,
        st: &AppState,
        row: &ListRow,
        d: &Detail,
        pos: usize,
        rc: &RowCtx,
        env: &ListEnv,
    ) {
        let l = rc.l;
        let key = row.key.as_str();
        let today = rc.now.date();
        let p = &env.config.profile;
        let list = &st.list;
        let caps = Caps {
            status: list.has_status,
            date: list.has_date,
            next_step: !env.config.contacts.next_step.trim().is_empty(),
            interest: !env.config.contacts.interest.trim().is_empty(),
        };
        self.end_recorded_dial(key, d);
        if self.is_dialled(key) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(t(l, "list.dialled")).size(13.5).color(ACCENT));
                if ui.link(RichText::new(t(l, "list.dialled_undo")).size(13.0)).clicked() {
                    self.dialled.retain(|x| x.key != key);
                }
            });
        } else {
            self.result_ui(ui, p, list, caps, l);
        }
        let dialled = self.is_dialled(key);
        self.form.drop_hidden_outcome(p, &list.statuses, caps.status, dialled);
        self.form.sync_date(dialled, today);

        ui.add(
            TextEdit::multiline(&mut self.form.note)
                .id(field_id(FormKind::Main, "note", key))
                .hint_text(theme::muted(t(l, "list.talk_hint")))
                .desired_rows(2)
                .desired_width(f32::INFINITY),
        );
        let needs_date = self.form.needs_date(p, dialled);
        // Without a date column there is no field: only a date the outcome needs stops the save then.
        let problem = if caps.date {
            self.form.date_problem(today, needs_date, dialled)
        } else {
            needs_date.then_some(DateProblem::Missing)
        };
        if caps.date {
            let past = problem == Some(DateProblem::Past);
            let look = DateLook {
                ok: problem != Some(DateProblem::Unreadable),
                past,
                kept: self.form.date_kept(),
                required: needs_date,
            };
            let id = field_id(FormKind::Main, "date", key);
            date_field(ui, id, &mut self.form.date, l, today, look);
            if let Some(why) = problem {
                ui.label(RichText::new(why.text(l)).color(if past { WARN } else { RED }).size(13.0));
            }
        } else if needs_date {
            ui.label(RichText::new(t(l, "list.date_col_needed")).color(RED).size(13.0));
        } else {
            ui.label(theme::hint(t(l, "list.no_date_col")));
        }
        let preview =
            (caps.date && self.form.date.trim().is_empty() && !dialled).then(|| self.preview(row, d, env, rc));
        if let Some(f) = &preview {
            ui.label(theme::hint(preview_text(f, today, l)));
        }
        if caps.next_step {
            ui.horizontal(|ui| {
                ui.label(theme::hint(t(l, "list.what_next")));
                let step = TextEdit::singleline(&mut self.form.next_step).id(field_id(FormKind::Main, "step", key));
                ui.add(step.desired_width(f32::INFINITY));
            });
        }
        if caps.status {
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::hint(t(l, "list.status")));
                let now = fold(self.form.status.trim());
                for (s, _) in list.statuses.iter().filter(|(s, _)| !s.trim().is_empty()) {
                    let on = fold(s) == now;
                    let dim = !on && p.closed_statuses.iter().any(|c| fold(c.trim()) == fold(s));
                    let r = if dim { dim_chip(ui, s) } else { theme::chip(ui, s, on) };
                    if r.clicked() {
                        self.form.pick_status(s);
                    }
                }
            });
            self.hold_hint(ui, row, preview.as_ref(), p, &list.statuses, l);
        }
        if caps.interest {
            self.interest_ui(ui, p, l);
        }

        let plan = self.form.plan(key, caps, dialled, today);
        // Until the core answers this Save's writes, the button waits: a second press would log the call twice.
        let saving = self.form_writing();
        let can = !plan.is_empty() && problem.is_none() && !saving;
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            let label = t(l, if saving { "list.saving" } else { "list.save" });
            let save = ui.add_enabled(can, primary(label).min_size(Vec2::new(96.0, 28.0)));
            ui.label(theme::hint(t(l, "list.save_key")));
            if can && (save.clicked() || self.save_key == Some(FormKind::Main)) {
                self.save_key = None;
                self.send(plan, Some(pos));
            }
            if !self.form.logs_contact(dialled) && !self.form.note.trim().is_empty() {
                ui.label(theme::muted(t(l, "list.as_note")));
            }
        });
    }

    /// "Nasıl?", Ulaştım / Ulaşamadım and the outcome chips.
    fn result_ui(&mut self, ui: &mut Ui, p: &Profile, list: &ListSnapshot, caps: Caps, l: UiLanguage) {
        let f = &mut self.form;
        ui.horizontal_wrapped(|ui| {
            ui.label(theme::hint(t(l, "list.how")));
            for (how, label) in [
                (How::Phone, "list.how_phone"),
                (How::WhatsApp, "list.how_whatsapp"),
                (How::InPerson, "list.how_in_person"),
            ] {
                if theme::chip(ui, t(l, label), f.how == how).clicked() && f.how != how {
                    f.how = how;
                    if how == How::InPerson {
                        // A meeting is always reached: the not-reached outcomes do not apply.
                        f.reached = None;
                        f.set_outcome("", p, &list.statuses, caps.status);
                    }
                }
            }
            if f.how == How::WhatsApp {
                ui.label(RichText::new(t(l, "list.wa_hint")).size(13.0).color(ACCENT));
            }
        });
        if f.how != How::InPerson {
            ui.horizontal_wrapped(|ui| {
                ui.label(theme::hint(t(l, "list.result")));
                for (val, label) in [(true, "list.reached"), (false, "list.not_reached")] {
                    if theme::chip(ui, t(l, label), f.reached == Some(val)).clicked() {
                        f.reached = (f.reached != Some(val)).then_some(val);
                        f.set_outcome("", p, &list.statuses, caps.status);
                    }
                }
            });
        }
        let Some(options) = f.outcome_options(p, false) else { return };
        let mut picked = None;
        ui.horizontal_wrapped(|ui| {
            for opt in options {
                let on = f.outcome == *opt;
                if theme::chip(ui, opt, on).clicked() {
                    picked = Some(if on { String::new() } else { opt.clone() });
                }
            }
        });
        if let Some(o) = picked {
            f.set_outcome(&o, p, &list.statuses, caps.status);
        }
    }

    /// The interest chips: the profile's interests and any other value the cell already holds; several can be on.
    fn interest_ui(&mut self, ui: &mut Ui, p: &Profile, l: UiLanguage) {
        let extra: Vec<String> =
            self.form.interests.iter().filter(|v| !p.interests.iter().any(|i| fold(i) == fold(v))).cloned().collect();
        if p.interests.is_empty() && extra.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(theme::hint(t(l, "list.interest")));
            for opt in p.interests.iter().chain(&extra) {
                let on = self.form.interests.iter().any(|v| fold(v) == fold(opt));
                if theme::chip(ui, opt, on).clicked() {
                    if on {
                        self.form.interests.retain(|v| fold(v) != fold(opt));
                    } else {
                        self.form.interests.push(opt.clone());
                    }
                }
            }
        });
    }

    /// The rules' verdict after this save, when the date is left empty.
    fn preview(&self, row: &ListRow, d: &Detail, env: &ListEnv, rc: &RowCtx) -> Followup {
        let rules = FollowupRules::from(&env.config.profile);
        let mut events = d.events.clone();
        if self.form.logs_contact(false) {
            events.push(self.form.event(rc.now));
        }
        let status = if rc.has_status { self.form.status.as_str() } else { row.summary.status.as_str() };
        let facts = ContactFacts {
            status,
            next_date: None,
            next_step: &self.form.next_step,
            opted_out: matches!(row.followup.reason, Reason::OptedOut),
            has_number: row.has_number,
            events: &events,
        };
        evaluate(&facts, &rules, rc.now.date())
    }

    /// After the last try of the ladder, or when the follow-ups ran out: one line offering the on-hold status.
    fn hold_hint(
        &mut self,
        ui: &mut Ui,
        row: &ListRow,
        preview: Option<&Followup>,
        p: &Profile,
        statuses: &[(String, usize)],
        l: UiLanguage,
    ) {
        let Some(hold) = p.on_hold_statuses.iter().map(|s| s.trim()).find(|s| !s.is_empty()) else { return };
        if p.on_hold_statuses.iter().any(|s| fold(s.trim()) == fold(self.form.status.trim())) {
            return;
        }
        if !gave_up(&row.followup) && !preview.is_some_and(gave_up) {
            return;
        }
        let spelled = statuses.iter().find(|(s, _)| fold(s) == fold(hold)).map_or(hold, |(s, _)| s.as_str());
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(t(l, "list.hold_hint")).size(13.0).color(ACCENT));
            if theme::chip(ui, &with_n(l, "list.hold_btn", spelled), false).clicked() {
                self.form.pick_status(spelled);
            }
        });
    }

    /// Show the latest two entries and fold the older ones.
    fn history(&mut self, ui: &mut Ui, d: &Detail, key: &str, rc: &RowCtx, env: &ListEnv) {
        let l = rc.l;
        let entries = timeline(d);
        ui.label(theme::bold(t(l, "list.history_title")));
        if entries.is_empty() {
            ui.label(theme::muted(t(l, "list.no_history")));
            return;
        }
        for (at, e) in entries.iter().take(2) {
            self.entry_ui(ui, *at, e, key, rc, env);
        }
        if entries.len() > 2 {
            egui::CollapsingHeader::new(with_n(l, "list.history_older", entries.len() - 2))
                .id_salt(("list-history", key))
                .show(ui, |ui| {
                    for (at, e) in entries.iter().skip(2) {
                        self.entry_ui(ui, *at, e, key, rc, env);
                    }
                });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn entry_ui(
        &mut self,
        ui: &mut Ui,
        at: Option<NaiveDateTime>,
        e: &Entry<'_>,
        key: &str,
        rc: &RowCtx,
        env: &ListEnv,
    ) {
        let l = rc.l;
        if let Entry::Call(c, _) = e
            && self.fixing.as_ref().is_some_and(|f| f.old == **c)
        {
            self.fix_form(ui, key, rc, env);
            return;
        }
        egui::Frame::new()
            .fill(theme::DARK.history_card)
            .stroke(Stroke::new(1.5_f32, theme::DARK.history_outline))
            .corner_radius(theme::radius())
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let detail_text = |text: String| theme::hint(text).color(theme::ACTIVITY);
                match e {
                    Entry::Call(c, archive) => {
                        let channel = Channel::from_call_column(&c.channel);
                        let ev = ContactEvent::from_call(c);
                        let (dir, two_way) = ev.as_ref().map_or((Dir::Out, false), |e| (e.dir, e.two_way));
                        let mut fix = false;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let kind = format!("{} {}", channel_icon(channel), contact_kind(channel, dir, two_way, l));
                            ui.label(theme::bold(kind).size(13.5));
                            ui.label(detail_text(stamp_text(at, &c.time, rc.now, l)));
                            if let Some(s) = c.duration_sec.filter(|s| *s > 0) {
                                ui.label(detail_text(duration_text(s, l)));
                            }
                            fix = ui.link(RichText::new(t(l, "list.fix")).size(12.5).color(ACCENT)).clicked();
                        });
                        if fix {
                            self.fixing = Some(FixForm::open(c, l));
                        }
                        if !c.outcome.trim().is_empty() {
                            ui.add(egui::Label::new(theme::bold(c.outcome.trim())).wrap());
                        }
                        if !c.note.trim().is_empty() {
                            ui.add(egui::Label::new(c.note.trim()).wrap());
                        }
                        if let Some(a) = archive {
                            archive_buttons(ui, a, l);
                        }
                    }
                    Entry::Note(n) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(theme::bold(t(l, "list.note")).size(13.5));
                            ui.label(detail_text(stamp_text(at, &n.time, rc.now, l)));
                        });
                        ui.add(egui::Label::new(n.note.trim()).wrap());
                    }
                    Entry::Event(ev) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let stamp = if ev.timed {
                                stamp_text(at, "", rc.now, l)
                            } else {
                                short_day(ev.at.date(), rc.now.date(), l)
                            };
                            let kind = format!(
                                "{} {}",
                                channel_icon(ev.channel),
                                contact_kind(ev.channel, ev.dir, ev.two_way, l)
                            );
                            ui.label(theme::bold(kind).size(13.5));
                            ui.label(detail_text(stamp));
                            ui.label(detail_text(t(l, "list.from_history").into()));
                        });
                        if !ev.summary.trim().is_empty() {
                            ui.add(egui::Label::new(ev.summary.trim()).wrap());
                        }
                    }
                    Entry::Archive(a) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(theme::bold(t(l, "list.archive_entry")).size(13.5));
                            ui.label(detail_text(stamp_text(at, &a.start, rc.now, l)));
                        });
                        archive_buttons(ui, a, l);
                    }
                }
            });
        ui.add_space(4.0);
    }

    /// The correction form of the call being fixed: outcome, note, next call (and reached for a call logged by
    /// hand). A call without an archive folder can also be removed, after a second press.
    fn fix_form(&mut self, ui: &mut Ui, key: &str, rc: &RowCtx, env: &ListEnv) {
        let l = rc.l;
        let today = rc.now.date();
        let busy = self.in_flight(ListOp::Fix);
        let key_save = self.save_key == Some(FormKind::Fix);
        let Some(f) = self.fixing.as_mut() else { return };
        let (mut save, mut remove, mut close) = (false, false, false);
        theme::panel(ui, |ui| {
            ui.label(theme::bold(format!("{}  \u{b7}  {}", t(l, "list.fix_title"), f.old.time)));
            if is_manual_call(&f.old) {
                ui.horizontal_wrapped(|ui| {
                    for (val, label) in [(true, "list.reached"), (false, "list.not_reached")] {
                        if theme::chip(ui, t(l, label), f.reached == Some(val)).clicked() {
                            f.reached = Some(val);
                        }
                    }
                });
            }
            let p = &env.config.profile;
            let options = if f.reached == Some(false) { &p.outcomes_not_reached } else { &p.outcomes_reached };
            ui.label(theme::hint(t(l, "list.outcome")));
            chip_row(ui, options, &mut f.outcome);
            ui.label(theme::hint(t(l, "list.note")));
            let note = TextEdit::multiline(&mut f.note).id(field_id(FormKind::Fix, "note", key));
            ui.add(note.desired_rows(2).desired_width(f32::INFINITY));
            let date_ok = date_valid(&f.next_call, today);
            let look = DateLook { ok: date_ok, ..DateLook::default() };
            date_field(ui, field_id(FormKind::Fix, "date", key), &mut f.next_call, l, today, look);
            ui.horizontal_wrapped(|ui| {
                let can = f.changed(today) && date_ok && !busy;
                save = ui.add_enabled(can, primary(t(l, "list.save"))).clicked() || (can && key_save);
                if f.old.archive.trim().is_empty() {
                    let label = t(l, if f.confirm_delete { "list.fix_remove_sure" } else { "list.fix_remove" });
                    if ui.add_enabled(!busy, egui::Button::new(RichText::new(label).color(RED))).clicked() {
                        if f.confirm_delete {
                            remove = true;
                        } else {
                            f.confirm_delete = true;
                        }
                    }
                }
                close = theme::button(ui, t(l, "common.cancel")).clicked();
            });
            if f.confirm_delete {
                ui.label(theme::hint(t(l, "list.fix_remove_hint")));
            }
        });
        let old = Box::new(f.old.clone());
        let fix = if remove { CallFix { delete: true, ..CallFix::default() } } else { f.fix(today) };
        if save || remove {
            self.save_key = None;
            self.enqueue(Asked::Write(ListOp::Fix), Command::FixCall { key: key.to_string(), old, fix });
        } else if close {
            self.fixing = None;
        }
    }
}

/// Allocates the summed height of the rows skipped so far.
fn flush(ui: &mut Ui, skip: &mut f32, w: f32) {
    if *skip > 0.0 {
        ui.allocate_space(Vec2::new(w, *skip));
        *skip = 0.0;
    }
}

/// An amber button with dark text (for `add_enabled`).
fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(theme::bold(text).color(ON_ACCENT)).fill(ACCENT)
}

/// A chip of a closed status: greyed, so the open ones lead.
fn dim_chip(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).color(MUTED)).corner_radius(theme::radius()))
}

/// A section header of Bugün; the "contacted today" one folds. Returns whether the fold was clicked.
fn header_ui(ui: &mut Ui, g: Group, n: usize, open: bool, l: UiLanguage) -> bool {
    let w = ui.available_width();
    let folds = g == Group::Touched;
    let sense = if folds { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, HEADER_H), sense);
    let text = format!("{} ({n})", g.label(l));
    let kind = if folds { egui::WidgetType::Button } else { egui::WidgetType::Label };
    resp.widget_info(|| egui::WidgetInfo::labeled(kind, true, &text));
    let painter = ui.painter();
    let cy = rect.bottom() - 13.0;
    painter.rect_filled(Rect::from_min_size(pos2(rect.left() + 2.0, cy - 6.0), Vec2::new(4.0, 12.0)), 2.0, g.color());
    let font = FontId::new(14.0, FontFamily::Name(theme::BOLD.into()));
    let color = if folds && resp.hovered() { TEXT } else { g.color() };
    let text_rect = painter.text(pos2(rect.left() + 12.0, cy), Align2::LEFT_CENTER, &text, font, color);
    if folds {
        // A painted triangle: the bundled proportional fonts have no ▸ / ▾.
        let x = text_rect.right() + 10.0;
        let pts = if open {
            vec![pos2(x - 5.0, cy - 3.0), pos2(x + 5.0, cy - 3.0), pos2(x, cy + 3.5)]
        } else {
            vec![pos2(x - 3.0, cy - 5.0), pos2(x + 3.5, cy), pos2(x - 3.0, cy + 5.0)]
        };
        painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
    }
    let clicked = folds && resp.clicked();
    if folds {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    clicked
}

/// One closed row: name, status and when; the reason; the last contact; pills and buttons. Returns what was clicked
/// and the row's rectangle.
fn row_ui(ui: &mut Ui, row: &ListRow, rc: &RowCtx, touched: bool, open: bool, cursor: bool) -> (RowAction, Rect) {
    let l = rc.l;
    let width = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, ROW_H), Sense::click());
    let c = &row.summary;
    let f = &row.followup;
    let shown_number = number::display(&c.phone, rc.cc);
    let title = if c.name.trim().is_empty() { shown_number.clone() } else { c.name.trim().to_string() };
    // Screen readers (and UI tests) see the row as a selectable item named after the contact.
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, open, &title));
    let closed = f.section == Section::Closed;
    let tone = tone(f, touched);

    let r = if open { CornerRadius { nw: CARD_R, ne: CARD_R, sw: 0, se: 0 } } else { CornerRadius::same(CARD_R) };
    let fill = if open || cursor || resp.hovered() { BOX_HOVER } else { BOX };
    let stroke = if open {
        Stroke::new(1.0_f32, ACCENT)
    } else if cursor {
        Stroke::new(1.5_f32, MUTED)
    } else {
        Stroke::new(1.0_f32, LINE)
    };
    ui.painter().rect(rect, r, fill, stroke, StrokeKind::Inside);
    if let Some(color) = tone {
        let bar = CornerRadius { nw: CARD_R, sw: if open { 0 } else { CARD_R }, ne: 0, se: 0 };
        ui.painter().rect_filled(Rect::from_min_size(rect.min, Vec2::new(5.0, ROW_H)), bar, color);
    }

    let small = FontId::proportional(13.0);
    let bold = FontId::new(16.0, FontFamily::Name(theme::BOLD.into()));
    let left = rect.left() + 16.0;
    let right = rect.right() - 14.0;
    let text_color = if closed { MUTED } else { TEXT };

    // Line 1: name, status pill; when at the right.
    let (when, when_color) = when_label(row, touched, rc.now.date(), l);
    let when_g = (!when.is_empty()).then(|| fit(ui, &when, small.clone(), when_color, 150.0));
    let status_g = (rc.has_status && !c.status.trim().is_empty())
        .then(|| fit(ui, c.status.trim(), FontId::proportional(12.5), text_color, 170.0));
    let when_w = when_g.as_ref().map_or(0.0, |g| g.size().x + 12.0);
    let status_w = status_g.as_ref().map_or(0.0, |g| g.size().x + 26.0);
    let name_g = fit(ui, &title, bold, text_color, (right - left - when_w - status_w).max(60.0));
    let name_w = name_g.size().x;
    let painter = ui.painter();
    painter.galley(pos2(left, rect.top() + 10.0), name_g, text_color);
    if let Some(g) = status_g {
        let chip =
            Rect::from_min_size(pos2(left + name_w + 10.0, rect.top() + 10.0), Vec2::new(g.size().x + 14.0, 20.0));
        // The page colour: it stands out on a row in every state (plain, hovered, open).
        painter.rect_filled(chip, 10.0, BG);
        let at = Align2::CENTER_CENTER.align_size_within_rect(g.size(), chip).min;
        painter.galley(at, g, text_color);
    }
    if let Some(g) = when_g {
        let at = pos2(right - g.size().x, rect.top() + 12.0);
        let area = Rect::from_min_size(at, g.size());
        painter.galley(at, g, when_color);
        if row.due_unreadable && !touched {
            ui.interact(area, ui.id().with(("due", &row.key)), Sense::hover())
                .on_hover_text(t(l, "list.date_unreadable"));
        }
    }

    // Line 2: why; line 3: the last contact.
    let reason = reason_text(f, rc.now, l);
    let reason_color = if closed || touched { MUTED } else { tone.unwrap_or(MUTED) };
    let painter = ui.painter();
    let reason_g = fit(ui, &reason, FontId::proportional(13.5), reason_color, right - left);
    painter.galley(pos2(left, rect.top() + 36.0), reason_g, reason_color);
    let (last, last_color) = last_text(f.last_contact.as_ref(), rc.now, l);
    let last_color = if closed { MUTED } else { last_color };
    painter.galley(pos2(left, rect.top() + 58.0), fit(ui, &last, small, last_color, right - left), last_color);

    // Line 4: the buttons at the right (added after the row, they take their own clicks), the pills before them.
    let area = Rect::from_min_max(pos2(left, rect.bottom() - 40.0), pos2(right, rect.bottom() - 10.0));
    let mut bar = ui.new_child(UiBuilder::new().max_rect(area).layout(Layout::right_to_left(Align::Center)));
    bar.spacing_mut().item_spacing.x = 6.0;
    let mut act = buttons(&mut bar, row, rc, &shown_number);
    let pills_right = bar.min_rect().left().min(right) - 10.0;
    pills(ui, row, rc, (left, pills_right), area.center().y, text_color);

    if act == RowAction::None && resp.clicked() {
        act = RowAction::Toggle;
    }
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if !open {
        resp.on_hover_ui(|ui| {
            ui.set_max_width(420.0);
            ui.label(theme::bold(&title));
            if !c.name.trim().is_empty() && !shown_number.is_empty() {
                ui.label(&shown_number);
            }
            ui.label(&reason);
            ui.label(&last);
            for (label, value) in rc.labels.iter().zip(&row.shown).filter(|(_, v)| !v.trim().is_empty()) {
                ui.label(format!("{label}: {}", value.trim()));
            }
            if !c.next_step.trim().is_empty() {
                ui.label(format!("{} {}", t(l, "list.next_step_pill"), c.next_step.trim()));
            }
        });
    }
    (act, rect)
}

/// A contact WhatsApp knows only by an ID: no number, so its WhatsApp button opens the chat by that ID.
fn hidden_number(row: &ListRow) -> bool {
    (!row.has_number || row.summary.phone.trim().is_empty()) && !row.whatsapp_id.is_empty()
}

/// The row's buttons, right to left: with a phone Call, WhatsApp, Copy; without one the number (copies), "Aradım"
/// and WhatsApp. Without a number only WhatsApp, when WhatsApp gave an ID instead of the number
/// ([`ListRow::whatsapp_id`]).
fn buttons(bar: &mut Ui, row: &ListRow, rc: &RowCtx, shown_number: &str) -> RowAction {
    let l = rc.l;
    let mut act = RowAction::None;
    let h = Vec2::new(0.0, 28.0);
    if !row.has_number || row.summary.phone.trim().is_empty() {
        if hidden_number(row) {
            let whatsapp = bar.add(egui::Button::new(t(l, "list.whatsapp")).min_size(h));
            if whatsapp.on_hover_text(t(l, "list.whatsapp_hidden_tip")).clicked() {
                act = RowAction::WhatsApp;
            }
        }
        bar.label(theme::hint(t(l, "list.no_number")));
        return act;
    }
    match &rc.dial {
        Dial::Manual => {
            if bar.add(egui::Button::new(t(l, "list.whatsapp")).min_size(h)).clicked() {
                act = RowAction::WhatsApp;
            }
            let called = bar.add(egui::Button::new(t(l, "list.called")).min_size(h));
            if called.on_hover_text(t(l, "list.called_tip")).clicked() {
                act = RowAction::Called;
            }
            let text = if rc.copied.as_deref() == Some(row.key.as_str()) {
                t(l, "list.copied").to_string()
            } else {
                shown_number.to_string()
            };
            let copy = egui::Button::new(theme::bold(text).color(ON_ACCENT)).fill(GREEN).min_size(h);
            if bar.add(copy).on_hover_text(t(l, "list.copy_tip_manual")).clicked() {
                act = RowAction::Copy;
            }
        }
        Dial::Ready | Dial::Off(_) => {
            let text = if rc.copied.as_deref() == Some(row.key.as_str()) {
                t(l, "list.copied").to_string()
            } else if rc.wide {
                shown_number.to_string()
            } else {
                t(l, "list.copy").to_string()
            };
            let tip = t(l, "list.copy_tip").replace("{n}", shown_number);
            if bar.add(egui::Button::new(text).min_size(h)).on_hover_text(tip).clicked() {
                act = RowAction::Copy;
            }
            if bar.add(egui::Button::new(t(l, "list.whatsapp")).min_size(h)).clicked() {
                act = RowAction::WhatsApp;
            }
            let call = egui::Button::new(theme::bold(t(l, "list.call")).color(ON_ACCENT))
                .fill(GREEN)
                .min_size(Vec2::new(84.0, 28.0));
            let r = bar.add_enabled(rc.dial == Dial::Ready, call);
            if r.clicked() {
                act = RowAction::Call;
            } else if let Dial::Off(why) = &rc.dial {
                r.on_disabled_hover_text(why.as_str());
            }
        }
    }
    act
}

/// The labelled shown columns ("İlgi 3+1") and the next step, between `span.0` and `span.1`; what does not fit ends
/// in an ellipsis (the row's tooltip has it all).
fn pills(ui: &Ui, row: &ListRow, rc: &RowCtx, span: (f32, f32), cy: f32, text_color: Color32) {
    let (left, right) = span;
    let font = FontId::proportional(12.5);
    let painter = ui.painter();
    let mut x = left;
    for (label, value) in rc.labels.iter().zip(&row.shown) {
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let room = right - x;
        if room < 50.0 {
            painter.text(pos2(x, cy), Align2::LEFT_CENTER, "\u{2026}", font.clone(), MUTED);
            return;
        }
        let lg = fit(ui, label, font.clone(), MUTED, (room - 30.0).max(10.0));
        let vg = fit(ui, value, font.clone(), text_color, (room - lg.size().x - 24.0).max(10.0));
        let w = lg.size().x + vg.size().x + 20.0;
        let pill = Rect::from_min_size(pos2(x, cy - 11.0), Vec2::new(w, 22.0));
        painter.rect_filled(pill, 11.0, BG);
        let lx = x + 8.0;
        let lh = lg.size().y;
        painter.galley(pos2(lx, cy - lh / 2.0), lg.clone(), MUTED);
        let vh = vg.size().y;
        painter.galley(pos2(lx + lg.size().x + 4.0, cy - vh / 2.0), vg, text_color);
        x += w + 6.0;
    }
    let step = row.summary.next_step.split_whitespace().collect::<Vec<_>>().join(" ");
    if step.is_empty() || right - x < 70.0 {
        return;
    }
    let lg = fit(ui, t(rc.l, "list.next_step_pill"), font.clone(), MUTED, right - x);
    let (lw, lh) = (lg.size().x, lg.size().y);
    painter.galley(pos2(x + 2.0, cy - lh / 2.0), lg, MUTED);
    let sg = fit(ui, &step, font, text_color, (right - x - lw - 8.0).max(10.0));
    let sh = sg.size().y;
    painter.galley(pos2(x + lw + 6.0, cy - sh / 2.0), sg, text_color);
}

/// A single-line galley cut with an ellipsis at `width`.
fn fit(ui: &Ui, text: &str, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap =
        TextWrapping { max_width: width, max_rows: 1, break_anywhere: true, overflow_character: Some('\u{2026}') };
    ui.painter().layout_job(job)
}

/// A wrapping row of single-select chips; clicking the selected chip clears it.
fn chip_row(ui: &mut Ui, options: &[String], selected: &mut String) {
    ui.horizontal_wrapped(|ui| {
        for opt in options {
            if theme::chip(ui, opt, selected == opt).clicked() {
                *selected = if selected == opt { String::new() } else { opt.clone() };
            }
        }
    });
}

/// The next call date: the field (`GG.AA.YYYY`, ISO, "yarın", `+3`), the date it reads as in full ("25.11.2027
/// Perşembe", so a wrong year or a "D.M" that rolled into next year shows) and the quick chips.
fn date_field(ui: &mut Ui, id: Id, text: &mut String, l: UiLanguage, today: NaiveDate, look: DateLook) {
    let DateLook { ok, past, kept, required } = look;
    let amber = past || kept;
    ui.horizontal_wrapped(|ui| {
        let label = if required { t(l, "list.next_call_required") } else { t(l, "list.next_call") };
        ui.label(RichText::new(label).size(13.0).color(if required { ACCENT } else { MUTED }));
        let color = if !ok {
            RED
        } else if amber {
            WARN
        } else {
            TEXT
        };
        let r = ui.add(
            TextEdit::singleline(text)
                .id(id)
                .hint_text(theme::muted(t(l, "list.date_hint")))
                .desired_width(104.0)
                .text_color(color),
        );
        match parse_date(text, today).filter(|_| !kept) {
            Some(d) if amber => {
                ui.label(theme::hint(full_day(d, l)).color(WARN));
            }
            Some(d) => {
                ui.label(theme::hint(full_day(d, l)));
            }
            None if kept => {
                r.on_hover_text(t(l, "list.date_unreadable"));
            }
            None => {}
        }
        for (days, label) in [(1, "list.tomorrow"), (3, "list.days3"), (7, "list.week")] {
            if theme::button(ui, t(l, label)).clicked() {
                *text = date_for_field(&fmt_date(today + Dur::days(days)), l);
            }
        }
    });
}

/// The recording, transcript and folder buttons of one call's archive folder.
fn archive_buttons(ui: &mut Ui, a: &ArchiveInfo, l: UiLanguage) {
    ui.horizontal_wrapped(|ui| {
        let open = |path: &str| {
            if let Err(e) = crate::cli::open_url(&path.replace('/', "\\")) {
                log::warn!("opening {path}: {e}");
            }
        };
        if let Some(path) = &a.audio
            && theme::button(ui, t(l, "list.listen")).clicked()
        {
            open(path);
        }
        if let Some(path) = a.transcript.as_ref().or(a.live.as_ref())
            && theme::button(ui, t(l, "list.open_transcript")).clicked()
        {
            open(path);
        }
        if theme::button(ui, t(l, "list.open_folder")).clicked() {
            open_folder(std::path::Path::new(&a.folder));
        }
    });
}

/// Columns the row and the form do not show elsewhere, read-only, folded away.
fn other_fields(ui: &mut Ui, d: &Detail, config: &Config, l: UiLanguage) {
    let cols = &config.contacts;
    let mut skip: Vec<String> =
        [&cols.id, &cols.phone, &cols.name, &cols.status, &cols.next_step, &cols.next_step_date, &cols.interest]
            .iter()
            .map(|c| fold(c.trim()))
            .collect();
    skip.extend(cols.shown.iter().map(|c| fold(c.trim())));
    let rest: Vec<_> =
        d.fields.iter().filter(|(k, v)| !v.trim().is_empty() && !skip.contains(&fold(k.trim()))).collect();
    if rest.is_empty() {
        return;
    }
    egui::CollapsingHeader::new(theme::hint(t(l, "list.other_fields")))
        .id_salt(("list-fields", &d.contact.phone))
        .show(ui, |ui| {
            egui::Grid::new("list-fields").num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
                for (k, v) in rest {
                    ui.label(theme::hint(k));
                    ui.add(egui::Label::new(v.trim()).wrap());
                    ui.end_row();
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Direction;

    /// The list tab driven like a user would, with clicks and keys, through `egui_kittest`.
    mod clicks {
        use std::collections::{BTreeMap, VecDeque};

        use egui_kittest::Harness;
        use egui_kittest::kittest::Queryable;

        use super::*;
        use crate::core::EngineState;

        struct World {
            tab: ListUi,
            st: AppState,
            out: Vec<Command>,
            cfg: Config,
            fonts: bool,
        }

        const AYSE: &str = "tel:+905550000001";
        const MEHMET: &str = "tel:+905550000002";

        fn call(outcome: &str) -> CallRecord {
            CallRecord {
                time: "2026-11-24 18:05".into(),
                number: "+905550000001".into(),
                name: "Ayşe Örnek".into(),
                direction: Direction::Outgoing,
                duration_sec: None,
                reached: Some(true),
                outcome: outcome.into(),
                note: String::new(),
                next_call: String::new(),
                archive: String::new(),
                channel: String::new(),
            }
        }

        fn detail_of(r: &ListRow, calls: Vec<CallRecord>) -> Detail {
            Detail {
                contact: r.summary.clone(),
                fields: BTreeMap::new(),
                calls,
                notes: Vec::new(),
                archives: Vec::new(),
                followup: r.followup.clone(),
                events: Vec::new(),
            }
        }

        fn state(rows: Vec<ListRow>, detail: Option<Detail>) -> AppState {
            let mut statuses: Vec<(String, usize)> = Vec::new();
            for r in &rows {
                match statuses.iter_mut().find(|(s, _)| *s == r.summary.status) {
                    Some((_, n)) => *n += 1,
                    None => statuses.push((r.summary.status.clone(), 1)),
                }
            }
            let key = detail.as_ref().map(|_| rows[0].key.clone());
            AppState {
                connection: Connection::Off,
                engine: EngineState::Disabled,
                cards: Vec::new(),
                activity: VecDeque::new(),
                contacts_count: rows.len(),
                demo_running: false,
                list: Arc::new(ListSnapshot {
                    revision: 1,
                    rows,
                    statuses,
                    error: None,
                    has_status: true,
                    has_date: true,
                    history: None,
                    conflict_copies: Vec::new(),
                }),
                detail: key.map(|key| Arc::new(DetailView { revision: 1, key, detail, error: None })),
                list_notice: None,
                loading: false,
                ..AppState::new(Config::default())
            }
        }

        /// Two contacts, nothing due; Ayşe is open with one call in her history.
        fn world() -> World {
            let rows = vec![
                super::row("Ayşe Örnek", "+905550000001", "yeni", "", ""),
                super::row("Mehmet Deneme", "+905550000002", "randevu", "", ""),
            ];
            let detail = detail_of(&rows[0], vec![call("İlgilenmiyor")]);
            // A fixed order for clicks on "the first WhatsApp button".
            let tab = ListUi { sort: Sort::Name, ..ListUi::default() };
            World { tab, st: state(rows, Some(detail)), out: Vec::new(), cfg: Config::default(), fonts: false }
        }

        /// Four contacts: two due today, one stale lead, one without anything due; nothing open.
        fn world_due() -> World {
            let rows = vec![
                super::due(super::row("Ayşe Örnek", "+905550000001", "yeni", "", ""), Section::AwaitingReply, 1),
                super::due(super::row("Mehmet Deneme", "+905550000002", "randevu", "", ""), Section::Promised, 1),
                {
                    let mut r = super::row("Zeynep Test", "+905550000003", "yeni", "", "");
                    r.followup.section = Section::Stale;
                    r
                },
                super::row("Ali Sınama", "+905550000004", "görüşülüyor", "", ""),
            ];
            World {
                tab: ListUi::default(),
                st: state(rows, None),
                out: Vec::new(),
                cfg: Config::default(),
                fonts: false,
            }
        }

        fn harness(w: World) -> Harness<'static, World> {
            Harness::builder().with_size(egui::vec2(820.0, 1600.0)).build_state(
                |ctx, w: &mut World| {
                    // The app's fonts (with the "bold" family) take effect from the next frame, as in the app.
                    if !w.fonts {
                        crate::ui::theme::install_fonts(ctx);
                        crate::ui::theme::apply(ctx);
                        w.fonts = true;
                        ctx.request_repaint();
                        return;
                    }
                    let World { tab, st, out, cfg, .. } = w;
                    let env = ListEnv { lang: UiLanguage::Tr, config: cfg };
                    egui::CentralPanel::default().show(ctx, |ui| tab.ui(ui, st, &env, out));
                },
                w,
            )
        }

        /// The core's answer to the command the tab has out: `op` went through.
        fn confirm(h: &mut Harness<'static, World>, op: ListOp) {
            answer(h, true, Some(op));
        }

        fn answer(h: &mut Harness<'static, World>, ok: bool, done: Option<ListOp>) {
            let id = h.state().tab.waiting.as_ref().expect("a command is out").id;
            let st = &mut h.state_mut().st;
            let seq = st.list_notice.as_ref().map_or(1, |n| n.seq + 1);
            st.list_notice = Some(Notice { seq, id, ok, text: "ok".into(), done, select: None });
        }

        fn shown(h: &Harness<'static, World>) -> Vec<Item> {
            h.state().tab.cache.as_ref().map(|c| (*c.items).clone()).unwrap_or_default()
        }

        fn sent(h: &Harness<'static, World>, f: impl Fn(&Command) -> bool) -> usize {
            h.state().out.iter().map(inner).filter(|c| f(c)).count()
        }

        #[test]
        fn older_history_opens_below_the_two_recent_entries() {
            let mut w = world();
            let row = w.st.list.rows[0].clone();
            let calls = ["Son görüşme", "İkinci görüşme", "Eski görüşme"].map(call).to_vec();
            w.st = state(vec![row.clone()], Some(detail_of(&row, calls)));
            let mut h = harness(w);
            h.run_steps(3);
            h.get_by_label("Son görüşme");
            h.get_by_label("İkinci görüşme");
            assert!(h.query_by_label("Eski görüşme").is_none());
            h.get_by_label("Daha eski kayıtlar (1)").click();
            h.run_steps(3);
            h.get_by_label("Eski görüşme");
        }

        #[test]
        fn a_wrong_call_is_corrected_from_the_history() {
            let mut h = harness(world());
            h.run_steps(3);
            assert_eq!(h.state().tab.selected.as_deref(), Some(AYSE), "the contact the core opened is the open row");
            h.get_by_label("Düzelt").click();
            h.run_steps(2);
            h.get_by_label("Randevu verildi").click();
            h.run_steps(2);
            // The correction sits in the timeline, above the contact's form: its Save comes first.
            h.get_all_by_label("Kaydet").next().expect("a save button").click();
            h.run_steps(2);
            let sent = h.state().out.iter().map(inner).find_map(|c| match c {
                Command::FixCall { key, old, fix } => Some((key.clone(), old.outcome.clone(), fix.clone())),
                _ => None,
            });
            let (key, old, fix) = sent.expect("the correction is sent");
            assert_eq!((key.as_str(), old.as_str()), (AYSE, "İlgilenmiyor"));
            assert_eq!((fix.outcome.as_deref(), fix.delete, fix.reached), (Some("Randevu verildi"), false, Some(true)));
            confirm(&mut h, ListOp::Fix);
            h.run_steps(2);
            assert!(h.state().tab.fixing.is_none(), "the form closes once the core confirms");
        }

        #[test]
        fn a_call_logged_by_mistake_is_removed_after_a_second_press() {
            let mut h = harness(world());
            h.run_steps(3);
            h.get_by_label("Düzelt").click();
            h.run_steps(2);
            h.get_by_label("Kaydı sil").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::FixCall { .. })), 0, "one press only arms it");
            h.get_by_label("Evet, sil").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::FixCall { fix, .. } if fix.delete)), 1);
        }

        #[test]
        fn an_outcome_picks_the_status_and_asks_for_a_date() {
            let mut h = harness(world());
            h.run_steps(3);
            h.get_by_label("Ulaştım").click();
            h.run_steps(2);
            h.get_by_label("Randevu verildi").click();
            h.run_steps(2);
            assert_eq!(h.state().tab.form.status, "randevu", "one pick is one fact: the outcome moves the status");
            assert!(h.query_by_label("Sonraki arama (gerekli)").is_some(), "the date is asked for");
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0, "no save without the date");
            h.get_by_label("Yarın").click();
            h.run_steps(2);
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            let tomorrow = fmt_date(Local::now().date_naive() + Dur::days(1));
            let call = h.state().out.iter().map(inner).find_map(|c| match c {
                Command::LogCall { call, .. } => Some(call.clone()),
                _ => None,
            });
            let call = call.expect("the call is logged");
            assert_eq!(
                (call.reached, call.outcome.as_str(), call.status.as_str()),
                (true, "Randevu verildi", "randevu")
            );
            assert_eq!(call.next_call, tomorrow);
            // Unpicking the outcome would have put the status back.
            let mut f = Form { reached: Some(true), ..Form::default() };
            f.orig.status = "yeni".into();
            f.status = "yeni".into();
            let p = Profile::default();
            f.set_outcome("Randevu verildi", &p, &[], true);
            f.set_outcome("", &p, &[], true);
            assert_eq!(f.status, "yeni");
        }

        #[test]
        fn save_sends_the_call_then_the_update_with_one_press() {
            let mut h = harness(world());
            h.run_steps(3);
            h.get_by_label("Ulaştım").click();
            h.run_steps(2);
            h.get_by_label("Görüştük").click();
            h.state_mut().tab.form.note = "Cumartesi ofise gelecek".into();
            h.state_mut().tab.form.next_step = "Kat planını gönder".into();
            h.run_steps(2);
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            let calls = h.state().out.iter().map(inner).filter_map(|c| match c {
                Command::LogCall { key, call } => Some((key.clone(), call.clone())),
                _ => None,
            });
            let calls: Vec<_> = calls.collect();
            assert_eq!(calls.len(), 1);
            let (key, call) = &calls[0];
            assert_eq!(key, AYSE);
            assert_eq!((call.note.as_str(), call.status.as_str()), ("Cumartesi ofise gelecek", "görüşülüyor"));
            assert_eq!(sent(&h, |c| matches!(c, Command::UpdateContact { .. })), 0, "the update waits for the call");
            confirm(&mut h, ListOp::Call);
            h.run_steps(2);
            let update = h.state().out.iter().map(inner).find_map(|c| match c {
                Command::UpdateContact { patch, .. } => Some(patch.clone()),
                _ => None,
            });
            assert_eq!(
                update.expect("the next step follows by itself").next_step.as_deref(),
                Some("Kat planını gönder")
            );
            assert_eq!(sent(&h, |c| matches!(c, Command::AddNote { .. })), 0, "the note went with the call");
            confirm(&mut h, ListOp::Update);
            h.run_steps(2);
            assert_eq!(h.state().tab.selected, None, "the work on the contact is done: the row closes");
            assert!(h.state().tab.cursor.is_some(), "the cursor stays in the list for the next one");
        }

        #[test]
        fn the_whatsapp_button_preselects_and_records_nothing() {
            let mut h = harness(world());
            h.run_steps(3);
            h.get_all_by_label("WhatsApp").next().expect("Ayşe's WhatsApp button").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::OpenWhatsApp { key } if key == AYSE)), 1);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. } | Command::AddNote { .. })), 0);
            assert_eq!(h.state().tab.form.how, How::WhatsApp);
            assert!(h.query_by_label("Mesaj attıysan Kaydet'e bas").is_some());
            assert!(!h.state().tab.has_unsaved(Local::now().date_naive()), "leaving without sending loses nothing");
            answer(&mut h, true, None);
            h.run_steps(1);
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            let call = h.state().out.iter().map(inner).find_map(|c| match c {
                Command::LogCall { call, .. } => Some(call.clone()),
                _ => None,
            });
            let call = call.expect("Save logs the message");
            assert_eq!((call.channel.as_str(), call.reached), ("whatsapp", false));
        }

        #[test]
        fn a_call_dialled_through_the_phone_hides_the_result() {
            let mut w = world();
            w.st.connection = Connection::Connected { serial: "test".into() };
            w.cfg.phone.enabled = true;
            let mut h = harness(w);
            h.run_steps(3);
            h.get_all_by_label("📞 Ara").next().expect("Ayşe's call button").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::DialContact { key } if key == AYSE)), 1);
            assert!(h.query_by_label("Ulaştım").is_none(), "the call card records the result");
            assert!(h.query_by_label_contains("Sonuç arama kartında kaydedilir").is_some());
            // The phone dials: the result stays with the call card.
            answer(&mut h, true, None);
            h.state_mut().tab.form.note = "Fiyatı sordu".into();
            h.run_steps(1);
            assert!(h.query_by_label("Ulaştım").is_none());
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0, "never logged twice");
            assert_eq!(sent(&h, |c| matches!(c, Command::AddNote { text, .. } if text == "Fiyatı sordu")), 1);
        }

        #[test]
        fn text_without_a_result_is_saved_as_a_note() {
            let mut h = harness(world());
            h.run_steps(3);
            h.state_mut().tab.form.note = "Fiyat listesini istedi".into();
            h.run_steps(1);
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::AddNote { text, .. } if text == "Fiyat listesini istedi")), 1);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0);
        }

        #[test]
        fn another_contact_waits_while_input_is_unsaved() {
            let mut h = harness(world());
            h.run_steps(3);
            h.state_mut().tab.form.note = "eşiyle gelecek".into();
            h.get_all_by_label("Mehmet Deneme").next().unwrap().click();
            h.run_steps(2);
            assert_eq!(h.state().tab.selected.as_deref(), Some(AYSE));
            h.get_by_label("Bu kişide kal").click();
            h.run_steps(2);
            assert_eq!(h.state().tab.form.note, "eşiyle gelecek", "staying keeps the note");
            h.get_all_by_label("Mehmet Deneme").next().unwrap().click();
            h.run_steps(2);
            h.get_by_label("Kaydetmeden geç").click();
            h.run_steps(2);
            assert_eq!(h.state().tab.selected.as_deref(), Some(MEHMET));
            assert_eq!(sent(&h, |c| matches!(c, Command::LoadDetail { key } if key == MEHMET)), 1);
        }

        #[test]
        fn chips_switch_the_list_and_the_search_looks_everywhere() {
            let mut h = harness(world_due());
            h.run_steps(3);
            let b = |g, n| Item::Header(g, n);
            assert_eq!(
                shown(&h),
                [b(Group::Awaiting, 1), Item::Row(0), b(Group::Promised, 1), Item::Row(1)],
                "Bugün: one section per kind of work"
            );
            h.get_by_label("Eski adaylar (1)").click();
            h.run_steps(2);
            assert_eq!(shown(&h), [Item::Row(2)]);
            assert!(h.query_by_label_contains("Durum:").is_none(), "status chips only under Tümü");
            h.get_by_label("Tümü (4)").click();
            h.run_steps(2);
            assert_eq!(shown(&h).len(), 4);
            h.get_by_label("yeni (2)").click();
            h.run_steps(2);
            let mut rows = row_indexes(&shown(&h));
            rows.sort_unstable();
            assert_eq!(rows, [0, 2]);
            h.state_mut().tab.query = "sınama".into();
            h.run_steps(2);
            assert_eq!(shown(&h), [Item::Row(3)], "the search ignores the chip and the status");
        }

        #[test]
        fn nothing_due_opens_on_everyone_once() {
            let mut h = harness(world());
            h.run_steps(3);
            assert_eq!(h.state().tab.chip, Chip::All, "an empty Bugün falls back to Tümü");
            h.get_by_label("Bugün (0)").click();
            h.run_steps(3);
            assert_eq!(h.state().tab.chip, Chip::Today, "and does not flip back on the next frames");
            assert!(h.query_by_label("Bugün aranacak kimse kalmadı 👍").is_some());
        }

        #[test]
        fn the_keyboard_moves_opens_and_closes() {
            let mut h = harness(world_due());
            h.run_steps(3);
            h.key_press(egui::Key::ArrowDown);
            h.run_steps(2);
            assert_eq!(h.state().tab.cursor.as_deref(), Some(AYSE));
            h.key_press(egui::Key::ArrowDown);
            h.run_steps(2);
            assert_eq!(h.state().tab.cursor.as_deref(), Some(MEHMET));
            h.key_press(egui::Key::Enter);
            h.run_steps(2);
            assert_eq!(h.state().tab.selected.as_deref(), Some(MEHMET));
            assert_eq!(sent(&h, |c| matches!(c, Command::LoadDetail { key } if key == MEHMET)), 1);
            h.key_press(egui::Key::Escape);
            h.run_steps(2);
            assert_eq!(h.state().tab.selected, None, "Esc closes an untouched row");
            h.state_mut().tab.query = "zeynep".into();
            h.run_steps(1);
            h.key_press(egui::Key::Escape);
            h.run_steps(2);
            assert!(h.state().tab.query.is_empty(), "Esc clears the search");
        }

        #[test]
        fn an_added_contact_is_selected() {
            let mut h = harness(world());
            h.run_steps(3);
            h.state_mut().st.list_notice = Some(Notice {
                seq: 1,
                id: 0,
                ok: true,
                text: "Kişilere eklendi".into(),
                done: Some(ListOp::Add),
                select: Some(MEHMET.into()),
            });
            h.run_steps(2);
            assert_eq!(h.state().tab.selected.as_deref(), Some(MEHMET));
        }

        #[test]
        fn save_waits_for_its_own_answer() {
            // L8: until the core answers the call, Save is off and says so; another command's notice changes nothing.
            let mut h = harness(world());
            h.run_steps(3);
            h.get_by_label("Ulaştım").click();
            h.run_steps(2);
            h.get_by_label("Görüştük").click();
            h.run_steps(2);
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 1);
            h.state_mut().st.list_notice = Some(super::notice(1, 0, false, None));
            h.run_steps(2);
            assert!(h.query_by_label("Kaydediliyor…").is_some(), "still saving");
            assert_eq!(h.state().tab.form.outcome, "Görüştük");
            confirm(&mut h, ListOp::Call);
            h.run_steps(2);
            assert!(h.query_by_label("Kaydediliyor…").is_none());
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 1, "logged once");
        }

        #[test]
        fn fields_without_a_column_say_where_to_choose_one() {
            // L3: no next-step column mapped: the field is not offered. L6: no date column: an outcome that needs a
            // date says why Save is off and where to fix it.
            let mut w = world();
            w.cfg.contacts.next_step.clear();
            Arc::make_mut(&mut w.st.list).has_date = false;
            let mut h = harness(w);
            h.run_steps(3);
            assert!(h.query_by_label("Ne konuşulacak?").is_none());
            assert!(h.query_by_label_contains("Ayarlar › Kişi listesi").is_some(), "the hint names the setting");
            h.get_by_label("Ulaştım").click();
            h.run_steps(2);
            h.get_by_label("Sonra ara").click();
            h.run_steps(2);
            assert!(h.query_by_label_contains("tarih sütunu seçilmemiş").is_some());
            h.get_by_label("Kaydet").click();
            h.run_steps(2);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0, "the core would refuse it");
        }

        #[test]
        fn enter_in_the_search_opens_what_was_found() {
            // L9: the cursor is still on Ayşe from before; the search finds only Mehmet.
            let mut h = harness(world_due());
            h.run_steps(3);
            h.state_mut().tab.cursor = Some(AYSE.into());
            h.state_mut().tab.query = "mehmet".into();
            h.run_steps(2);
            h.key_press(egui::Key::Enter);
            h.run_steps(2);
            assert_eq!(h.state().tab.selected.as_deref(), Some(MEHMET));
            // The open row stays in sight while another search runs.
            h.state_mut().tab.query = "zeynep".into();
            h.run_steps(2);
            assert_eq!(shown(&h), [Item::Row(2), Item::Row(1)]);
        }

        #[test]
        fn ctrl_enter_saves_the_form_the_cursor_is_in() {
            // L10: the WhatsApp button left the contact's form ready to log a message; Ctrl+Enter in the correction
            // saves the correction, not the message.
            let mut h = harness(world());
            h.run_steps(3);
            h.get_all_by_label("WhatsApp").next().expect("Ayşe's WhatsApp button").click();
            h.run_steps(2);
            answer(&mut h, true, None);
            h.run_steps(1);
            h.get_by_label("Düzelt").click();
            h.run_steps(2);
            h.state_mut().tab.fixing.as_mut().unwrap().note = "yanlış kişiydi".into();
            let note = field_id(FormKind::Fix, "note", AYSE);
            h.ctx.memory_mut(|m| m.request_focus(note));
            h.run_steps(2);
            h.key_press_modifiers(Modifiers::COMMAND, egui::Key::Enter);
            h.run_steps(2);
            assert_eq!(
                sent(
                    &h,
                    |c| matches!(c, Command::FixCall { fix, .. } if fix.note.as_deref() == Some("yanlış kişiydi"))
                ),
                1
            );
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0, "the message is not logged");
        }

        #[test]
        fn ctrl_enter_after_a_chip_saves_the_open_correction() {
            // N3: the same row, but only the outcome is corrected, with a chip: no text field has the keyboard.
            let mut h = harness(world());
            h.run_steps(3);
            h.get_all_by_label("WhatsApp").next().expect("Ayşe's WhatsApp button").click();
            h.run_steps(2);
            answer(&mut h, true, None);
            h.run_steps(1);
            h.get_by_label("Düzelt").click();
            h.run_steps(2);
            h.get_by_label("Görüştük").click();
            h.run_steps(2);
            h.key_press_modifiers(Modifiers::COMMAND, egui::Key::Enter);
            h.run_steps(2);
            let fixed =
                |c: &Command| matches!(c, Command::FixCall { fix, .. } if fix.outcome.as_deref() == Some("Görüştük"));
            assert_eq!(sent(&h, fixed), 1);
            assert_eq!(sent(&h, |c| matches!(c, Command::LogCall { .. })), 0, "the message is not logged");
        }

        #[test]
        fn ctrl_enter_from_no_field_saves_the_form_on_top() {
            // N3: the correction first, then "+ Kişi ekle", else the open contact's form.
            let mut tab = ListUi::default();
            assert_eq!(tab.unfocused_form(), FormKind::Main);
            tab.add_open = true;
            assert_eq!(tab.unfocused_form(), FormKind::Add);
            tab.fixing = Some(FixForm::open(&call("İlgilenmiyor"), UiLanguage::Tr));
            assert_eq!(tab.unfocused_form(), FormKind::Fix);
        }

        #[test]
        fn an_empty_list_offers_adding_and_importing() {
            let mut w = world();
            w.st = state(Vec::new(), None);
            // A data folder of its own, so the welcome panel does not look for the user's.
            w.cfg.data_dir = Some(PathBuf::from("ornek-veri"));
            let mut h = harness(w);
            h.run_steps(3);
            assert!(h.query_by_label("Kişi listen boş").is_some());
            h.get_by_label("Listeyi içe aktar (CSV / Excel'den kaydedilmiş)").click();
            h.run_steps(2);
            assert!(h.state_mut().tab.take_import_request(), "the app is asked to open the import dialog");
            assert!(!h.state_mut().tab.take_import_request(), "once");
        }
    }

    const TODAY: &str = "2026-11-25";

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// A command as the core handles it: a numbered list command's own command.
    fn inner(c: &Command) -> &Command {
        match c {
            Command::List { cmd, .. } => cmd,
            c => c,
        }
    }

    /// Mehmet's detail, with nothing in it.
    fn detail() -> Detail {
        Detail {
            contact: row("Mehmet Deneme", "+905550000002", "", "", "").summary,
            fields: Default::default(),
            calls: Vec::new(),
            notes: Vec::new(),
            archives: Vec::new(),
            followup: Followup::default(),
            events: Vec::new(),
        }
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn row(name: &str, phone: &str, status: &str, date: &str, extra: &str) -> ListRow {
        let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
        ListRow {
            summary: ContactSummary {
                id: String::new(),
                name: name.into(),
                phone: phone.into(),
                status: status.into(),
                next_step: String::new(),
                next_step_date: date.into(),
            },
            search: fold(&format!("{name} {phone} {status} {extra} {digits}")),
            key: format!("tel:{phone}"),
            due: date.into(),
            due_unreadable: false,
            shown: Vec::new(),
            followup: Followup::default(),
            has_number: !phone.is_empty(),
            whatsapp_id: String::new(),
        }
    }

    /// `r`, due today in `section` at `order` inside it.
    fn due(mut r: ListRow, section: Section, order: i64) -> ListRow {
        r.followup.section = section;
        r.followup.due_today = true;
        r.followup.order = (0, order);
        r
    }

    fn contacted(mut r: ListRow, when: &str, dir: Dir, two_way: bool) -> ListRow {
        r.followup.last_contact = Some(LastContact {
            at: at(when),
            timed: true,
            channel: Channel::Phone,
            dir,
            two_way,
            attempt: dir == Dir::Out && !two_way,
            summary: String::new(),
        });
        r
    }

    fn sample() -> Vec<ListRow> {
        vec![
            row("Ayşe Örnek", "+905550000001", "yeni", "2026-11-20", "ilan"),
            row("Mehmet Deneme", "+905550000002", "Görüşüldü", "2026-11-25", "tapu"),
            row("Zeynep Test", "+905550000003", "yeni", "", "Merkez"),
            row("Ali Sınama", "+905550000004", "Sonra ara", "2026-12-01", ""),
        ]
    }

    fn snapshot(rows: Vec<ListRow>) -> ListSnapshot {
        ListSnapshot { revision: 1, rows, has_status: true, has_date: true, ..ListSnapshot::default() }
    }

    fn view(chip: Chip) -> ViewKey {
        ViewKey {
            revision: 1,
            today: day(TODAY),
            query: String::new(),
            chip,
            status: None,
            sort: Sort::Date,
            selected: None,
            touched_open: false,
        }
    }

    #[test]
    fn empty_filter_keeps_everything() {
        assert_eq!(filter_rows(&sample(), "", "", false, TODAY), vec![0, 1, 2, 3]);
    }

    #[test]
    fn text_matches_folded() {
        let rows = sample();
        assert_eq!(filter_rows(&rows, "AYSE", "", false, TODAY), vec![0]);
        assert_eq!(filter_rows(&rows, "örnek", "", false, TODAY), vec![0]);
        assert_eq!(filter_rows(&rows, "merkez", "", false, TODAY), vec![2]);
    }

    #[test]
    fn digits_match_with_leading_zero_and_spaces() {
        let rows = sample();
        assert_eq!(filter_rows(&rows, "0555 000 00 02", "", false, TODAY), vec![1]);
        assert_eq!(filter_rows(&rows, "+90 555 000 0003", "", false, TODAY), vec![2]);
    }

    #[test]
    fn status_is_exact_and_folded() {
        assert_eq!(filter_rows(&sample(), "", "GÖRÜŞÜLDÜ", false, TODAY), vec![1]);
        assert_eq!(filter_rows(&sample(), "", "yen", false, TODAY), Vec::<usize>::new());
    }

    #[test]
    fn due_follows_the_rules_and_leaves_out_who_was_contacted_today() {
        // 0.1: "due" is the engine's verdict, not the date column; a contact called today is done for today.
        let rows = vec![
            due(row("A", "+905550000001", "", "", ""), Section::FollowUp, 1),
            contacted(
                due(row("B", "+905550000002", "", "", ""), Section::FollowUp, 1),
                "2026-11-25 10:00",
                Dir::Out,
                false,
            ),
            contacted(
                due(row("C", "+905550000003", "", "", ""), Section::FollowUp, 1),
                "2026-11-24 10:00",
                Dir::Out,
                true,
            ),
            row("D", "+905550000004", "", "2026-11-01", ""),
        ];
        assert_eq!(filter_rows(&rows, "", "", true, TODAY), vec![0, 2]);
        assert_eq!(filter_rows(&rows, "", "", true, "not a day"), vec![0, 1, 2]);
    }

    #[test]
    fn touched_needs_our_move_or_a_talk() {
        let f =
            |when: &str, dir, two_way| contacted(row("A", "+905550000001", "", "", ""), when, dir, two_way).followup;
        let today = day(TODAY);
        assert!(touched_on(&f("2026-11-25 09:00", Dir::Out, false), today), "an unanswered try counts");
        assert!(touched_on(&f("2026-11-25 09:00", Dir::In, true), today), "they called and we talked");
        assert!(!touched_on(&f("2026-11-25 09:00", Dir::In, false), today), "a missed call is still to do");
        assert!(!touched_on(&f("2026-11-24 09:00", Dir::Out, true), today));
        assert!(!touched_on(&Followup::default(), today));
        // L1: a message from them is two-way in the history file but answers nothing, and a contact waiting for
        // our reply is never done.
        let mut wrote = f("2026-11-25 10:00", Dir::In, true);
        wrote.last_contact.as_mut().unwrap().channel = Channel::WhatsApp;
        assert!(!touched_on(&wrote, today), "they wrote: still to do");
        let mut met = f("2026-11-25 10:00", Dir::In, true);
        met.last_contact.as_mut().unwrap().channel = Channel::InPerson;
        assert!(touched_on(&met, today), "they came by and we talked");
        let mut awaiting = f("2026-11-25 09:00", Dir::Out, true);
        awaiting.section = Section::AwaitingReply;
        assert!(!touched_on(&awaiting, today));
    }

    #[test]
    fn a_message_from_them_today_stays_under_awaiting_a_reply() {
        // L1: the history file has their WhatsApp message of 10:00 today; the engine says they wait for us.
        let mut r = due(row("Ayşe Örnek", "+905550000001", "", "", ""), Section::AwaitingReply, 1);
        r = contacted(r, "2026-11-25 10:00", Dir::In, true);
        r.followup.last_contact.as_mut().unwrap().channel = Channel::WhatsApp;
        r.followup.reason = Reason::WroteUs { channel: Channel::WhatsApp, at: at("2026-11-25 10:00") };
        let list = snapshot(vec![r]);
        let m = Model::build(&list, day(TODAY));
        assert_eq!(build_items(&list.rows, &m, &view(Chip::Today)), [Item::Header(Group::Awaiting, 1), Item::Row(0)]);
        assert_eq!((m.counts.due, m.counts.touched), (1, 0), "not counted as contacted today");
        assert_eq!(when_label(&list.rows[0], m.touched[0], day(TODAY), UiLanguage::Tr).0, "Bugün");
    }

    #[test]
    fn today_is_cut_into_sections_in_work_order() {
        let mut stale = due(row("Quota", "+905550000005", "", "", ""), Section::Stale, 1);
        stale.followup.quota = true;
        let mut not_picked = row("Stale", "+905550000006", "", "", "");
        not_picked.followup.section = Section::Stale;
        let rows = vec![
            due(row("Late", "+905550000001", "", "", ""), Section::AwaitingReply, 9),
            due(row("Early", "+905550000002", "", "", ""), Section::AwaitingReply, 1),
            due(row("Promise", "+905550000003", "", "", ""), Section::Promised, 1),
            due(row("Follow", "+905550000004", "", "", ""), Section::FollowUp, 1),
            stale,
            not_picked,
            contacted(
                due(row("Done", "+905550000007", "", "", ""), Section::FollowUp, 1),
                "2026-11-25 09:00",
                Dir::Out,
                true,
            ),
        ];
        let list = snapshot(rows);
        let m = Model::build(&list, day(TODAY));
        let items = build_items(&list.rows, &m, &view(Chip::Today));
        use Item::{Header as H, Row as R};
        assert_eq!(
            items,
            [
                H(Group::Awaiting, 2),
                R(1),
                R(0),
                H(Group::Promised, 1),
                R(2),
                H(Group::FollowUp, 1),
                R(3),
                H(Group::Quota, 1),
                R(4),
                H(Group::Touched, 1),
            ]
        );
        let open = ViewKey { touched_open: true, ..view(Chip::Today) };
        assert_eq!(build_items(&list.rows, &m, &open).last(), Some(&R(6)), "the fold opens");
        // The open row stays in sight although it is not on today's list.
        let selected = ViewKey { selected: Some(list.rows[5].key.clone()), ..view(Chip::Today) };
        assert_eq!(build_items(&list.rows, &m, &selected).last(), Some(&R(5)));
        assert_eq!((m.counts.due, m.counts.touched, m.counts.stale, m.counts.all), (5, 1, 2, 7));
    }

    #[test]
    fn the_other_chips_and_their_counts() {
        let mut held = row("Held", "+905550000001", "beklemede", "", "");
        held.followup.section = Section::OnHold;
        let mut message = row("Message", "+905550000002", "beklemede", "", "");
        message.followup.section = Section::OnHold;
        message.followup.reason = Reason::MessageDue { days: 31 };
        let mut closed = row("Closed", "", "satış", "", "");
        closed.followup.section = Section::Closed;
        let mut tomorrow = row("Tomorrow", "+905550000004", "", "", "");
        tomorrow.followup.next_date = Some(day("2026-11-26"));
        let rows = vec![held, message, row("Nameless", "", "yeni", "", ""), closed, tomorrow];
        let list = snapshot(rows);
        let m = Model::build(&list, day(TODAY));
        assert_eq!((m.counts.on_hold, m.counts.no_number, m.counts.tomorrow), (2, 1, 1), "a closed one is not missing");
        assert_eq!(build_items(&list.rows, &m, &view(Chip::OnHold)), [Item::Row(1), Item::Row(0)], "message due first");
        assert_eq!(build_items(&list.rows, &m, &view(Chip::NoNumber)), [Item::Row(2)]);
    }

    #[test]
    fn everyone_by_date_puts_dated_first_then_new_then_recent_and_closed_last() {
        // 0.6: a new lead does not sink to the bottom of Tümü.
        let mut dated = row("Dated", "+905550000001", "", "", "");
        dated.followup.next_date = Some(day("2026-11-27"));
        let mut overdue = row("Overdue", "+905550000002", "", "", "");
        overdue.followup.next_date = Some(day("2026-11-20"));
        let old_contact = contacted(row("Old", "+905550000003", "", "", ""), "2026-10-01 10:00", Dir::Out, true);
        let recent = contacted(row("Recent", "+905550000004", "", "", ""), "2026-11-20 10:00", Dir::Out, true);
        let mut closed = row("Closed", "+905550000005", "", "", "");
        closed.followup.section = Section::Closed;
        closed.followup.next_date = Some(day("2026-11-21"));
        let older_new = row("First added", "+905550000006", "", "", "");
        let newest = row("Just added", "+905550000007", "", "", "");
        let rows = vec![dated, overdue, old_contact, recent, closed, older_new, newest];
        let list = snapshot(rows);
        let m = Model::build(&list, day(TODAY));
        let items = build_items(&list.rows, &m, &view(Chip::All));
        assert_eq!(row_indexes(&items), [1, 0, 6, 5, 3, 2, 4]);
        let by_last = ViewKey { sort: Sort::LastContact, ..view(Chip::All) };
        assert_eq!(row_indexes(&build_items(&list.rows, &m, &by_last))[..2], [3, 2]);
        let by_name = ViewKey { sort: Sort::Name, ..view(Chip::All) };
        assert_eq!(row_indexes(&build_items(&list.rows, &m, &by_name))[0], 4, "Closed comes first by name");
    }

    #[test]
    fn the_shown_list_is_built_only_when_its_inputs_change() {
        let list = snapshot(sample());
        let mut tab = ListUi { chip: Chip::All, ..ListUi::default() };
        tab.model = Some(Model::build(&list, day(TODAY)));
        let a = tab.items(&list, day(TODAY));
        let b = tab.items(&list, day(TODAY));
        assert!(Rc::ptr_eq(&a, &b), "a frame reuses the list");
        tab.query = "ayşe".into();
        let c = tab.items(&list, day(TODAY));
        assert!(!Rc::ptr_eq(&a, &c));
        assert_eq!(*c, [Item::Row(0)]);
    }

    fn profile() -> Profile {
        Profile::default()
    }

    fn statuses() -> Vec<(String, usize)> {
        ["yeni", "görüşülüyor", "randevu", "kaybedildi"].iter().map(|s| (s.to_string(), 1)).collect()
    }

    fn form(status: &str, date: &str) -> Form {
        let c = ContactSummary {
            id: String::new(),
            name: "Ayşe Örnek".into(),
            phone: "+905550000001".into(),
            status: status.into(),
            next_step: String::new(),
            next_step_date: date.into(),
        };
        Form::load(&c, date, vec!["Bilgi".into()], UiLanguage::Tr)
    }

    const ALL: Caps = Caps { status: true, date: true, next_step: true, interest: true };

    #[test]
    fn an_effect_moves_the_status_only_from_where_it_applies() {
        // 0.14: "Görüştük" moves a new lead to "görüşülüyor", but not a lead that already has a quote.
        let mut f = form("yeni", "");
        f.reached = Some(true);
        f.set_outcome("Görüştük", &profile(), &statuses(), true);
        assert_eq!(f.status, "görüşülüyor");
        let mut f = form("teklif verildi", "");
        f.set_outcome("Görüştük", &profile(), &statuses(), true);
        assert_eq!(f.status, "teklif verildi");
        // A status picked by hand wins and is sent even when it equals the stored one.
        let mut f = form("yeni", "");
        f.reached = Some(true);
        f.pick_status("yeni");
        f.set_outcome("İlgilenmiyor", &profile(), &statuses(), true);
        assert_eq!(f.status, "yeni");
        let plan = f.plan("k", ALL, false, day(TODAY));
        assert!(matches!(&plan[0], Command::LogCall { call, .. } if call.status == "yeni"));
        // "Mesaj attım" is a WhatsApp message.
        let mut f = form("yeni", "");
        f.reached = Some(false);
        f.set_outcome("Mesaj attım", &profile(), &statuses(), true);
        assert_eq!(f.how, How::WhatsApp);
    }

    #[test]
    fn a_logged_contact_goes_with_the_call_and_the_rest_in_one_update() {
        let mut f = form("yeni", "");
        f.reached = Some(true);
        f.set_outcome("Randevu verildi", &profile(), &statuses(), true);
        assert!(f.needs_date(&profile(), false));
        assert_eq!(f.date_problem(day(TODAY), true, false), Some(DateProblem::Missing));
        f.date = "5.12.2026".into();
        f.note = " Cumartesi gelecek ".into();
        f.next_step = "Planları hazırla".into();
        f.interests.push("Randevu".into());
        let plan = f.plan("k", ALL, false, day(TODAY));
        let [Command::LogCall { call, .. }, Command::UpdateContact { patch, .. }] = plan.as_slice() else {
            panic!("{plan:?}")
        };
        assert_eq!(
            (call.reached, call.outcome.as_str(), call.note.as_str(), call.status.as_str()),
            (true, "Randevu verildi", "Cumartesi gelecek", "randevu")
        );
        assert_eq!((call.next_call.as_str(), call.channel.as_str()), ("2026-12-05", ""));
        let want = Patch {
            next_step: Some("Planları hazırla".into()),
            interest: Some("Bilgi, Randevu".into()),
            ..Patch::default()
        };
        assert_eq!(*patch, want);
        // A WhatsApp message nobody answered yet, and a meeting.
        let mut f = form("yeni", "");
        f.how = How::WhatsApp;
        let plan = f.plan("k", ALL, false, day(TODAY));
        assert!(matches!(&plan[..], [Command::LogCall { call, .. }] if !call.reached && call.channel == "whatsapp"));
        f.how = How::InPerson;
        let plan = f.plan("k", ALL, false, day(TODAY));
        assert!(matches!(&plan[..], [Command::LogCall { call, .. }] if call.reached && call.channel == "in-person"));
    }

    #[test]
    fn a_dialled_call_is_never_logged_twice() {
        // 0.5: the call card records a call dialled through the phone; the list saves only the rest.
        let mut f = form("yeni", "");
        f.reached = Some(true);
        f.note = "Fiyatı sordu".into();
        f.status = "görüşülüyor".into();
        let plan = f.plan("k", ALL, true, day(TODAY));
        assert!(matches!(&plan[0], Command::AddNote { text, .. } if text == "Fiyatı sordu"));
        assert!(
            matches!(&plan[1], Command::UpdateContact { patch, .. } if patch.status.as_deref() == Some("görüşülüyor"))
        );
        assert_eq!(plan.len(), 2);
    }

    #[test]
    fn unmapped_columns_are_never_sent() {
        let mut f = form("yeni", "");
        f.status = "randevu".into();
        f.date = "2026-12-01".into();
        f.next_step = "kat planını gönder".into();
        f.interests.clear();
        let none = Caps { status: false, date: false, next_step: false, interest: false };
        assert!(f.plan("k", none, false, day(TODAY)).is_empty());
        let plan = f.plan("k", ALL, false, day(TODAY));
        let [Command::UpdateContact { patch, .. }] = plan.as_slice() else { panic!("{plan:?}") };
        assert_eq!(patch.status.as_deref(), Some("randevu"));
        assert_eq!(patch.next_step_date.as_deref(), Some("2026-12-01"));
        assert_eq!(patch.next_step.as_deref(), Some("kat planını gönder"));
        assert_eq!(patch.interest.as_deref(), Some(""));
        // L3: a list imported without a next-step column: the step is not offered, and a logged call goes alone.
        let no_step = Caps { next_step: false, ..ALL };
        f.reached = Some(true);
        let plan = f.plan("k", no_step, false, day(TODAY));
        assert!(
            matches!(&plan[..], [Command::LogCall { .. }, Command::UpdateContact { patch, .. }]
            if patch.next_step.is_none()),
            "{plan:?}"
        );
    }

    #[test]
    fn an_overdue_date_is_emptied_when_a_contact_is_logged() {
        // 0.2: a logged call does not leave the old promise on the contact.
        let today = day(TODAY);
        let mut f = form("yeni", "2026-11-20");
        assert_eq!(f.date, "20.11.2026");
        assert!(!f.dirty(today), "the same date shown the Turkish way is no change");
        f.reached = Some(false);
        f.sync_date(false, today);
        assert!(f.date.is_empty(), "the rules take over");
        let plan = f.plan("k", ALL, false, today);
        assert!(matches!(&plan[0], Command::LogCall { call, .. } if call.next_call.is_empty()));
        assert!(
            matches!(&plan[1], Command::UpdateContact { patch, .. } if patch.next_step_date.as_deref() == Some(""))
        );
        f.reached = None;
        f.sync_date(false, today);
        assert_eq!(f.date, "20.11.2026", "nothing logged any more: the date comes back");
        assert!(!f.dirty(today));
        // A future date stays.
        let mut f = form("yeni", "2026-12-01");
        f.reached = Some(true);
        f.sync_date(false, today);
        assert_eq!(f.date, "01.12.2026");
    }

    #[test]
    fn dates_are_read_the_turkish_way() {
        // 0.15
        let today = day(TODAY);
        for (typed, iso) in [
            ("5.12.2026", "2026-12-05"),
            ("5/12/2026", "2026-12-05"),
            ("2026-12-05", "2026-12-05"),
            ("yarın", "2026-11-26"),
            ("+3", "2026-11-28"),
        ] {
            assert_eq!(iso_date(typed, today).as_deref(), Some(iso), "{typed}");
            assert!(date_valid(typed, today));
        }
        assert!(!date_valid("sonra", today));
        assert_eq!(date_for_field("2026-12-05", UiLanguage::Tr), "05.12.2026");
        assert_eq!(date_for_field("2026-12-05", UiLanguage::En), "2026-12-05");
        assert_eq!(day_week(day("2026-11-29"), today, UiLanguage::Tr), "29.11 Pazar");
    }

    fn notice(seq: u64, id: u64, ok: bool, done: Option<ListOp>) -> Notice {
        Notice { seq, id, ok, text: String::new(), done, select: None }
    }

    #[test]
    fn a_form_is_cleared_only_by_its_own_confirmation() {
        // Only the notice that carries a command's id settles it: never another command's notice, never a timeout.
        let n = |id, done| notice(9, id, true, done);
        assert_eq!(settle(3, ListOp::Call, None), Settled::Waiting);
        assert_eq!(settle(3, ListOp::Call, Some(&n(2, Some(ListOp::Call)))), Settled::Waiting, "another command's");
        assert_eq!(settle(3, ListOp::Call, Some(&n(4, None))), Settled::Waiting, "a later command's");
        assert_eq!(settle(3, ListOp::Call, Some(&n(3, Some(ListOp::Call)))), Settled::Done);
        assert_eq!(settle(3, ListOp::Call, Some(&n(3, Some(ListOp::Note)))), Settled::Failed);
        assert_eq!(settle(3, ListOp::Call, Some(&n(3, None))), Settled::Failed);
    }

    #[test]
    fn a_slow_call_is_never_taken_as_failed() {
        // L8: the core takes long over the call (a file lock, a dial queued before it) and another command's notice
        // comes first. The call stays out, Save stays off, and a WhatsApp click waits for its turn.
        let today = day(TODAY);
        let mut tab = ListUi::default();
        tab.form.note = "Fiyatı sordu".into();
        let call = ManualCall { note: "Fiyatı sordu".into(), ..ManualCall::default() };
        tab.send(vec![Command::LogCall { key: "tel:A".into(), call }], None);
        tab.enqueue(Asked::Other, Command::OpenWhatsApp { key: "tel:B".into() });
        let mut out = Vec::new();
        tab.pump(&mut out);
        tab.pump(&mut out);
        assert!(matches!(out.as_slice(), [Command::List { id: 1, cmd }] if matches!(**cmd, Command::LogCall { .. })));
        let mut st = AppState::new(Config::default());
        st.list_notice = Some(notice(1, 0, false, None));
        tab.settle_pending(&st, today);
        assert!(tab.form_writing() && tab.form.note == "Fiyatı sordu", "another command's notice says nothing");
        st.list_notice = Some(notice(2, 1, true, Some(ListOp::Call)));
        tab.settle_pending(&st, today);
        assert!(!tab.form_writing() && tab.form.note.is_empty(), "its own notice clears the form");
        out.clear();
        tab.pump(&mut out);
        assert!(
            matches!(out.as_slice(), [Command::List { id: 2, cmd }] if matches!(**cmd, Command::OpenWhatsApp { .. }))
        );
    }

    #[test]
    fn a_dialled_contact_hides_its_result_until_the_call_is_recorded() {
        // L4: the flag is kept apart from the open row; only the dial's own refusal, "Aramadım" or the call's record
        // ends it.
        let now = at("2026-11-25 10:00") + Dur::seconds(40);
        let today = now.date();
        let mut tab = ListUi::default();
        let mut out = Vec::new();
        tab.request_select("tel:A".into(), today, &mut out);
        tab.seen = Some(("tel:A".into(), 1));
        tab.form.note = "kat planı".into();
        tab.dial("tel:B".into(), now, &mut out);
        assert_eq!(tab.switch_to.as_deref(), Some("tel:B"), "the open row has unsaved input: the switch waits");
        assert!(tab.is_dialled("tel:B"), "but the dial is known at once");
        tab.pump(&mut out);
        let dial = tab.waiting.as_ref().map(|w| w.id).unwrap();
        tab.deselect();
        tab.select("tel:B".into());
        tab.deselect();
        assert!(tab.is_dialled("tel:B"), "closing or switching rows keeps it");
        let mut st = AppState::new(Config::default());
        st.list_notice = Some(notice(1, 0, false, None));
        tab.settle_pending(&st, today);
        assert!(tab.is_dialled("tel:B"), "another command's failure does not end it");
        st.list_notice = Some(notice(2, dial, false, None));
        tab.settle_pending(&st, today);
        assert!(!tab.is_dialled("tel:B"), "the dial's own refusal does");
        // The call card's record: an outgoing phone call from the minute of the dial on.
        let rec = |time: &str, direction, channel: &str| CallRecord {
            time: time.into(),
            number: "+905550000002".into(),
            name: String::new(),
            direction,
            duration_sec: Some(30),
            reached: Some(true),
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            archive: String::new(),
            channel: channel.into(),
        };
        let with = |calls| Detail { calls, ..detail() };
        let dial = Dialled { key: "tel:B".into(), at: now, before: 0 };
        assert!(call_recorded(&with(vec![rec("2026-11-25 10:00", Direction::Outgoing, "")]), &dial));
        assert!(!call_recorded(&with(vec![rec("2026-11-25 09:59", Direction::Outgoing, "")]), &dial), "an older call");
        assert!(!call_recorded(&with(vec![rec("2026-11-25 10:03", Direction::Incoming, "")]), &dial), "they called");
        assert!(!call_recorded(&with(vec![rec("2026-11-25 10:03", Direction::Outgoing, "whatsapp")]), &dial));
    }

    #[test]
    fn a_record_of_an_earlier_call_in_the_same_minute_does_not_end_the_dial() {
        // N2: Ara at 10:05:05, nobody answers, the card records "10:05"; Ara again at 10:05:50. The first call's
        // record is in the shown history, so the second call's result stays hidden until its own record comes.
        let first = at("2026-11-25 10:05") + Dur::seconds(5);
        let second = at("2026-11-25 10:05") + Dur::seconds(50);
        let rec = |time: &str| CallRecord {
            time: time.into(),
            number: "+905550000002".into(),
            name: String::new(),
            direction: Direction::Outgoing,
            duration_sec: Some(0),
            reached: Some(false),
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            archive: String::new(),
            channel: String::new(),
        };
        let history = |n: usize| Detail { calls: vec![rec("2026-11-25 10:05"); n], ..detail() };
        let view =
            |key: &str, n| Arc::new(DetailView { revision: 1, key: key.into(), detail: Some(history(n)), error: None });
        let mut tab = ListUi::default();
        let mut out = Vec::new();
        tab.dial("tel:B".into(), first, &mut out);
        assert!(call_recorded(&history(1), &tab.dialled[0]), "the first call's record");
        tab.last_detail = Some(view("tel:B", 1));
        tab.dial("tel:B".into(), second, &mut out);
        assert_eq!(tab.dialled.len(), 1);
        assert!(!call_recorded(&history(1), &tab.dialled[0]), "the first call's record is not this one's");
        assert!(call_recorded(&history(2), &tab.dialled[0]), "the second call's own record");
        // Another contact's history says nothing about this one (with no dial of B still waiting for its record).
        tab.dialled.clear();
        tab.last_detail = Some(view("tel:A", 1));
        tab.dial("tel:B".into(), second, &mut out);
        assert_eq!(tab.dialled[0].before, 0);
    }

    #[test]
    fn a_redial_before_the_first_record_waits_for_its_own() {
        // R3: Ara at 10:05:05, nobody answers; the clean card stays on screen and writes nothing. Ara again at
        // 10:05:50: the redial's card replaces the first one, which only then records "10:05". That record is the
        // first call's, so the second call's result stays hidden until a second record comes.
        let first = at("2026-11-25 10:05") + Dur::seconds(5);
        let second = at("2026-11-25 10:05") + Dur::seconds(50);
        let rec = |time: &str| CallRecord {
            time: time.into(),
            number: "+905550000002".into(),
            name: String::new(),
            direction: Direction::Outgoing,
            duration_sec: Some(0),
            reached: Some(false),
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            archive: String::new(),
            channel: String::new(),
        };
        let history = |n: usize| Detail { calls: vec![rec("2026-11-25 10:05"); n], ..detail() };
        let view =
            |key: &str, n| Arc::new(DetailView { revision: 1, key: key.into(), detail: Some(history(n)), error: None });
        let mut tab = ListUi::default();
        let mut out = Vec::new();
        tab.last_detail = Some(view("tel:B", 0));
        tab.dial("tel:B".into(), first, &mut out);
        tab.end_recorded_dial("tel:B", &history(0));
        tab.dial("tel:B".into(), second, &mut out);
        assert_eq!(tab.dialled.len(), 1);
        assert_eq!(tab.dialled[0].before, 1, "the first call's record is still to come");
        tab.end_recorded_dial("tel:B", &history(1));
        assert!(tab.is_dialled("tel:B"), "the first call's record does not end the second dial");
        tab.end_recorded_dial("tel:B", &history(2));
        assert!(!tab.is_dialled("tel:B"), "the second call's own record does");
        // The phone answered the first dial a minute later (dial mode: the user confirms on the phone), so its
        // record says 10:06, the redial's minute. The redial still waits for a record of its own.
        let first = at("2026-11-25 10:05") + Dur::seconds(48);
        let second = at("2026-11-25 10:06") + Dur::seconds(40);
        let late = |n: usize| Detail { calls: vec![rec("2026-11-25 10:06"); n], ..detail() };
        tab.last_detail = Some(view("tel:B", 0));
        tab.dial("tel:B".into(), first, &mut out);
        tab.dial("tel:B".into(), second, &mut out);
        assert_eq!((tab.dialled[0].at, tab.dialled[0].before), (first, 1));
        tab.end_recorded_dial("tel:B", &late(1));
        assert!(tab.is_dialled("tel:B"), "the first call's late record does not end the second dial");
        tab.end_recorded_dial("tel:B", &late(2));
        assert!(!tab.is_dialled("tel:B"));
        // A dial long ago that was never confirmed is forgotten: the redial counts from its own minute.
        tab.dial("tel:B".into(), at("2026-11-25 09:00"), &mut out);
        tab.dial("tel:B".into(), at("2026-11-25 10:05") + Dur::seconds(10), &mut out);
        assert_eq!((tab.dialled[0].at, tab.dialled[0].before), (at("2026-11-25 10:05") + Dur::seconds(10), 0));
    }

    #[test]
    fn an_outcome_that_is_no_longer_shown_is_unpicked() {
        // L5: leaving Yüz yüze hides the outcome chips: the outcome and the status it picked go with them.
        let p = profile();
        let mut f = form("yeni", "");
        f.how = How::InPerson;
        f.set_outcome("Randevu verildi", &p, &statuses(), true);
        assert_eq!(f.status, "randevu");
        f.drop_hidden_outcome(&p, &statuses(), true, false);
        assert_eq!(f.outcome, "Randevu verildi", "still shown");
        f.how = How::Phone;
        f.drop_hidden_outcome(&p, &statuses(), true, false);
        assert_eq!((f.outcome.as_str(), f.status.as_str()), ("", "yeni"));
        assert!(f.plan("k", ALL, false, day(TODAY)).is_empty(), "nothing hidden is sent");
        // Dialled after the pick: the call card has the result.
        let mut f = form("yeni", "");
        f.reached = Some(true);
        f.set_outcome("Görüştük", &p, &statuses(), true);
        f.drop_hidden_outcome(&p, &statuses(), true, true);
        assert_eq!((f.outcome.as_str(), f.reached, f.status.as_str()), ("", None, "yeni"));
    }

    #[test]
    fn a_kept_date_goes_with_an_outcome_that_needs_one() {
        // L2: the appointment is tomorrow; the user calls, picks "Randevu verildi" and leaves the date as shown.
        let today = day(TODAY);
        let mut f = form("randevu", "2026-11-26");
        f.reached = Some(true);
        f.set_outcome("Randevu verildi", &profile(), &statuses(), true);
        f.sync_date(false, today);
        assert_eq!(f.date, "26.11.2026", "a future date stays");
        assert_eq!(f.date_problem(today, true, false), None);
        let plan = f.plan("k", ALL, false, today);
        assert!(matches!(&plan[..], [Command::LogCall { call, .. }] if call.next_call == "2026-11-26"), "{plan:?}");
        // Today's date typed again after the overdue one was emptied is no change, and still goes with the call.
        let mut f = form("görüşülüyor", TODAY);
        f.reached = Some(true);
        f.set_outcome("Sonra ara", &profile(), &statuses(), true);
        f.sync_date(false, today);
        assert!(f.date.is_empty());
        assert_eq!(f.date_problem(today, true, false), Some(DateProblem::Missing), "Save waits for a date");
        f.date = "bugün".into();
        let plan = f.plan("k", ALL, false, today);
        assert!(matches!(&plan[..], [Command::LogCall { call, .. }] if call.next_call == TODAY), "{plan:?}");
        // An unreadable date never reaches the core for an outcome that needs one, touched or not.
        let mut f = form("yeni", "ertesi hafta");
        f.reached = Some(true);
        f.set_outcome("Sonra ara", &profile(), &statuses(), true);
        assert_eq!(f.date_problem(today, true, false), Some(DateProblem::Unreadable));
    }

    #[test]
    fn a_typo_in_the_date_shows_and_a_past_day_is_refused() {
        // L7
        let today = day(TODAY);
        for (typed, iso) in
            [("+3 gün", "2026-11-28"), ("+3g", "2026-11-28"), ("+ 3", "2026-11-28"), ("+1 hafta", "2026-12-02")]
        {
            assert_eq!(iso_date(typed, today).as_deref(), Some(iso), "{typed}");
        }
        for typo in ["5.12.202", "5.12.1999", "+3 ay", "+"] {
            assert_eq!(iso_date(typo, today), None, "{typo}");
        }
        // "25.11" on 25.11 is today; on the 26th it rolls into next year, and the field says so in full.
        assert_eq!(full_day(parse_date("25.11", day("2026-11-26")).unwrap(), UiLanguage::Tr), "25.11.2027 Perşembe");
        assert_eq!(full_day(day("2027-11-25"), UiLanguage::En), "2027-11-25 Thursday");
        // A typed day before today stops the save; a stored one the save does not touch does not.
        let mut f = form("yeni", "2026-11-20");
        f.status = "görüşülüyor".into();
        assert_eq!(f.date_problem(today, false, false), None, "the old date is not written");
        f.date = "5.11.2026".into();
        assert_eq!(f.date_problem(today, false, false), Some(DateProblem::Past));
        f.date = "bugün".into();
        assert_eq!(f.date_problem(today, false, false), None, "today is fine");
    }

    #[test]
    fn an_unreadable_stored_date_does_not_block_other_edits() {
        let today = day(TODAY);
        let mut f = form("yeni", "ertesi hafta");
        assert_eq!(f.date, "ertesi hafta");
        assert_eq!(f.date_problem(today, false, false), None, "untouched");
        f.next_step = "ara".into();
        let plan = f.plan("k", ALL, false, today);
        assert!(matches!(&plan[..], [Command::UpdateContact { patch, .. }] if patch.next_step_date.is_none()));
        f.date = "ertesi ay".into();
        assert_eq!(f.date_problem(today, false, false), Some(DateProblem::Unreadable), "a typed date must be a date");
        // An old stored date (a year the field would refuse) is no change either.
        let f = form("yeni", "1999-01-01");
        assert!(!f.date_changed(today) && f.date_problem(today, false, false).is_none());
    }

    #[test]
    fn a_stored_date_the_store_cannot_read_stays_unreadable_in_the_form() {
        // N1: on 25.11.2026 the cell says "20.11" (last week, no year) or "20.11.26" (a two-digit year). The store
        // cannot read either; the field could ("20.11" as next year's), but a plain "Ulaşamadım" sends neither, and
        // neither is refused as a past day.
        let today = day(TODAY);
        for cell in ["20.11", "20.11.26"] {
            let mut f = form("yeni", cell);
            assert_eq!(f.date, cell);
            assert!(f.date_kept() && !f.dirty(today), "{cell}");
            f.reached = Some(false);
            f.sync_date(false, today);
            assert_eq!(f.date, cell, "not emptied as an overdue promise: {cell}");
            assert_eq!(f.date_problem(today, false, false), None, "{cell}");
            let plan = f.plan("k", ALL, false, today);
            assert!(matches!(&plan[..], [Command::LogCall { call, .. }] if call.next_call.is_empty()), "{plan:?}");
            // An outcome that needs a date needs one the user types.
            f.reached = Some(true);
            f.set_outcome("Sonra ara", &profile(), &statuses(), true);
            assert_eq!(f.date_problem(today, true, false), Some(DateProblem::Unreadable), "{cell}");
        }
        // Typed in full, it is the user's date: sent, and checked like any typed one.
        let mut f = form("yeni", "20.11");
        f.date = "20.11.2027".into();
        assert!(f.date_changed(today) && !f.date_kept());
        f.reached = Some(false);
        let plan = f.plan("k", ALL, false, today);
        assert!(matches!(&plan[0], Command::LogCall { call, .. } if call.next_call == "2027-11-20"), "{plan:?}");
        f.date = "20.11.26".into();
        assert_eq!(f.date_problem(today, false, false), Some(DateProblem::Past));
    }

    #[test]
    fn a_newer_copy_keeps_what_the_user_changed() {
        let today = day(TODAY);
        let mut f = form("yeni", "2026-12-01");
        f.next_step = "kat planı".into();
        let c = ContactSummary {
            id: String::new(),
            name: "Ayşe Örnek".into(),
            phone: "+905550000001".into(),
            status: "randevu".into(),
            next_step: "eski".into(),
            next_step_date: "2026-12-03".into(),
        };
        f.refresh(&c, "2026-12-03", vec!["Bilgi".into()], UiLanguage::Tr, today);
        assert_eq!((f.status.as_str(), f.next_step.as_str(), f.date.as_str()), ("randevu", "kat planı", "03.12.2026"));
    }

    #[test]
    fn fix_form_sends_what_it_shows() {
        let today = day(TODAY);
        let rec = |direction, duration_sec, archive: &str| CallRecord {
            time: "2026-11-24 18:05".into(),
            number: "+905550000001".into(),
            name: "Ayşe Örnek".into(),
            direction,
            duration_sec,
            reached: Some(true),
            outcome: "Sonra ara".into(),
            note: "x".into(),
            next_call: String::new(),
            archive: archive.into(),
            channel: String::new(),
        };
        let mut f = FixForm::open(&rec(Direction::Outgoing, None, ""), UiLanguage::Tr);
        assert!(!f.changed(today));
        f.reached = Some(false);
        f.next_call = " 1.12.2026 ".into();
        assert!(f.changed(today));
        let fix = f.fix(today);
        assert_eq!((fix.reached, fix.next_call.as_deref(), fix.delete), (Some(false), Some("2026-12-01"), false));
        // A phone call's `reached` is never sent: the phone's call log knows it.
        let mut f = FixForm::open(&rec(Direction::Incoming, Some(96), "calls/x"), UiLanguage::Tr);
        f.reached = Some(false);
        assert_eq!(f.fix(today).reached, None);
        // An open correction with changes counts as unsaved input.
        let mut tab = ListUi { selected: Some("id:A1".into()), seen: Some(("id:A1".into(), 1)), ..ListUi::default() };
        tab.fixing = Some(f);
        assert!(tab.has_unsaved(today));
    }

    #[test]
    fn switching_contacts_asks_when_input_is_unsaved() {
        let today = day(TODAY);
        let mut tab = ListUi::default();
        let mut out = Vec::new();
        tab.request_select("id:A1".into(), today, &mut out);
        assert_eq!(tab.selected.as_deref(), Some("id:A1"));
        assert!(matches!(out.as_slice(), [Command::LoadDetail { key }] if key == "id:A1"));
        tab.seen = Some(("id:A1".into(), 1));
        tab.form.note = "plan sorulacak".into();
        out.clear();
        tab.request_select("id:A2".into(), today, &mut out);
        assert_eq!((tab.selected.as_deref(), tab.switch_to.as_deref()), (Some("id:A1"), Some("id:A2")));
        assert!(out.is_empty() && tab.form.note == "plan sorulacak", "nothing is lost while the user decides");
        tab.form.note.clear();
        tab.form.how = How::WhatsApp;
        assert!(!tab.has_unsaved(today), "the how switch alone is not input");
        tab.request_select("id:A2".into(), today, &mut out);
        assert_eq!((tab.selected.as_deref(), tab.switch_to.as_deref()), (Some("id:A2"), None));
    }

    #[test]
    fn row_labels_say_late_today_tomorrow_and_done() {
        let today = day(TODAY);
        let l = UiLanguage::Tr;
        let mut late = row("A", "+905550000001", "", "2026-11-22", "");
        late.followup.reason = Reason::Promised { date: day("2026-11-22"), overdue_days: 3, next_step: String::new() };
        late.followup.due_today = true;
        assert_eq!(when_label(&late, false, today, l), ("3 gün gecikti".to_string(), RED));
        late.followup.reason = Reason::Promised { date: day("2026-11-24"), overdue_days: 1, next_step: String::new() };
        assert_eq!(when_label(&late, false, today, UiLanguage::En).0, "1 day late");
        assert_eq!(when_label(&late, true, today, l).0, "✔ bugün");
        let mut later = row("B", "+905550000002", "", "", "");
        later.followup.next_date = Some(day("2026-11-26"));
        assert_eq!(when_label(&later, false, today, l).0, "Yarın");
        later.followup.next_date = Some(day("2026-12-12"));
        assert_eq!(when_label(&later, false, today, l).0, "12 Ara");
        later.followup.next_date = Some(day("2027-01-03"));
        assert_eq!(when_label(&later, false, today, UiLanguage::En).0, "3 Jan 2027");
    }

    #[test]
    fn times_read_like_speech() {
        let now = at("2026-11-25 14:30");
        let l = UiLanguage::Tr;
        assert_eq!(ago(at("2026-11-25 14:30"), true, now, l), "az önce");
        assert_eq!(ago(at("2026-11-25 14:05"), true, now, l), "25 dk önce");
        assert_eq!(ago(at("2026-11-25 11:00"), true, now, l), "3 saat önce");
        assert_eq!(ago(at("2026-11-24 18:40"), true, now, l), "dün 18:40");
        assert_eq!(ago(at("2026-11-22 09:00"), true, now, l), "3 gün önce");
        assert_eq!(ago(at("2026-11-25 00:00"), false, now, l), "bugün");
        assert_eq!(clock_day(at("2026-11-25 09:12"), now, l), "bugün 09:12");
        let mut f = Followup { reason: Reason::MissedCall { at: at("2026-11-25 11:00") }, ..Followup::default() };
        assert_eq!(reason_text(&f, now, l), "Aradı, dönülmedi · 3 saat önce");
        f.reason = Reason::Silent { days: 1, step: 2 };
        assert_eq!(reason_text(&f, now, UiLanguage::En), "No contact since yesterday · follow-up 2");
        let last = LastContact {
            at: at("2026-11-22 10:00"),
            timed: true,
            channel: Channel::Phone,
            dir: Dir::Out,
            two_way: true,
            attempt: false,
            summary: "fiyat sordu".into(),
        };
        assert_eq!(last_text(Some(&last), now, l).0, "Son temas: 3 gün önce · 📞 giden · ulaşıldı — fiyat sordu");
        assert_eq!(last_text(None, now, l), ("Hiç temas yok".to_string(), WARN));
    }

    #[test]
    fn the_preview_names_the_day_and_the_try() {
        let today = day(TODAY);
        let l = UiLanguage::Tr;
        let f = Followup {
            section: Section::NotDue,
            next_date: Some(day("2026-11-28")),
            reason: Reason::UnreachedUntil { attempt: 3, date: day("2026-11-28") },
            ..Followup::default()
        };
        assert_eq!(preview_text(&f, today, l), "Boş bırakırsan sıradaki: 28.11 Cumartesi, 3. deneme");
        let closed = Followup { section: Section::Closed, ..Followup::default() };
        assert_eq!(preview_text(&closed, today, l), "Kapalı durum: takip yok");
        assert!(gave_up(&Followup { attempts: 6, ..Followup::default() }));
        assert!(gave_up(&Followup { reason: Reason::CadenceDone { days: 40 }, ..Followup::default() }));
        assert!(!gave_up(&Followup::default()));
    }

    #[test]
    fn the_timeline_merges_newest_first_and_pairs_archives() {
        let call = |time: &str, archive: &str| CallRecord {
            time: time.into(),
            number: "+905550000001".into(),
            name: "Ayşe Örnek".into(),
            direction: Direction::Outgoing,
            duration_sec: Some(60),
            reached: Some(true),
            outcome: String::new(),
            note: String::new(),
            next_call: String::new(),
            archive: archive.into(),
            channel: String::new(),
        };
        let archive = |folder: &str, start: &str| ArchiveInfo {
            folder: folder.into(),
            start: start.into(),
            state: "done".into(),
            audio: None,
            transcript: None,
            live: None,
            summary: None,
        };
        let d = Detail {
            contact: row("Ayşe Örnek", "+905550000001", "", "", "").summary,
            fields: Default::default(),
            calls: vec![call("2026-11-24 18:05", "calls/b"), call("2026-11-20 10:00", "")],
            notes: vec![Note {
                time: "2026-11-22 12:00".into(),
                number: "+905550000001".into(),
                name: String::new(),
                note: "not".into(),
                source: String::new(),
            }],
            archives: vec![
                archive("veri\\calls\\b", "2026-11-24 18:05:09"),
                archive("veri\\calls\\a", "2026-11-20 10:00:30"),
            ],
            followup: Followup::default(),
            events: vec![ContactEvent {
                at: at("2026-11-25 09:00"),
                timed: true,
                channel: Channel::WhatsApp,
                dir: Dir::In,
                two_way: true,
                attempt: false,
                summary: "yazdı".into(),
                source: EventSource::History,
                next_call: None,
                courtesy: None,
            }],
        };
        let entries = timeline(&d);
        let kinds: Vec<&str> = entries
            .iter()
            .map(|(_, e)| match e {
                Entry::Call(_, Some(_)) => "call+archive",
                Entry::Call(_, None) => "call",
                Entry::Note(_) => "note",
                Entry::Event(_) => "event",
                Entry::Archive(_) => "archive",
            })
            .collect();
        // The second call has no archive path but the same minute as the second folder.
        assert_eq!(kinds, ["event", "call+archive", "note", "call+archive"]);
    }

    #[test]
    fn call_needs_a_connected_phone_and_says_why_not() {
        let cfg = Config::default();
        let mut st = AppState::new(cfg.clone());
        let l = UiLanguage::Tr;
        st.connection = Connection::Connected { serial: "x".into() };
        assert_eq!(Dial::of(&st, &cfg, l), Dial::Ready);
        st.connection = Connection::Failed { reason: crate::phone::PhoneError::NotFound, retry_in_sec: 20 };
        assert_eq!(Dial::of(&st, &cfg, l), Dial::Off(crate::phone::PhoneError::NotFound.text(l)));
        st.connection = Connection::Searching;
        assert!(matches!(Dial::of(&st, &cfg, l), Dial::Off(_)));
        let mut off = cfg.clone();
        off.phone.dial_mode = DialMode::Off;
        st.connection = Connection::Connected { serial: "x".into() };
        assert_eq!(Dial::of(&st, &off, l), Dial::Off(t(l, "list.dial_mode_off").to_string()));
        let mut phoneless = cfg;
        phoneless.phone.enabled = false;
        assert_eq!(Dial::of(&st, &phoneless, l), Dial::Manual);
    }

    #[test]
    fn pill_labels_name_their_column() {
        let cfg = Config::default();
        assert_eq!(column_label("interest", &cfg, UiLanguage::Tr), "İlgi");
        assert_eq!(column_label("proje_adi", &cfg, UiLanguage::Tr), "Proje adi");
        assert_eq!(column_label("ilçe", &cfg, UiLanguage::Tr), "İlçe");
        assert_eq!(column_label("ilçe", &cfg, UiLanguage::En), "Ilçe");
    }
}
