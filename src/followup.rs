//! Follow-up rules: who to contact today, why, and when someone comes up next.
//!
//! Pure: contact facts and a time-ordered event stream go in, a section, a reason and the next date come out. Nothing
//! here reads or writes files, so the list tab, the caller card and the CLI run the same rules, and tests pin "today".
//! Everything company-specific (statuses, day tables) comes from the profile in `config.toml` ([`FollowupRules`]).
//!
//! The rules (first match wins): closed → awaiting reply → promised date → new → unreached ladder → cadence after
//! contact → on hold → stale. `docs/leads-and-agents.md` describes them for users and agents.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime};
use serde::{Deserialize, Serialize};

use crate::config::{FollowupConfig, Profile, UiLanguage};
use crate::leads::fold;
use crate::store::{CallRecord, Direction};

/// How a contact happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    Phone,
    WhatsApp,
    InPerson,
    Other,
}

impl Channel {
    /// The value used in `calls.csv`, JSON and the CLI (`phone`, `whatsapp`, `in-person`, `other`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::WhatsApp => "whatsapp",
            Self::InPerson => "in-person",
            Self::Other => "other",
        }
    }

    /// The `calls.csv` `channel` value: empty is a phone call (rows written before the column existed).
    pub fn from_call_column(value: &str) -> Self {
        match fold(value.trim()).as_str() {
            "whatsapp" => Self::WhatsApp,
            "in-person" | "in person" | "yuz yuze" => Self::InPerson,
            _ => Self::Phone,
        }
    }

    /// A value given by a user or agent (`--channel`, an outcome effect): `None` for anything unknown. Phone is
    /// returned for an empty value.
    pub fn parse_user(value: &str) -> Option<Self> {
        match fold(value.trim()).as_str() {
            "" | "phone" | "tel" | "telefon" => Some(Self::Phone),
            "whatsapp" => Some(Self::WhatsApp),
            "in-person" | "in person" | "yuz yuze" => Some(Self::InPerson),
            _ => None,
        }
    }

    /// The text `calls.csv` stores: empty for phone, so old readers see what they always saw.
    pub fn call_column(self) -> &'static str {
        match self {
            Self::Phone | Self::Other => "",
            Self::WhatsApp => "whatsapp",
            Self::InPerson => "in-person",
        }
    }

    pub fn label(self, lang: UiLanguage) -> &'static str {
        let tr = lang == UiLanguage::Tr;
        match self {
            Self::Phone => pick(tr, "telefon", "phone"),
            Self::WhatsApp => "WhatsApp",
            Self::InPerson => pick(tr, "yüz yüze", "in person"),
            Self::Other => pick(tr, "mesaj", "message"),
        }
    }
}

/// Direction of a contact, from our side: `In` = they called or wrote, `Out` = we did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Dir {
    In,
    Out,
}

impl Dir {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
        }
    }
}

/// Where an event was read from. A Muhatap call wins over the same call in an external history file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    MuhatapCall,
    History,
}

/// One contact with a person, from `calls.csv` or the external history file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactEvent {
    /// Minute precision. History rows without a time use 12:00 and `timed = false`.
    pub at: NaiveDateTime,
    pub timed: bool,
    pub channel: Channel,
    pub dir: Dir,
    /// Two-way contact: a call that connected (either direction), an in-person meeting, or a message *from* them.
    pub two_way: bool,
    /// Our unanswered try: an outgoing call that did not connect, or a message we sent.
    pub attempt: bool,
    /// Short single-line text for the "last contact" line: outcome and/or note, or the history summary.
    pub summary: String,
    pub source: EventSource,
    /// The next-step date this contact set (`calls.csv` `next_call`). A promise is kept only by a contact after the
    /// one that made it, so "call back this afternoon" is not cancelled by the call that asked for it. `None` for
    /// history rows and records without a date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_call: Option<NaiveDate>,
    /// The text of a message from them that is only a courtesy (a thank-you, an emoji): after a message or call of
    /// ours it is their reply, but nothing waits for our answer. Set for history rows marked by
    /// `history.courtesy_values` or whose text passes [`is_courtesy_text`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub courtesy: Option<String>,
}

impl ContactEvent {
    /// The event a `calls.csv` record stands for; `None` when its time does not parse (a hand-edited row).
    ///
    /// Phone: a connected call is two-way; an outgoing one that did not connect is our attempt; a missed incoming
    /// call is neither ("they called us"). An unknown `reached` counts as connected when a duration was recorded.
    /// WhatsApp: a message we sent is an attempt until they answer (a record marked reached is two-way); an incoming
    /// one is two-way. In person: two-way.
    pub fn from_call(call: &CallRecord) -> Option<Self> {
        let at = NaiveDateTime::parse_from_str(call.time.trim(), "%Y-%m-%d %H:%M").ok()?;
        let channel = Channel::from_call_column(&call.channel);
        let dir = match call.direction {
            Direction::Incoming => Dir::In,
            Direction::Outgoing => Dir::Out,
        };
        let reached = call.reached.unwrap_or(call.duration_sec.is_some_and(|d| d > 0));
        let (two_way, attempt) = match (channel, dir) {
            (Channel::InPerson, _) => (true, false),
            (Channel::WhatsApp | Channel::Other, Dir::In) => (true, false),
            (Channel::WhatsApp | Channel::Other, Dir::Out) => (call.reached == Some(true), call.reached != Some(true)),
            (Channel::Phone, Dir::In) => (reached, false),
            (Channel::Phone, Dir::Out) => (reached, !reached),
        };
        Some(Self {
            at,
            timed: true,
            channel,
            dir,
            two_way,
            attempt,
            summary: summary_text(&call.outcome, &call.note),
            source: EventSource::MuhatapCall,
            next_call: NaiveDate::parse_from_str(call.next_call.trim(), "%Y-%m-%d").ok(),
            courtesy: None,
        })
    }

    fn answers_them(&self) -> bool {
        self.dir == Dir::Out || (self.two_way && matches!(self.channel, Channel::Phone | Channel::InPerson))
    }

    /// An incoming event that waits for our answer: a missed call or a message from them. A courtesy message after
    /// ours is excluded by the rules, which see the events before it.
    fn waits_for_us(&self) -> bool {
        self.dir == Dir::In
            && match self.channel {
                Channel::Phone => !self.two_way,
                Channel::WhatsApp | Channel::Other => true,
                Channel::InPerson => false,
            }
    }

    /// Something we did on or after `from` (a try or a talk) that keeps a promise made for that day.
    fn handles(&self, from: NaiveDate) -> bool {
        (self.dir == Dir::Out || self.two_way) && self.at.date() >= from
    }
}

/// Words of a thank-you, folded (see [`fold`]). A message made only of these (and emoji or punctuation) is a
/// courtesy; at least one must be a thanks word, so "çok" or "you" alone is not. "tamam" / "olur" are not here: they
/// may be a real answer.
const THANKS_WORDS: [&str; 14] = [
    "tesekkurler",
    "sag",
    "tesekkur",
    "tesekkurlerr",
    "tsk",
    "tskler",
    "tsklr",
    "sagol",
    "sagolun",
    "eyvallah",
    "eyv",
    "thanks",
    "thank",
    "thx",
];
const COURTESY_FILLERS: [&str; 6] = ["ederim", "ederiz", "cok", "olun", "ol", "you"];

/// True when a message is only a thank-you or only emoji (no letters or digits, no question mark), e.g. "🙏🏻",
/// "Teşekkürler", "Çok sağ olun 🙏", "eyvallah". "Tamam", "olur" and anything with other words are not.
pub fn is_courtesy_text(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.contains('?') {
        return false;
    }
    let folded = fold(text);
    let words: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        // Emoji only: something that is neither ASCII nor whitespace.
        return text.chars().any(|c| !c.is_ascii() && !c.is_whitespace());
    }
    words.iter().all(|w| THANKS_WORDS.contains(w) || COURTESY_FILLERS.contains(w))
        && words.iter().any(|w| THANKS_WORDS.contains(w))
}

/// `outcome — note`, whichever exist, on one line.
pub fn summary_text(outcome: &str, note: &str) -> String {
    let clean = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let (outcome, note) = (clean(outcome), clean(note));
    match (outcome.is_empty(), note.is_empty()) {
        (true, true) => String::new(),
        (false, true) => outcome,
        (true, false) => note,
        (false, false) => format!("{outcome} — {note}"),
    }
}

/// The profile's follow-up settings in the shape the engine reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowupRules {
    /// Profile statuses in the order of the work; the first is a new contact, later ones rank higher.
    pub statuses: Vec<String>,
    pub closed_statuses: Vec<String>,
    pub on_hold_statuses: Vec<String>,
    pub appointment_statuses: Vec<String>,
    pub reply_ignores: Vec<String>,
    pub attempt_days: Vec<u32>,
    pub on_hold_days: Vec<u32>,
    pub awaiting_reply_days: u32,
    pub stale_per_day: usize,
    pub after_contact: BTreeMap<String, Vec<u32>>,
}

impl From<&Profile> for FollowupRules {
    fn from(profile: &Profile) -> Self {
        let FollowupConfig { attempt_days, on_hold_days, awaiting_reply_days, stale_per_day, after_contact } =
            &profile.followup;
        Self {
            statuses: profile.statuses.clone(),
            closed_statuses: profile.closed_statuses.clone(),
            on_hold_statuses: profile.on_hold_statuses.clone(),
            appointment_statuses: profile.appointment_statuses.clone(),
            reply_ignores: profile.reply_ignores.clone(),
            attempt_days: attempt_days.clone(),
            on_hold_days: on_hold_days.clone(),
            awaiting_reply_days: *awaiting_reply_days,
            stale_per_day: *stale_per_day,
            after_contact: after_contact.clone(),
        }
    }
}

/// The status the rules read for ranking, cadences and outcome effects: an empty status cell is the first profile
/// status, so a blank row is ranked and moved on ("Talked" from the first status) like a new lead. Only the New rule
/// itself wants the first status written in the cell (see [`evaluate`]). Without a profile list it stays empty.
pub fn status_or_first<'a>(statuses: &'a [String], status: &'a str) -> &'a str {
    if status.trim().is_empty() { statuses.first().map_or(status, String::as_str) } else { status }
}

impl FollowupRules {
    fn cadence(&self, status: &str) -> Option<&[u32]> {
        let status = fold(status_or_first(&self.statuses, status).trim());
        self.after_contact
            .iter()
            .find(|(s, days)| fold(s.trim()) == status && !days.is_empty())
            .map(|(_, days)| days.as_slice())
    }

    /// Sort rank of a status: statuses later in the profile list come first (smaller), unknown ones last.
    fn rank(&self, status: &str) -> u8 {
        let status = fold(status_or_first(&self.statuses, status).trim());
        match self.statuses.iter().position(|s| fold(s.trim()) == status) {
            Some(i) => u8::MAX.saturating_sub(1).saturating_sub(u8::try_from(i).unwrap_or(u8::MAX)),
            None => u8::MAX,
        }
    }
}

/// What the engine knows about one contact.
pub struct ContactFacts<'a> {
    pub status: &'a str,
    /// The user's explicit next-step date, when the cell is readable.
    pub next_date: Option<NaiveDate>,
    pub next_step: &'a str,
    pub opted_out: bool,
    /// A contact without a number (or a WhatsApp ID) is never due today: it cannot be reached. Its section is still
    /// computed.
    pub has_number: bool,
    /// Oldest first. Equal timestamps keep their source order.
    pub events: &'a [ContactEvent],
}

/// Where a contact belongs in the work queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Section {
    /// They called or wrote and we have not answered.
    #[serde(rename = "awaiting")]
    AwaitingReply,
    /// The user's own date has come (or an appointment is tomorrow).
    #[serde(rename = "promised")]
    Promised,
    /// New, unreached or silent: the rules say call today (or soon, see `due_today`).
    #[serde(rename = "followup")]
    FollowUp,
    /// Old or given-up leads; a few a day come up through the quota.
    #[serde(rename = "stale")]
    Stale,
    /// Message reminders only.
    #[serde(rename = "onhold")]
    OnHold,
    /// A date in the future silences the cadence.
    #[serde(rename = "scheduled")]
    Scheduled,
    #[serde(rename = "not_due")]
    NotDue,
    #[serde(rename = "closed")]
    Closed,
}

impl Section {
    /// Sections in work order (the order of the "Bugün" headers, then the rest).
    pub const ALL: [Section; 8] = [
        Self::AwaitingReply,
        Self::Promised,
        Self::FollowUp,
        Self::Stale,
        Self::OnHold,
        Self::Scheduled,
        Self::NotDue,
        Self::Closed,
    ];

    /// The value used in JSON and by `muhatap list --section`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AwaitingReply => "awaiting",
            Self::Promised => "promised",
            Self::FollowUp => "followup",
            Self::Stale => "stale",
            Self::OnHold => "onhold",
            Self::Scheduled => "scheduled",
            Self::NotDue => "not_due",
            Self::Closed => "closed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value.trim())
    }
}

/// Why a contact is in its section. Data only: [`Reason::reason_text`] renders it for the CLI and the caller card;
/// the list tab may render it itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    Closed,
    OptedOut,
    /// They called and we missed it, with no call or message back since.
    MissedCall {
        at: NaiveDateTime,
    },
    /// They wrote and we have not answered.
    WroteUs {
        channel: Channel,
        at: NaiveDateTime,
    },
    /// The user's next-step date has come; `overdue_days` 0 = today.
    Promised {
        date: NaiveDate,
        overdue_days: i64,
        next_step: String,
    },
    /// An appointment is tomorrow: confirm it today.
    ConfirmAppointment {
        date: NaiveDate,
    },
    /// A date in the future; the cadence waits for it.
    Scheduled {
        date: NaiveDate,
    },
    /// First status and no contact yet.
    New,
    /// Try number `attempt` of the unreached ladder is due.
    Unreached {
        attempt: u32,
        last_try_at: NaiveDateTime,
    },
    /// Try number `attempt` comes up on `date`.
    UnreachedUntil {
        attempt: u32,
        date: NaiveDate,
    },
    /// Every step of the ladder was tried. `can_hold`: the profile has an on-hold status, so the text suggests it
    /// (a profile without one, like the general preset, gets no advice it cannot follow).
    GaveUpUnreached {
        attempts: u32,
        #[serde(default)]
        can_hold: bool,
    },
    /// `days` since the last two-way contact; follow-up number `step` of the status cadence is due.
    Silent {
        days: i64,
        step: usize,
    },
    /// The next cadence follow-up is on `date`.
    SilentUntil {
        date: NaiveDate,
    },
    /// Every cadence follow-up was made and nothing came back.
    CadenceDone {
        days: i64,
    },
    /// On hold: a message reminder is due, `days` since the last two-way contact.
    MessageDue {
        days: i64,
    },
    /// On hold: the next message reminder is on `date`.
    OnHoldUntil {
        date: NaiveDate,
    },
    /// An active lead that was never reached (an imported list, an old lead).
    NeverReached,
    NothingDue,
}

fn pick(tr: bool, t: &'static str, e: &'static str) -> &'static str {
    if tr { t } else { e }
}

fn day_text(d: NaiveDate, tr: bool) -> String {
    d.format(if tr { "%d.%m.%Y" } else { "%Y-%m-%d" }).to_string()
}

fn when_text(at: NaiveDateTime, tr: bool) -> String {
    at.format(if tr { "%d.%m.%Y %H:%M" } else { "%Y-%m-%d %H:%M" }).to_string()
}

impl Reason {
    /// One short line in the UI language, as the CLI and the caller card show it.
    pub fn reason_text(&self, lang: UiLanguage) -> String {
        let tr = lang == UiLanguage::Tr;
        match self {
            Self::Closed => pick(tr, "Kapandı; takip yok", "Closed; no follow-up").into(),
            Self::OptedOut => pick(tr, "Aranmak istemiyor", "Asked not to be contacted").into(),
            Self::MissedCall { at } => {
                if tr {
                    format!("Aradı, dönülmedi · {}", when_text(*at, tr))
                } else {
                    format!("Called us, not called back · {}", when_text(*at, tr))
                }
            }
            Self::WroteUs { channel, at } => {
                let label = channel.label(lang);
                if tr {
                    let from =
                        if *channel == Channel::WhatsApp { "WhatsApp'tan".to_string() } else { format!("{label} ile") };
                    format!("{from} yazdı, cevap verilmedi · {}", when_text(*at, tr))
                } else {
                    format!("Wrote via {label}, not answered · {}", when_text(*at, tr))
                }
            }
            Self::Promised { date, overdue_days, next_step } => {
                let what =
                    if next_step.trim().is_empty() { String::new() } else { format!(" · {}", next_step.trim()) };
                match (tr, *overdue_days > 0) {
                    (true, true) => format!("Söz verilen gün {overdue_days} gün geçti ({}){what}", day_text(*date, tr)),
                    (true, false) => format!("Bugün sözümüz var{what}"),
                    (false, true) => {
                        format!("Promised day was {overdue_days} days ago ({}){what}", day_text(*date, tr))
                    }
                    (false, false) => format!("Promised for today{what}"),
                }
            }
            Self::ConfirmAppointment { date } => {
                if tr {
                    format!("Yarın randevu var, teyit et ({})", day_text(*date, tr))
                } else {
                    format!("Appointment tomorrow; confirm it ({})", day_text(*date, tr))
                }
            }
            Self::Scheduled { date } => {
                if tr {
                    format!("Planlı gün: {}", day_text(*date, tr))
                } else {
                    format!("Planned for {}", day_text(*date, tr))
                }
            }
            Self::New => pick(tr, "Yeni aday; ilk arama bugün", "New lead; first call today").into(),
            Self::Unreached { attempt, last_try_at } => {
                if tr {
                    format!("Ulaşılamadı · {attempt}. deneme (son: {})", when_text(*last_try_at, tr))
                } else {
                    format!("Not reached · try {attempt} (last: {})", when_text(*last_try_at, tr))
                }
            }
            Self::UnreachedUntil { attempt, date } => {
                if tr {
                    format!("Ulaşılamadı · {attempt}. deneme {}", day_text(*date, tr))
                } else {
                    format!("Not reached · try {attempt} on {}", day_text(*date, tr))
                }
            }
            Self::GaveUpUnreached { attempts, can_hold } => match (tr, *can_hold) {
                (true, true) => format!("{attempts} denemede ulaşılamadı; beklemeye almayı düşün"),
                (true, false) => format!("{attempts} denemede ulaşılamadı"),
                (false, true) => format!("Not reached in {attempts} tries; consider putting on hold"),
                (false, false) => format!("Not reached in {attempts} tries"),
            },
            Self::Silent { days, step } => {
                if tr {
                    format!("{days} gündür ses yok · {step}. takip")
                } else {
                    format!("No contact for {days} days · follow-up {step}")
                }
            }
            Self::SilentUntil { date } => {
                if tr {
                    format!("Sonraki takip: {}", day_text(*date, tr))
                } else {
                    format!("Next follow-up: {}", day_text(*date, tr))
                }
            }
            Self::CadenceDone { days } => {
                if tr {
                    format!("Takipler bitti, {days} gündür ses yok")
                } else {
                    format!("Follow-ups done, no contact for {days} days")
                }
            }
            Self::MessageDue { days } => {
                if tr {
                    format!("Beklemede · mesaj zamanı ({days}. gün)")
                } else {
                    format!("On hold · time for a message (day {days})")
                }
            }
            Self::OnHoldUntil { date } => {
                if tr {
                    format!("Beklemede · sonraki mesaj {}", day_text(*date, tr))
                } else {
                    format!("On hold · next message {}", day_text(*date, tr))
                }
            }
            Self::NeverReached => pick(tr, "Hiç ulaşılamadı; eski aday", "Never reached; old lead").into(),
            Self::NothingDue => pick(tr, "Şimdilik takip yok", "Nothing due").into(),
        }
    }
}

/// The latest event of any kind, for the "last contact" line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastContact {
    pub at: NaiveDateTime,
    pub timed: bool,
    pub channel: Channel,
    pub dir: Dir,
    pub two_way: bool,
    pub attempt: bool,
    pub summary: String,
}

impl From<&ContactEvent> for LastContact {
    fn from(e: &ContactEvent) -> Self {
        Self {
            at: e.at,
            timed: e.timed,
            channel: e.channel,
            dir: e.dir,
            two_way: e.two_way,
            attempt: e.attempt,
            summary: e.summary.clone(),
        }
    }
}

impl LastContact {
    /// "3 gün önce · WhatsApp, gelen · fiyat sordu" / "3 days ago · WhatsApp, incoming · asked the price".
    pub fn text(&self, lang: UiLanguage, today: NaiveDate) -> String {
        let tr = lang == UiLanguage::Tr;
        let days = today.signed_duration_since(self.at.date()).num_days();
        let time = if self.timed { format!(" {}", self.at.format("%H:%M")) } else { String::new() };
        let ago = match days {
            0 => format!("{}{time}", pick(tr, "bugün", "today")),
            1 => pick(tr, "dün", "yesterday").to_string(),
            n if n > 1 => {
                if tr {
                    format!("{n} gün önce")
                } else {
                    format!("{n} days ago")
                }
            }
            _ => day_text(self.at.date(), tr),
        };
        let what = match (self.channel, self.dir) {
            (Channel::Phone, Dir::In) if self.two_way => pick(tr, "gelen arama", "incoming call").to_string(),
            (Channel::Phone, Dir::In) => pick(tr, "cevapsız arama", "missed call").to_string(),
            (Channel::Phone, Dir::Out) if self.two_way => pick(tr, "giden arama", "outgoing call").to_string(),
            (Channel::Phone, Dir::Out) => {
                pick(tr, "giden arama, ulaşılamadı", "outgoing call, not reached").to_string()
            }
            (Channel::InPerson, _) => Channel::InPerson.label(lang).to_string(),
            (channel, Dir::In) => format!("{}, {}", channel.label(lang), pick(tr, "gelen", "incoming")),
            (channel, Dir::Out) => format!("{}, {}", channel.label(lang), pick(tr, "giden", "outgoing")),
        };
        if self.summary.trim().is_empty() {
            format!("{ago} · {what}")
        } else {
            format!("{ago} · {what} · {}", self.summary.trim())
        }
    }

    /// The caller card's line: "Son temas: …" / "Last contact: …".
    pub fn line(&self, lang: UiLanguage, today: NaiveDate) -> String {
        format!("{}: {}", pick(lang == UiLanguage::Tr, "Son temas", "Last contact"), self.text(lang, today))
    }
}

/// The engine's verdict for one contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Followup {
    pub section: Section,
    /// To be contacted today: AwaitingReply, Promised and FollowUp when due; Stale only through the daily quota.
    pub due_today: bool,
    /// Picked by today's old-leads quota ([`apply_quota`]): due while still Stale, done once worked today.
    pub quota: bool,
    pub reason: Reason,
    /// When the contact comes up next by the rules (today when due; also set for NotDue, Scheduled and OnHold).
    pub next_date: Option<NaiveDate>,
    /// Consecutive tries since the last two-way contact.
    pub attempts: u32,
    /// The latest event of any kind.
    pub last_contact: Option<LastContact>,
    pub last_two_way: Option<NaiveDateTime>,
    /// The last two-way contact was only their courtesy reply (a thank-you, an emoji) to us: its text, shown before
    /// the cadence reason ("🙏 ile cevap verdi · 3 gündür ses yok").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replied_with: Option<String>,
    /// Sort key inside the section, smaller first; ties are broken by name (and key) by the caller.
    pub order: (u8, i64),
}

impl Default for Followup {
    fn default() -> Self {
        Self {
            section: Section::NotDue,
            due_today: false,
            quota: false,
            reason: Reason::NothingDue,
            next_date: None,
            attempts: 0,
            last_contact: None,
            last_two_way: None,
            replied_with: None,
            order: (0, i64::MAX),
        }
    }
}

impl Followup {
    pub fn reason_text(&self, lang: UiLanguage) -> String {
        self.with_reply(self.reason.reason_text(lang), lang)
    }

    /// `text` with "🙏 ile cevap verdi · " in front when the cadence counts from a courtesy reply.
    pub fn with_reply(&self, text: String, lang: UiLanguage) -> String {
        let cadence =
            matches!(self.reason, Reason::Silent { .. } | Reason::SilentUntil { .. } | Reason::CadenceDone { .. });
        let Some(reply) = self.replied_with.as_deref().filter(|_| cadence) else { return text };
        let mut short: String = reply.split_whitespace().collect::<Vec<_>>().join(" ");
        if short.chars().count() > 16 {
            short = short.chars().take(15).collect::<String>() + "…";
        }
        if lang == UiLanguage::Tr {
            format!("{short} ile cevap verdi · {text}")
        } else {
            format!("Replied with {short} · {text}")
        }
    }

    fn set(mut self, section: Section, due: bool, reason: Reason, next: Option<NaiveDate>, order: (u8, i64)) -> Self {
        self.section = section;
        self.due_today = due;
        self.reason = reason;
        self.next_date = next;
        self.order = order;
        self
    }
}

fn status_in(status: &str, values: &[String]) -> bool {
    let status = fold(status.trim());
    !status.is_empty() && values.iter().any(|s| fold(s.trim()) == status)
}

/// Newest first when sorted ascending; `None` last.
fn newest_first(at: Option<NaiveDateTime>) -> i64 {
    at.map_or(i64::MAX, |v| -v.and_utc().timestamp())
}

/// Oldest first when sorted ascending; `None` last.
fn day_order(date: Option<NaiveDate>) -> i64 {
    date.map_or(i64::MAX, |d| i64::from(d.num_days_from_ce()))
}

fn days(n: u32) -> Duration {
    Duration::days(i64::from(n))
}

/// Applies the rules to one contact. The daily stale quota needs the whole list: see [`apply_quota`].
pub fn evaluate(facts: &ContactFacts<'_>, rules: &FollowupRules, today: NaiveDate) -> Followup {
    let mut f = evaluate_rules(facts, rules, today);
    if !facts.has_number {
        f.due_today = false;
    }
    f
}

fn evaluate_rules(facts: &ContactFacts<'_>, rules: &FollowupRules, today: NaiveDate) -> Followup {
    let events = facts.events;
    let last_two_way_index = events.iter().rposition(|e| e.two_way);
    let last_two_way = last_two_way_index.map(|i| events[i].at);
    let since_talk = last_two_way_index.map_or(events, |i| &events[i + 1..]);
    let tries: Vec<&ContactEvent> = since_talk.iter().filter(|e| e.attempt).collect();
    let attempts = u32::try_from(tries.len()).unwrap_or(u32::MAX);
    // The ladder's steps are days: several tries on one day (a redial after a busy signal, a call and a message) take
    // one step. Events are oldest first, so the tries of a day are next to each other.
    let mut try_days: Vec<NaiveDate> = tries.iter().map(|e| e.at.date()).collect();
    try_days.dedup();
    // A courtesy message (a thank-you, an emoji) answers something of ours before it: their reply, but the turn
    // stays with them. One that opens the conversation still waits for us.
    let courtesy_reply = |i: usize| {
        let e = &events[i];
        e.dir == Dir::In && e.courtesy.is_some() && events[..i].iter().any(|p| p.dir == Dir::Out)
    };
    let replied_with = last_two_way_index.filter(|&i| courtesy_reply(i)).and_then(|i| events[i].courtesy.clone());
    let f = Followup {
        attempts,
        last_contact: events.last().map(LastContact::from),
        last_two_way,
        replied_with,
        ..Followup::default()
    };
    let status = status_or_first(&rules.statuses, facts.status);
    let rank = rules.rank(status);

    // 1 + 2. Closed, unless they wrote or called us again (and the status does not ignore that).
    let closed = status_in(status, &rules.closed_statuses);
    let replies_count = !facts.opted_out && !(closed && status_in(status, &rules.reply_ignores));
    if replies_count
        && let Some((i, them)) = events.iter().enumerate().rev().find(|(i, e)| e.waits_for_us() && !courtesy_reply(*i))
    {
        let age = today.signed_duration_since(them.at.date()).num_days();
        let answered = events.iter().enumerate().any(|(j, e)| j != i && e.at >= them.at && e.answers_them());
        if age <= i64::from(rules.awaiting_reply_days) && !answered {
            let reason = if them.channel == Channel::Phone {
                Reason::MissedCall { at: them.at }
            } else {
                Reason::WroteUs { channel: them.channel, at: them.at }
            };
            return f.set(Section::AwaitingReply, true, reason, Some(today), (0, newest_first(Some(them.at))));
        }
    }
    if facts.opted_out || closed {
        let reason = if facts.opted_out { Reason::OptedOut } else { Reason::Closed };
        return f.set(Section::Closed, false, reason, None, (0, i64::MAX));
    }

    // 3. The user's own date. A date that has come and was acted on (a try or a talk on or after it) is kept: the
    // cadence takes over from the events, so a logged call never leaves the contact overdue. Only contacts after the
    // one that set the date count: the call that promised a call back today does not keep that promise itself.
    if let Some(date) = facts.next_date {
        let order = (0, day_order(Some(date)));
        if date <= today {
            let made = events.iter().rposition(|e| e.next_call == Some(date)).map_or(0, |i| i + 1);
            if !events[made..].iter().any(|e| e.handles(date)) {
                let overdue_days = today.signed_duration_since(date).num_days();
                let reason = Reason::Promised { date, overdue_days, next_step: facts.next_step.trim().to_string() };
                return f.set(Section::Promised, true, reason, Some(date), order);
            }
        } else {
            let appointment = status_in(status, &rules.appointment_statuses);
            if appointment && date == today + Duration::days(1) && !events.iter().any(|e| e.handles(today)) {
                return f.set(Section::Promised, true, Reason::ConfirmAppointment { date }, Some(date), order);
            }
            return f.set(Section::Scheduled, false, Reason::Scheduled { date }, Some(date), order);
        }
    }

    // 4. New: the first status written in the cell, never reached and never tried. A blank cell (an imported list
    // without a status column) is ranked and moved on like the first status but is not new: thousands of imported
    // rows would all be due today; they come up through the old-leads quota instead (rule 8).
    let is_new = rules.statuses.first().is_some_and(|s| fold(s.trim()) == fold(facts.status.trim()));
    if is_new && last_two_way.is_none() && attempts == 0 {
        return f.set(Section::FollowUp, true, Reason::New, Some(today), (rank, newest_first(None)));
    }

    // 5. Unreached ladder. After a two-way contact a status with a cadence follows the cadence instead (its tries
    // count as follow-ups there), so a lead in talks is not called daily after one unanswered follow-up.
    let on_hold = status_in(status, &rules.on_hold_statuses);
    let cadence = rules.cadence(status);
    if attempts >= 1 && !on_hold && (last_two_way.is_none() || cadence.is_none()) {
        let order = (rank, newest_first(last_two_way));
        let Some(&step) = rules.attempt_days.get(try_days.len()) else {
            let can_hold = rules.on_hold_statuses.iter().any(|s| !s.trim().is_empty());
            return f.set(Section::Stale, false, Reason::GaveUpUnreached { attempts, can_hold }, None, order);
        };
        let first = tries[0].at.date();
        let last_try = tries[tries.len() - 1].at;
        let next = first + days(step);
        // A try made today never makes the contact due again today.
        let next = if last_try.date() == today { next.max(today + Duration::days(1)) } else { next };
        return if today >= next {
            let reason = Reason::Unreached { attempt: attempts + 1, last_try_at: last_try };
            f.set(Section::FollowUp, true, reason, Some(today), order)
        } else {
            f.set(
                Section::NotDue,
                false,
                Reason::UnreachedUntil { attempt: attempts + 1, date: next },
                Some(next),
                (0, day_order(Some(next))),
            )
        };
    }

    // 6. Cadence after the last two-way contact.
    if let (Some(last), Some(thresholds)) = (last_two_way, cadence)
        && !on_hold
    {
        let start = last.date();
        let silent = today.signed_duration_since(start).num_days();
        let order = (rank, newest_first(Some(last)));
        let out_since = |from: NaiveDate| events.iter().any(|e| e.dir == Dir::Out && e.at.date() >= from);
        let reached = thresholds.iter().enumerate().rfind(|(_, t)| i64::from(**t) <= silent);
        if let Some((index, &t)) = reached
            && !out_since(start + days(t))
        {
            return f.set(
                Section::FollowUp,
                true,
                Reason::Silent { days: silent, step: index + 1 },
                Some(today),
                order,
            );
        }
        let last_t = *thresholds.iter().max().expect("a cadence is never empty");
        if silent > i64::from(last_t) && out_since(start + days(last_t)) {
            return f.set(Section::Stale, false, Reason::CadenceDone { days: silent }, None, order);
        }
        if let Some(&t) = thresholds.iter().filter(|t| i64::from(**t) > silent).min() {
            let date = start + days(t);
            return f.set(Section::NotDue, false, Reason::SilentUntil { date }, Some(date), (0, day_order(Some(date))));
        }
    }

    // 7. On hold: message reminders only, counted from the last two-way contact (else the first event), at
    // `on_hold_days` and then every 90 days. A message sent after a reminder date covers that reminder.
    if on_hold {
        let Some(start) = last_two_way.or_else(|| events.first().map(|e| e.at)).map(|at| at.date()) else {
            return f.set(Section::OnHold, false, Reason::NothingDue, None, (0, i64::MAX));
        };
        let age = today.signed_duration_since(start).num_days();
        let mut schedule: Vec<u32> = rules.on_hold_days.iter().copied().filter(|d| *d > 0).collect();
        schedule.sort_unstable();
        schedule.dedup();
        let mut next = schedule.last().copied().unwrap_or(0).saturating_add(90);
        while i64::from(*schedule.last().unwrap_or(&0)) <= age && next < u32::MAX {
            schedule.push(next);
            next = next.saturating_add(90);
        }
        let reached = schedule.iter().copied().filter(|d| i64::from(*d) <= age).max();
        if let Some(d) = reached {
            let date = start + days(d);
            if !events.iter().any(|e| e.dir == Dir::Out && e.at.date() >= date) {
                return f.set(
                    Section::OnHold,
                    false,
                    Reason::MessageDue { days: age },
                    Some(date),
                    (0, day_order(Some(date))),
                );
            }
        }
        let upcoming = schedule.iter().copied().find(|d| i64::from(*d) > age).unwrap_or(next);
        let date = start + days(upcoming);
        return f.set(Section::OnHold, false, Reason::OnHoldUntil { date }, Some(date), (0, day_order(Some(date))));
    }

    // 8. An active lead never reached that is not new: an imported list or an old lead.
    if last_two_way.is_none() && !is_new {
        return f.set(Section::Stale, false, Reason::NeverReached, None, (rank, newest_first(None)));
    }
    f.set(Section::NotDue, false, Reason::NothingDue, None, (0, i64::MAX))
}

/// One contact's verdict with what [`apply_quota`] needs besides it.
#[derive(Debug, Clone)]
pub struct FollowupWithKey {
    /// The list key: what the day's picks store ([`DayQuota`]), and the last tie-break of the pick order.
    pub key: String,
    /// The status as written; ranked like the rules rank it.
    pub status: String,
    pub has_number: bool,
    /// We reached out to the contact today (an outgoing call, try or message).
    pub worked_today: bool,
    pub followup: Followup,
}

impl FollowupWithKey {
    /// Evaluates one contact ([`evaluate`]), before the quota.
    pub fn new(key: String, facts: &ContactFacts<'_>, rules: &FollowupRules, today: NaiveDate) -> Self {
        Self {
            key,
            status: facts.status.to_string(),
            has_number: facts.has_number,
            worked_today: facts.events.iter().any(|e| e.dir == Dir::Out && e.at.date() == today),
            followup: evaluate(facts, rules, today),
        }
    }
}

/// The old leads the daily quota picked on `date`, in pick order. The caller keeps it between evaluations (`Leads`
/// stores it as `quota.json` in the data folder, so the app and the CLI agree): the pick must not change during the
/// day, whatever today's work does to the picked leads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DayQuota {
    pub date: NaiveDate,
    pub keys: Vec<String>,
}

/// Brings up the day's old leads: up to `stale_per_day` Stale contacts with a number are due today (`quota = true`).
///
/// `stored` is what earlier evaluations picked; it is used when it is from `today`, else the day starts empty.
/// Stored keys keep their slot all day: a pick that was called, closed, opted out or given a date today is not
/// replaced, so after working through five no sixth appears. A pick still Stale and not reached out to today is due;
/// one worked today keeps `quota` but is done for today. New picks are added only while fewer than `stale_per_day`
/// keys are stored (the first evaluation of a day, a list that had fewer old leads, a raised setting); they prefer
/// statuses later in the profile list (a lead that visited or got an offer before an untouched one), then the most
/// recent two-way contact, then the key, and skip contacts already worked today. Only picks use up the quota: new
/// leads and old leads the user works on their own do not. A stored key that names no contact of `all` any more
/// (the id column was mapped later, a second row got the same number, the contact was removed) is dropped first,
/// so its slot goes to another old lead instead of staying empty all day. Returns the day's picks for the caller to
/// keep.
pub fn apply_quota(
    all: &mut [FollowupWithKey],
    rules: &FollowupRules,
    today: NaiveDate,
    stored: Option<&DayQuota>,
) -> DayQuota {
    let mut quota = todays_picks(all, today, stored);
    let room = rules.stale_per_day.saturating_sub(quota.keys.len());
    if room > 0 {
        let mut picks: Vec<&FollowupWithKey> = all
            .iter()
            .filter(|i| i.followup.section == Section::Stale && i.has_number && !i.worked_today)
            .filter(|i| !quota.keys.contains(&i.key))
            .collect();
        picks.sort_by_key(|i| (rules.rank(&i.status), Reverse(i.followup.last_two_way), i.key.as_str()));
        let new: Vec<String> = picks.into_iter().take(room).map(|i| i.key.clone()).collect();
        quota.keys.extend(new);
    }
    mark_picks(all, rules, &quota);
    quota
}

/// [`apply_quota`] without new picks: only the stored picks of `today` are applied. For an evaluation that read
/// incomplete data (a history file that could not be read leaves its events out): picks made from it would keep
/// their slots all day although the complete data no longer shows them as old leads, so the caller does not store
/// the result and the next complete evaluation makes the day's picks.
pub fn apply_stored_quota(
    all: &mut [FollowupWithKey],
    rules: &FollowupRules,
    today: NaiveDate,
    stored: Option<&DayQuota>,
) -> DayQuota {
    let quota = todays_picks(all, today, stored);
    mark_picks(all, rules, &quota);
    quota
}

/// The stored picks when they are from `today` (else none), without keys that name no contact of `all`.
fn todays_picks(all: &[FollowupWithKey], today: NaiveDate, stored: Option<&DayQuota>) -> DayQuota {
    let mut quota = match stored {
        Some(q) if q.date == today => q.clone(),
        _ => DayQuota { date: today, keys: Vec::new() },
    };
    quota.keys.retain(|k| all.iter().any(|i| &i.key == k));
    quota
}

/// Marks the picks: still Stale and not worked today is due; worked today keeps `quota` but is done for today.
fn mark_picks(all: &mut [FollowupWithKey], rules: &FollowupRules, quota: &DayQuota) {
    // A lowered setting takes effect at once: only the first `stale_per_day` picks count.
    let active = &quota.keys[..quota.keys.len().min(rules.stale_per_day)];
    for item in all.iter_mut().filter(|i| active.contains(&i.key)) {
        let stale = item.followup.section == Section::Stale;
        item.followup.quota = stale || item.worked_today;
        if stale && item.has_number && !item.worked_today {
            item.followup.due_today = true;
        }
    }
}

/// Sorts by time and drops external-history phone events that duplicate a Muhatap call: same direction within two
/// minutes, or, for a history row without a time, the same direction, date and outcome (connected or not). The
/// Muhatap record is kept (it has the outcome, note and archive).
pub fn dedup_events(events: &mut Vec<ContactEvent>) {
    let calls: Vec<(NaiveDateTime, Dir, bool)> = events
        .iter()
        .filter(|e| e.source == EventSource::MuhatapCall && e.channel == Channel::Phone)
        .map(|e| (e.at, e.dir, e.two_way))
        .collect();
    events.retain(|event| {
        let same = |(at, dir, two_way): &(NaiveDateTime, Dir, bool)| {
            *dir == event.dir
                && ((event.at - *at).num_seconds().abs() <= 120
                    || (!event.timed && event.at.date() == at.date() && *two_way == event.two_way))
        };
        event.source != EventSource::History || event.channel != Channel::Phone || !calls.iter().any(same)
    });
    events.sort_by_key(|e| e.at);
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: (i32, u32, u32) = (2026, 11, 20);

    fn day(d: i64) -> NaiveDate {
        NaiveDate::from_ymd_opt(TODAY.0, TODAY.1, TODAY.2).unwrap() + Duration::days(d)
    }

    /// An event `d` days from TODAY at 10:00.
    fn ev(d: i64, dir: Dir, channel: Channel, two_way: bool, attempt: bool) -> ContactEvent {
        ContactEvent {
            at: day(d).and_hms_opt(10, 0, 0).unwrap(),
            timed: true,
            channel,
            dir,
            two_way,
            attempt,
            summary: String::new(),
            source: EventSource::MuhatapCall,
            next_call: None,
            courtesy: None,
        }
    }

    fn talked(d: i64) -> ContactEvent {
        ev(d, Dir::Out, Channel::Phone, true, false)
    }

    fn tried(d: i64) -> ContactEvent {
        ev(d, Dir::Out, Channel::Phone, false, true)
    }

    fn rules() -> FollowupRules {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        FollowupRules {
            statuses: s(&["new", "in talks", "appointment", "quote sent", "on hold", "won", "lost", "not a lead"]),
            closed_statuses: s(&["won", "lost", "not a lead"]),
            on_hold_statuses: s(&["on hold"]),
            appointment_statuses: s(&["appointment"]),
            reply_ignores: s(&["not a lead"]),
            attempt_days: vec![0, 1, 3, 5, 8, 14],
            on_hold_days: vec![30, 60, 90],
            awaiting_reply_days: 30,
            stale_per_day: 2,
            after_contact: BTreeMap::from([
                ("in talks".into(), vec![7, 21, 45]),
                ("quote sent".into(), vec![3, 7, 14]),
            ]),
        }
    }

    fn eval_on(status: &str, date: Option<NaiveDate>, events: &[ContactEvent], today: NaiveDate) -> Followup {
        let facts = ContactFacts { status, next_date: date, next_step: "", opted_out: false, has_number: true, events };
        evaluate(&facts, &rules(), today)
    }

    fn eval(status: &str, date: Option<NaiveDate>, events: &[ContactEvent]) -> Followup {
        eval_on(status, date, events, day(0))
    }

    #[test]
    fn no_events_new_and_imported() {
        let f = eval("new", None, &[]);
        assert_eq!((f.section, f.due_today, f.reason.clone()), (Section::FollowUp, true, Reason::New));
        assert_eq!((f.attempts, f.last_contact.clone(), f.last_two_way), (0, None, None));
        // An imported lead in a later status, never reached: stale, not due by itself.
        let f = eval("quote sent", None, &[]);
        assert_eq!((f.section, f.due_today, f.reason), (Section::Stale, false, Reason::NeverReached));
        // A contact without a number is never due, whatever its section.
        let facts = ContactFacts {
            status: "new",
            next_date: None,
            next_step: "",
            opted_out: false,
            has_number: false,
            events: &[],
        };
        let f = evaluate(&facts, &rules(), day(0));
        assert_eq!((f.section, f.due_today), (Section::FollowUp, false));
    }

    #[test]
    fn closed_unless_they_wrote_again() {
        assert_eq!(eval("won", None, &[]).reason, Reason::Closed);
        let wrote = [talked(-40), ev(-1, Dir::In, Channel::WhatsApp, true, false)];
        let f = eval("won", None, &wrote);
        assert_eq!(f.section, Section::AwaitingReply);
        assert!(matches!(f.reason, Reason::WroteUs { channel: Channel::WhatsApp, .. }));
        // A status in reply_ignores, or an opt-out, stays closed.
        assert_eq!(eval("not a lead", None, &wrote).section, Section::Closed);
        let facts = ContactFacts {
            status: "won",
            next_date: None,
            next_step: "",
            opted_out: true,
            has_number: true,
            events: &wrote,
        };
        let f = evaluate(&facts, &rules(), day(0));
        assert_eq!((f.section, f.reason), (Section::Closed, Reason::OptedOut));
        // A reply ignored only when closed: an active status in reply_ignores would still see it (none here).
        assert_eq!(eval("in talks", None, &wrote).section, Section::AwaitingReply);
    }

    #[test]
    fn courtesy_text_is_only_thanks_or_emoji() {
        for yes in
            ["🙏🏻", " 👍🏻👍🏻 ", "Teşekkürler", "TEŞEKKÜR EDERİM.", "Çok sağ olun 🙏", "Sağolun", "eyvallah", "Thank you!"]
        {
            assert!(is_courtesy_text(yes), "{yes}");
        }
        for no in [
            "",
            "Tamam",
            "Tamamdır 👍🏻",
            "olur",
            "çok",
            "Teşekkürler, yarın gelirim",
            "🙏?",
            "...",
            "2",
            "Tamamdır teşekkürler hocam",
        ] {
            assert!(!is_courtesy_text(no), "{no}");
        }
    }

    #[test]
    fn awaiting_reply_until_we_answer() {
        let missed = ev(-1, Dir::In, Channel::Phone, false, false);
        let f = eval("in talks", None, std::slice::from_ref(&missed));
        assert!(f.due_today && matches!(f.reason, Reason::MissedCall { .. }));
        // Any outgoing event after it answers it, even an unanswered try.
        assert_ne!(eval("in talks", None, &[missed.clone(), tried(0)]).section, Section::AwaitingReply);
        // They called again and we talked: answered.
        let answered = ev(0, Dir::In, Channel::Phone, true, false);
        assert_ne!(eval("in talks", None, &[missed.clone(), answered]).section, Section::AwaitingReply);
        // An answered incoming call is not awaiting at all.
        assert_ne!(
            eval("in talks", None, &[ev(-1, Dir::In, Channel::Phone, true, false)]).section,
            Section::AwaitingReply
        );
        // Older than awaiting_reply_days: no longer listed as awaiting.
        let old = [ev(-31, Dir::In, Channel::WhatsApp, true, false)];
        assert_ne!(eval("in talks", None, &old).section, Section::AwaitingReply);
        assert_eq!(
            eval("in talks", None, &[ev(-30, Dir::In, Channel::WhatsApp, true, false)]).section,
            Section::AwaitingReply
        );
        // A courtesy reply (only thanks or an emoji) does not hand the turn back to us: the cadence after the talk
        // applies, and an earlier real message still waits.
        let thanks =
            ContactEvent { courtesy: Some("🙏🏻".into()), ..ev(-3, Dir::In, Channel::WhatsApp, true, false) };
        let f = eval("in talks", None, &[ev(-4, Dir::Out, Channel::WhatsApp, false, true), thanks.clone()]);
        assert_eq!((f.section, f.last_two_way), (Section::NotDue, Some(thanks.at)));
        assert_eq!(f.next_date, Some(day(4)), "the cadence counts from the thank-you");
        assert_eq!(
            f.reason_text(UiLanguage::Tr),
            format!("🙏🏻 ile cevap verdi · Sonraki takip: {}", day_text(day(4), true))
        );
        let f = eval(
            "in talks",
            None,
            &[
                ev(-8, Dir::Out, Channel::WhatsApp, false, true),
                ContactEvent { at: day(-7).and_hms_opt(10, 0, 0).unwrap(), ..thanks.clone() },
            ],
        );
        assert_eq!(f.reason_text(UiLanguage::Tr), "🙏🏻 ile cevap verdi · 7 gündür ses yok · 1. takip");
        // A courtesy message that opens the conversation still waits for us.
        assert_eq!(eval("in talks", None, std::slice::from_ref(&thanks)).section, Section::AwaitingReply);
        let asked = ev(-5, Dir::In, Channel::WhatsApp, true, false);
        let f = eval("in talks", None, &[ev(-6, Dir::Out, Channel::WhatsApp, false, true), asked.clone(), thanks]);
        assert_eq!(
            (f.section, f.reason),
            (Section::AwaitingReply, Reason::WroteUs { channel: Channel::WhatsApp, at: asked.at })
        );
        // Newest first inside the section.
        let newer = eval("in talks", None, &[ev(0, Dir::In, Channel::WhatsApp, true, false)]);
        let older = eval("in talks", None, &[ev(-2, Dir::In, Channel::WhatsApp, true, false)]);
        assert!(newer.order < older.order);
    }

    #[test]
    fn promised_date_appointment_and_scheduled() {
        let f = eval("in talks", Some(day(-3)), &[]);
        assert_eq!(f.section, Section::Promised);
        assert!(matches!(f.reason, Reason::Promised { overdue_days: 3, .. }));
        assert_eq!(eval("in talks", Some(day(0)), &[]).section, Section::Promised);
        // Oldest date first.
        assert!(eval("x", Some(day(-3)), &[]).order < eval("x", Some(day(0)), &[]).order);
        // An appointment is confirmed the day before; other statuses wait for the day.
        let f = eval("appointment", Some(day(1)), &[]);
        assert_eq!(
            (f.section, f.due_today, f.reason),
            (Section::Promised, true, Reason::ConfirmAppointment { date: day(1) })
        );
        assert_eq!(eval("appointment", Some(day(1)), &[tried(0)]).section, Section::Scheduled, "confirmed today");
        assert_eq!(eval("in talks", Some(day(1)), &[]).section, Section::Scheduled);
        // A future date silences the ladder and the cadence.
        let f = eval("in talks", Some(day(5)), &[talked(-30), tried(-20)]);
        assert_eq!((f.section, f.due_today, f.next_date), (Section::Scheduled, false, Some(day(5))));
    }

    #[test]
    fn a_kept_promise_falls_through_to_the_rules() {
        // Promised for three days ago, and we talked on the day: the cadence counts from that talk.
        let f = eval("in talks", Some(day(-3)), &[talked(-3)]);
        assert_eq!((f.section, f.reason.clone()), (Section::NotDue, Reason::SilentUntil { date: day(4) }));
        // Promised for today and tried today: the ladder says tomorrow, not "promised" all day.
        let f = eval("new", Some(day(0)), &[tried(0)]);
        assert_eq!((f.section, f.due_today, f.next_date), (Section::NotDue, false, Some(day(1))));
    }

    #[test]
    fn ladder_boundaries() {
        // One try nine days ago: the second step (day 1) is long due.
        let f = eval("new", None, &[tried(-9)]);
        assert_eq!((f.section, f.attempts), (Section::FollowUp, 1));
        assert!(matches!(f.reason, Reason::Unreached { attempt: 2, .. }));
        // Steps 0-1-3-5-8-14 from the first try: after tries on days 0, 1, 3 the fourth is due on day 5.
        let tries = [tried(-5), tried(-4), tried(-2)];
        let f = eval_on("new", None, &tries, day(-1));
        assert_eq!((f.section, f.next_date), (Section::NotDue, Some(day(0))));
        assert!(matches!(f.reason, Reason::UnreachedUntil { attempt: 4, .. }));
        assert_eq!(eval("new", None, &tries).section, Section::FollowUp);
        // Five tries: the sixth is still due; six tries: given up (stale).
        let five = [tried(-14), tried(-13), tried(-11), tried(-9), tried(-6)];
        assert_eq!(eval("new", None, &five).section, Section::FollowUp);
        let mut six = five.to_vec();
        six.push(tried(-1));
        let f = eval("new", None, &six);
        assert_eq!(
            (f.section, f.due_today, f.reason),
            (Section::Stale, false, Reason::GaveUpUnreached { attempts: 6, can_hold: true })
        );
        // A missed incoming call is not a try of ours.
        assert_eq!(eval("new", None, &[ev(-40, Dir::In, Channel::Phone, false, false)]).attempts, 0);
    }

    #[test]
    fn a_try_today_is_not_due_again_today() {
        // The first step is day 0: a try today waits for tomorrow even though step 1 is "first + 1".
        let f = eval("new", None, &[tried(-3), tried(0)]);
        assert_eq!((f.section, f.due_today, f.next_date), (Section::NotDue, false, Some(day(1))));
        let f = eval("new", None, &[tried(0)]);
        assert!(!f.due_today);
    }

    #[test]
    fn cadence_after_contact() {
        // Talked 7 days ago: follow-up 1 is due.
        let f = eval("in talks", None, &[talked(-7)]);
        assert_eq!((f.section, f.reason.clone()), (Section::FollowUp, Reason::Silent { days: 7, step: 1 }));
        assert_eq!(f.last_two_way, Some(day(-7).and_hms_opt(10, 0, 0).unwrap()));
        // Talked 5 days ago: waits for day 7.
        let f = eval("in talks", None, &[talked(-5)]);
        assert_eq!((f.section, f.next_date), (Section::NotDue, Some(day(2))));
        // An unanswered follow-up on day 7 covers step 1: the next is day 21, not tomorrow.
        let f = eval("in talks", None, &[talked(-10), tried(-3)]);
        assert_eq!((f.section, f.attempts, f.next_date), (Section::NotDue, 1, Some(day(11))));
        // Day 21 reached with no message since day 7: step 2 due.
        let f = eval("in talks", None, &[talked(-21), tried(-14)]);
        assert_eq!(f.reason, Reason::Silent { days: 21, step: 2 });
        // Past the last step and followed up after it: stale.
        let f = eval("in talks", None, &[talked(-50), tried(-43), tried(-29), tried(-4)]);
        assert_eq!((f.section, f.reason), (Section::Stale, Reason::CadenceDone { days: 50 }));
        // Past the last step without the last follow-up: still due.
        assert_eq!(eval("in talks", None, &[talked(-50)]).reason, Reason::Silent { days: 50, step: 3 });
        // A status without a cadence: nothing due after a talk; tries then follow the ladder.
        assert_eq!(eval("appointment", None, &[talked(-50)]).reason, Reason::NothingDue);
        assert_eq!(eval("appointment", None, &[talked(-50), tried(-5)]).section, Section::FollowUp);
    }

    #[test]
    fn follow_up_order_prefers_later_statuses_then_recent_contact() {
        let quote = eval("quote sent", None, &[talked(-3)]);
        let talks = eval("in talks", None, &[talked(-7)]);
        let talks_older = eval("in talks", None, &[talked(-21)]);
        assert!(quote.order < talks.order, "{quote:?} {talks:?}");
        assert!(talks.order < talks_older.order);
    }

    #[test]
    fn on_hold_reminders() {
        let events = [talked(-10)];
        let f = eval("on hold", None, &events);
        assert_eq!((f.section, f.due_today, f.reason), (Section::OnHold, false, Reason::OnHoldUntil { date: day(20) }));
        let f = eval("on hold", None, &[talked(-30)]);
        assert_eq!((f.reason, f.next_date), (Reason::MessageDue { days: 30 }, Some(day(0))));
        // The message sent on day 30 covers it; the next is day 60, then 90, then every 90 days.
        let f = eval("on hold", None, &[talked(-40), ev(-10, Dir::Out, Channel::WhatsApp, false, true)]);
        assert_eq!(f.reason, Reason::OnHoldUntil { date: day(20) });
        assert_eq!(eval("on hold", None, &[talked(-180)]).reason, Reason::MessageDue { days: 180 });
        let f = eval("on hold", None, &[talked(-100), ev(-5, Dir::Out, Channel::WhatsApp, false, true)]);
        assert_eq!(f.reason, Reason::OnHoldUntil { date: day(80) });
        // Unanswered tries do not start the ladder for an on-hold lead.
        assert_eq!(eval("on hold", None, &[tried(-2)]).section, Section::OnHold);
    }

    #[test]
    fn last_contact_is_the_latest_event() {
        let mut wa = ev(-3, Dir::In, Channel::WhatsApp, true, false);
        wa.summary = "asked the price".into();
        let f = eval("in talks", None, &[talked(-10), wa]);
        let last = f.last_contact.unwrap();
        assert_eq!((last.channel, last.dir), (Channel::WhatsApp, Dir::In));
        assert_eq!(last.text(UiLanguage::Tr, day(0)), "3 gün önce · WhatsApp, gelen · asked the price");
        assert_eq!(last.text(UiLanguage::En, day(0)), "3 days ago · WhatsApp, incoming · asked the price");
        let today = LastContact::from(&tried(0));
        assert_eq!(today.text(UiLanguage::Tr, day(0)), "bugün 10:00 · giden arama, ulaşılamadı");
    }

    /// A lead as the quota sees it on TODAY.
    fn lead(key: &str, status: &str, next_date: Option<NaiveDate>, events: &[ContactEvent]) -> FollowupWithKey {
        let facts = ContactFacts { status, next_date, next_step: "", opted_out: false, has_number: true, events };
        FollowupWithKey::new(key.into(), &facts, &rules(), day(0))
    }

    fn item(key: &str, status: &str, events: Vec<ContactEvent>) -> FollowupWithKey {
        lead(key, status, None, &events)
    }

    /// The keys marked `quota`, in list order.
    fn picked(items: &[FollowupWithKey]) -> Vec<&str> {
        items.iter().filter(|i| i.followup.quota).map(|i| i.key.as_str()).collect()
    }

    /// The keys due today, in list order.
    fn due(items: &[FollowupWithKey]) -> Vec<&str> {
        items.iter().filter(|i| i.followup.due_today).map(|i| i.key.as_str()).collect()
    }

    fn day_quota(date: NaiveDate, keys: &[&str]) -> DayQuota {
        DayQuota { date, keys: keys.iter().map(|k| k.to_string()).collect() }
    }

    #[test]
    fn quota_order_is_status_then_recent_contact_then_key() {
        let leads = || {
            vec![
                item("c", "in talks", vec![]),
                item("b", "quote sent", vec![]),
                item("a", "quote sent", vec![]),
                item("d", "in talks", vec![talked(-60), tried(-50), tried(-40), tried(-10)]),
            ]
        };
        let mut items = leads();
        assert!(items.iter().all(|i| i.followup.section == Section::Stale));
        let quota = apply_quota(&mut items, &rules(), day(0), None);
        assert_eq!(quota, day_quota(day(0), &["a", "b"]), "stored in pick order");
        assert_eq!((picked(&items), due(&items)), (vec!["b", "a"], vec!["b", "a"]));
        // With room for three, the in-talks lead with a past talk comes before the one never reached; a setting raised
        // during the day adds to the day's picks.
        let mut more = rules();
        more.stale_per_day = 3;
        let mut items = leads();
        assert_eq!(apply_quota(&mut items, &more, day(0), Some(&quota)), day_quota(day(0), &["a", "b", "d"]));
        assert_eq!(picked(&items), ["b", "a", "d"]);
        // A setting lowered during the day takes effect at once.
        let mut fewer = rules();
        fewer.stale_per_day = 1;
        let mut items = leads();
        apply_quota(&mut items, &fewer, day(0), Some(&day_quota(day(0), &["a", "b", "d"])));
        assert_eq!(due(&items), ["a"]);
    }

    #[test]
    fn only_the_quota_s_own_picks_use_it_up() {
        // "w" is an old lead messaged today from the stale list, "n" a new lead tried today, "n1" and "n2" new leads
        // that answered their first call today ("not interested", a date next week). None of them is picked or takes
        // one of the two slots.
        let mut dated = talked(0);
        dated.next_call = Some(day(7));
        let mut items = vec![
            item("w", "quote sent", vec![ev(0, Dir::Out, Channel::WhatsApp, false, true)]),
            item("a", "quote sent", vec![]),
            lead("n1", "lost", None, &[talked(0)]),
            item("b", "quote sent", vec![]),
            item("n", "new", vec![tried(0)]),
            lead("n2", "in talks", Some(day(7)), &[dated]),
        ];
        apply_quota(&mut items, &rules(), day(0), None);
        assert_eq!(due(&items), ["a", "b"]);
        // Without a number a stale lead is not picked.
        let mut items = vec![item("a", "quote sent", vec![]), item("b", "quote sent", vec![])];
        items[0].has_number = false;
        apply_quota(&mut items, &rules(), day(0), None);
        assert_eq!(picked(&items), ["b"]);
    }

    #[test]
    fn a_pick_closed_or_dated_today_is_not_replaced() {
        // "quote sent" leads, talked 40 days ago, one unanswered follow-up 10 days ago: the cadence is done.
        let old = [talked(-40), tried(-10)];
        let morning = || {
            vec![
                lead("q1", "quote sent", None, &old),
                lead("q2", "quote sent", None, &old),
                lead("q3", "quote sent", None, &old),
            ]
        };
        let mut items = morning();
        assert!(items.iter().all(|i| i.followup.reason == Reason::CadenceDone { days: 40 }), "{items:?}");
        let quota = apply_quota(&mut items, &rules(), day(0), None);
        assert_eq!(due(&items), ["q1", "q2"]);
        // Both are called today: q1 is not interested (lost), q2 makes an appointment next week. Neither is stale any
        // more, and q3 does not come up in their place.
        let mut lost = old.to_vec();
        lost.push(talked(0));
        let mut dated = lost.clone();
        dated[2].next_call = Some(day(7));
        let mut items = vec![
            lead("q1", "lost", None, &lost),
            lead("q2", "appointment", Some(day(7)), &dated),
            lead("q3", "quote sent", None, &old),
        ];
        assert_eq!(apply_quota(&mut items, &rules(), day(0), Some(&quota)), quota, "the day's picks do not change");
        assert_eq!(due(&items), Vec::<&str>::new());
        assert_eq!(picked(&items), ["q1", "q2"], "worked today, still the quota's");
        // A pick closed in the list without a call keeps its slot as well; one that wrote us is due as a reply.
        let mut wrote = old.to_vec();
        wrote.push(ev(0, Dir::In, Channel::WhatsApp, true, false));
        let mut items = vec![
            lead("q1", "lost", None, &old),
            lead("q2", "quote sent", None, &wrote),
            lead("q3", "quote sent", None, &old),
        ];
        apply_quota(&mut items, &rules(), day(0), Some(&quota));
        assert_eq!((items[1].followup.section, due(&items)), (Section::AwaitingReply, vec!["q2"]));
        // A new day picks again: yesterday's picks are replaced, and q1 is closed now.
        let yesterday = day_quota(day(-1), &["q1", "q2"]);
        let mut items = morning();
        items[0] = lead("q1", "lost", None, &old);
        assert_eq!(apply_quota(&mut items, &rules(), day(0), Some(&yesterday)), day_quota(day(0), &["q2", "q3"]));
        assert_eq!(due(&items), ["q2", "q3"]);
    }

    #[test]
    fn five_picks_worked_today_bring_no_sixth() {
        let mut five = rules();
        five.stale_per_day = 5;
        let keys = ["k1", "k2", "k3", "k4", "k5", "k6"];
        let mut items: Vec<_> = keys.iter().map(|k| item(k, "quote sent", vec![])).collect();
        let quota = apply_quota(&mut items, &five, day(0), None);
        assert_eq!(due(&items), keys[..5]);
        // All five are tried today and nobody answers: they wait for the next ladder step, and k6 waits for tomorrow.
        let mut items: Vec<_> = keys[..5].iter().map(|k| item(k, "quote sent", vec![tried(0)])).collect();
        items.push(item("k6", "quote sent", vec![]));
        assert_eq!(apply_quota(&mut items, &five, day(0), Some(&quota)), quota);
        assert_eq!((due(&items), picked(&items)), (vec![], keys[..5].to_vec()));
    }

    #[test]
    fn stored_picks_that_name_no_contact_free_their_slots() {
        // The morning's picks were stored under `tel:` keys; then the id column was mapped, so every key changed.
        let leads = || vec![item("id:a", "quote sent", vec![]), item("id:b", "quote sent", vec![])];
        let morning = day_quota(day(0), &["tel:+905550000001", "tel:+905550000002"]);
        let mut items = leads();
        assert_eq!(apply_quota(&mut items, &rules(), day(0), Some(&morning)), day_quota(day(0), &["id:a", "id:b"]));
        assert_eq!(due(&items), ["id:a", "id:b"]);
        // One stored pick still in the list keeps its slot; the other slot goes to the next old lead.
        let mut items = leads();
        items.push(item("id:c", "quote sent", vec![]));
        let mixed = day_quota(day(0), &["gone", "id:c"]);
        assert_eq!(apply_quota(&mut items, &rules(), day(0), Some(&mixed)), day_quota(day(0), &["id:c", "id:a"]));
        assert_eq!(due(&items), ["id:a", "id:c"]);
    }

    #[test]
    fn stored_quota_applies_the_day_s_picks_and_adds_none() {
        let mut items = vec![item("a", "quote sent", vec![]), item("b", "quote sent", vec![])];
        assert_eq!(apply_stored_quota(&mut items, &rules(), day(0), None), day_quota(day(0), &[]));
        assert_eq!(picked(&items), Vec::<&str>::new());
        // Yesterday's picks are not today's.
        let yesterday = day_quota(day(-1), &["a"]);
        assert_eq!(apply_stored_quota(&mut items, &rules(), day(0), Some(&yesterday)), day_quota(day(0), &[]));
        assert_eq!(due(&items), Vec::<&str>::new());
        let stored = day_quota(day(0), &["b"]);
        assert_eq!(apply_stored_quota(&mut items, &rules(), day(0), Some(&stored)), stored);
        assert_eq!((picked(&items), due(&items)), (vec!["b"], vec!["b"]));
    }

    #[test]
    fn history_phone_duplicate_loses_to_the_muhatap_call() {
        let mut history = talked(-1);
        history.source = EventSource::History;
        history.at += Duration::minutes(2);
        let mut other_dir = history.clone();
        other_dir.dir = Dir::In;
        let mut far = history.clone();
        far.at += Duration::minutes(1);
        let mut message = history.clone();
        message.channel = Channel::WhatsApp;
        let mut events = vec![history, other_dir, far, message, talked(-1)];
        dedup_events(&mut events);
        assert_eq!(events.len(), 4, "{events:?}");
        assert_eq!(events[0].source, EventSource::MuhatapCall);
        assert!(events.windows(2).all(|w| w[0].at <= w[1].at));
    }

    #[test]
    fn calls_csv_records_map_to_events() {
        let rec = |direction: Direction, reached: Option<bool>, duration: Option<u32>, channel: &str| CallRecord {
            time: "2026-11-19 10:00".into(),
            number: "+905550000001".into(),
            name: String::new(),
            direction,
            duration_sec: duration,
            reached,
            outcome: " Açmadı ".into(),
            note: "line1\nline2".into(),
            next_call: String::new(),
            archive: String::new(),
            channel: channel.into(),
        };
        let flags = |r: &CallRecord| {
            let e = ContactEvent::from_call(r).unwrap();
            (e.channel, e.dir, e.two_way, e.attempt)
        };
        use Direction::{Incoming, Outgoing};
        assert_eq!(flags(&rec(Incoming, Some(true), None, "")), (Channel::Phone, Dir::In, true, false));
        assert_eq!(flags(&rec(Incoming, Some(false), None, "")), (Channel::Phone, Dir::In, false, false));
        assert_eq!(flags(&rec(Outgoing, Some(true), None, "")), (Channel::Phone, Dir::Out, true, false));
        assert_eq!(flags(&rec(Outgoing, Some(false), None, "")), (Channel::Phone, Dir::Out, false, true));
        assert_eq!(flags(&rec(Outgoing, None, Some(30), "")), (Channel::Phone, Dir::Out, true, false));
        assert_eq!(flags(&rec(Outgoing, None, None, "")), (Channel::Phone, Dir::Out, false, true));
        assert_eq!(flags(&rec(Outgoing, Some(false), None, "whatsapp")), (Channel::WhatsApp, Dir::Out, false, true));
        assert_eq!(flags(&rec(Outgoing, Some(true), None, "whatsapp")), (Channel::WhatsApp, Dir::Out, true, false));
        assert_eq!(flags(&rec(Outgoing, None, None, "in-person")), (Channel::InPerson, Dir::Out, true, false));
        assert_eq!(ContactEvent::from_call(&rec(Outgoing, None, None, "")).unwrap().summary, "Açmadı — line1 line2");
        let mut bad = rec(Outgoing, None, None, "");
        bad.time = "yesterday".into();
        assert!(ContactEvent::from_call(&bad).is_none());
    }

    #[test]
    fn reasons_have_both_languages() {
        let at = day(0).and_hms_opt(9, 5, 0).unwrap();
        let reasons = [
            Reason::Closed,
            Reason::OptedOut,
            Reason::MissedCall { at },
            Reason::WroteUs { channel: Channel::WhatsApp, at },
            Reason::Promised { date: day(-2), overdue_days: 2, next_step: "send the plan".into() },
            Reason::ConfirmAppointment { date: day(1) },
            Reason::Scheduled { date: day(3) },
            Reason::New,
            Reason::Unreached { attempt: 3, last_try_at: at },
            Reason::UnreachedUntil { attempt: 3, date: day(2) },
            Reason::GaveUpUnreached { attempts: 6, can_hold: true },
            Reason::GaveUpUnreached { attempts: 6, can_hold: false },
            Reason::Silent { days: 21, step: 2 },
            Reason::SilentUntil { date: day(4) },
            Reason::CadenceDone { days: 50 },
            Reason::MessageDue { days: 30 },
            Reason::OnHoldUntil { date: day(9) },
            Reason::NeverReached,
            Reason::NothingDue,
        ];
        for r in &reasons {
            let (tr, en) = (r.reason_text(UiLanguage::Tr), r.reason_text(UiLanguage::En));
            assert!(!tr.is_empty() && !en.is_empty() && tr != en, "{r:?}");
        }
        assert_eq!(
            Reason::WroteUs { channel: Channel::WhatsApp, at }.reason_text(UiLanguage::Tr),
            "WhatsApp'tan yazdı, cevap verilmedi · 20.11.2026 09:05"
        );
        // The tagged JSON form is stable for agents.
        let json = serde_json::to_value(Reason::Silent { days: 21, step: 2 }).unwrap();
        assert_eq!(json, serde_json::json!({"kind": "silent", "days": 21, "step": 2}));
        assert_eq!(serde_json::to_value(Section::AwaitingReply).unwrap(), "awaiting");
        assert!(Section::ALL.iter().all(|s| Section::parse(s.as_str()) == Some(*s)));
    }

    #[test]
    fn an_empty_status_is_the_first_status() {
        // A blank status is ranked and laddered like "new", but an untouched blank row (an imported list) waits
        // in the old-leads quota instead of making every row due today.
        let f = eval("", None, &[]);
        assert_eq!((f.section, f.due_today, f.reason), (Section::Stale, false, Reason::NeverReached));
        let r = rules();
        assert_eq!(r.rank(" "), r.rank("new"));
        assert_eq!(eval("", None, &[tried(-1)]), eval("new", None, &[tried(-1)]));
        // The first status's cadence applies to a blank one.
        let mut r = rules();
        r.after_contact.insert("new".into(), vec![7]);
        let talk = [talked(-7)];
        let facts = ContactFacts {
            status: "",
            next_date: None,
            next_step: "",
            opted_out: false,
            has_number: true,
            events: &talk,
        };
        assert_eq!(evaluate(&facts, &r, day(0)).reason, Reason::Silent { days: 7, step: 1 });
        // Without a profile status list a blank status stays unknown: never reached, stale.
        r.statuses.clear();
        let facts = ContactFacts { events: &[], ..facts };
        assert_eq!(evaluate(&facts, &r, day(0)).reason, Reason::NeverReached);
    }

    #[test]
    fn tries_on_one_day_take_one_ladder_step() {
        // A redial a few minutes after a busy signal and a message after the call: the day-1 step is still next.
        let mut redial = tried(-1);
        redial.at += Duration::minutes(3);
        let message = ev(-1, Dir::Out, Channel::WhatsApp, false, true);
        let f = eval("new", None, &[tried(-1), message, redial]);
        assert_eq!((f.section, f.due_today, f.attempts), (Section::FollowUp, true, 3));
        assert!(matches!(f.reason, Reason::Unreached { attempt: 4, .. }), "{f:?}");
        // Two dials on each of three days: six tries, but three steps; the ladder goes on.
        let twice = |d: i64| {
            let mut again = tried(d);
            again.at += Duration::minutes(5);
            [tried(d), again]
        };
        let events: Vec<ContactEvent> = [-8, -7, -5].into_iter().flat_map(twice).collect();
        let f = eval("new", None, &events);
        assert_eq!((f.section, f.attempts), (Section::FollowUp, 6), "{f:?}");
    }

    #[test]
    fn an_untimed_history_copy_of_a_call_counts_once() {
        let mut copy = tried(-1);
        copy.source = EventSource::History;
        copy.timed = false;
        copy.at = day(-1).and_hms_opt(12, 0, 0).unwrap();
        // A talk on the same day, or a try on another day, is another call.
        let mut talk = copy.clone();
        (talk.two_way, talk.attempt) = (true, false);
        let mut other_day = copy.clone();
        other_day.at -= Duration::days(1);
        let mut events = vec![copy, talk.clone(), other_day.clone(), tried(-1)];
        dedup_events(&mut events);
        assert_eq!(events, [other_day, tried(-1), talk]);
    }

    #[test]
    fn a_promise_is_kept_only_by_a_contact_after_it() {
        // Talked at 10:00 and promised to call back this afternoon: still promised.
        let mut promise = talked(0);
        promise.next_call = Some(day(0));
        let f = eval("in talks", Some(day(0)), std::slice::from_ref(&promise));
        assert_eq!((f.section, f.due_today), (Section::Promised, true));
        // The afternoon call keeps it.
        let mut later = tried(0);
        later.at += Duration::hours(5);
        assert_ne!(eval("in talks", Some(day(0)), &[promise, later]).section, Section::Promised);
        // A promise made days before is kept by a contact on the day.
        let mut made = talked(-5);
        made.next_call = Some(day(-1));
        assert_ne!(eval("in talks", Some(day(-1)), &[made.clone(), tried(-1)]).section, Section::Promised);
        assert_eq!(eval("in talks", Some(day(-1)), &[made]).section, Section::Promised);
        // calls.csv records carry the date they set.
        let call = CallRecord {
            time: "2026-11-20 10:00".into(),
            number: "+905550000001".into(),
            name: String::new(),
            direction: Direction::Outgoing,
            duration_sec: None,
            reached: Some(true),
            outcome: String::new(),
            note: String::new(),
            next_call: "2026-11-20".into(),
            archive: String::new(),
            channel: String::new(),
        };
        assert_eq!(ContactEvent::from_call(&call).unwrap().next_call, Some(day(0)));
    }

    #[test]
    fn giving_up_suggests_on_hold_only_when_the_profile_has_it() {
        let six = [tried(-14), tried(-13), tried(-11), tried(-9), tried(-6), tried(-1)];
        let mut r = rules();
        r.on_hold_statuses.clear();
        let facts = ContactFacts {
            status: "new",
            next_date: None,
            next_step: "",
            opted_out: false,
            has_number: true,
            events: &six,
        };
        let f = evaluate(&facts, &r, day(0));
        assert_eq!(f.reason, Reason::GaveUpUnreached { attempts: 6, can_hold: false });
        assert_eq!(f.reason_text(UiLanguage::Tr), "6 denemede ulaşılamadı");
        assert_eq!(f.reason_text(UiLanguage::En), "Not reached in 6 tries");
        let held = Reason::GaveUpUnreached { attempts: 6, can_hold: true };
        assert_eq!(held.reason_text(UiLanguage::Tr), "6 denemede ulaşılamadı; beklemeye almayı düşün");
    }
}
