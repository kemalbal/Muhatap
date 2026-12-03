//! User configuration (`config.toml`). Every field has a default so a missing or partial file still loads.
//!
//! OWNER: store agent. Keep the public field names stable — `ui` and `core` read them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UiLanguage {
    #[default]
    Tr,
    En,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ui_language: UiLanguage,
    /// Folder holding contacts.csv, calls.csv, personal.csv and transcripts/. `None` → `Paths::default_data_dir`.
    pub data_dir: Option<PathBuf>,
    /// Country calling code used to normalise national numbers ("90" for Türkiye).
    pub default_country_code: String,
    pub contacts: ContactColumns,
    /// Optional read-only activity exported by another program.
    pub history: HistoryConfig,
    pub profile: Profile,
    pub transcription: TranscriptionConfig,
    pub phone: PhoneConfig,
    pub summary: SummaryConfig,
    /// Start Muhatap when the user logs in (Windows: HKCU Run key).
    pub autostart: bool,
    /// The first start's questions were answered to the end; until then every start asks them. Written only by the
    /// setup's last step: the core writes `config.toml` on its own too (the remembered phone address), so the file
    /// existing says nothing. A file without the key comes from a version before it: it counts as done when it holds
    /// what the setup writes (the language, the profile, phone or transcription settings).
    pub setup_done: bool,
    /// `[update]`: checking the GitHub releases. The token is not here (see `update::token`).
    pub update: crate::update::UpdateSettings,
}

/// Which column of the user's contacts CSV holds which field. Column names are matched case-insensitively.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ContactColumns {
    pub file: String,
    pub phone: String,
    /// Extra columns searched for phone numbers (e.g. "other_contact"); any number-looking text in them matches.
    pub other_phones: Vec<String>,
    pub name: String,
    pub status: String,
    pub next_step: String,
    pub notes: String,
    /// Further columns shown on the card, in order (e.g. "project", "interest").
    pub shown: Vec<String>,
    /// Column that receives the interest chosen when a number is added from the card.
    pub interest: String,
    /// Column that receives "added from Muhatap (incoming/outgoing call)".
    pub source: String,
    /// Optional id column. When mapped, rows are addressed by id and `add` assigns the next free id. Empty = not mapped.
    #[serde(default)]
    pub id: String,
    /// Date column for the next step (ISO date). Empty = not mapped. A fresh install maps `next_step_date`, so the
    /// list has dates and a Bugün list out of the box; a config written before that keeps its own value (a missing
    /// key stays unmapped, so an older contacts file without the column is never written to).
    #[serde(default)]
    pub next_step_date: String,
    /// Optional permission/consent column. `profile.opt_out_value` (as the cell or its first word) means opted out.
    #[serde(default)]
    pub permission: String,
    /// Optional reason written when an outcome closes a contact.
    #[serde(default)]
    pub close_reason: String,
    /// Status written into the status column when a contact is added. Empty = the profile's first status (see
    /// [`ContactColumns::for_profile`]), so a new lead is "new" and comes up the same day.
    #[serde(default)]
    pub new_status: String,
    /// Suffix of the lock file next to the contacts file (`contacts.csv` + suffix). Set it to the suffix another
    /// tool uses on the same file so both share one lock.
    #[serde(default = "default_lock_suffix")]
    pub lock_suffix: String,
}

fn default_lock_suffix() -> String {
    ".lock".into()
}

/// The words of the user's line of work: buttons, outcomes and statuses. Keys missing from the file are taken from
/// the preset named by `name` (see [`Profile::preset`]), so `name = "real-estate"` alone gives the whole preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    /// Preset id (`general`, `real-estate`) or the user's own name for the set.
    pub name: String,
    /// Buttons offered when an unknown number is added to the contacts.
    pub interests: Vec<String>,
    /// Outcomes the user can pick after a call that connected ("talked" itself is detected automatically).
    pub outcomes_reached: Vec<String>,
    /// Outcomes after a call that did not connect ("no answer" itself is detected automatically).
    pub outcomes_not_reached: Vec<String>,
    /// Statuses of a contact, in the order of the work (first: a new contact). Offered in the list and accepted by
    /// `muhatap set --status`; statuses already in the file stay valid. Empty: any text.
    pub statuses: Vec<String>,
    /// Statuses of finished leads (won, lost, not a lead): never followed up, unless they call or write again.
    pub closed_statuses: Vec<String>,
    /// Statuses that are not called; only message reminders come up (`followup.on_hold_days`).
    pub on_hold_statuses: Vec<String>,
    /// Statuses whose next-step date is an appointment: it comes up one day early, to confirm it.
    pub appointment_statuses: Vec<String>,
    /// Closed statuses for which even an incoming message or missed call is not shown as "awaiting reply".
    pub reply_ignores: Vec<String>,
    /// A `contacts.permission` cell that is this value, or starts with it as a whole word ("ret - 12.11"), means "do
    /// not contact" (case and Turkish letters ignored; "not asked" is not "no"). An outcome with `opt_out` writes it.
    pub opt_out_value: String,
    /// Day tables of the follow-up rules (`src/followup.rs`).
    pub followup: FollowupConfig,
    /// What saving an outcome does to the contact, keyed by the outcome label (case and Turkish letters ignored).
    /// Entries given in the file are merged over the preset's, so one changed outcome does not drop the others.
    pub effects: BTreeMap<String, OutcomeEffect>,
    /// Rewrite "3-1" as "3+1" in transcripts (room counts in real-estate talk).
    pub plus_room_counts: bool,
}

/// Day tables of the follow-up rules. Every key is optional; a missing key comes from the preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FollowupConfig {
    /// Unreached ladder: try n+1 is due this many days after the first unanswered try; after the last step the lead
    /// is stale (given up).
    pub attempt_days: Vec<u32>,
    /// On hold: message reminders this many days after the last two-way contact, then every 90 days.
    pub on_hold_days: Vec<u32>,
    /// An unanswered missed call or message from them is listed for this many days.
    pub awaiting_reply_days: u32,
    /// Stale leads brought up per day (the daily quota).
    pub stale_per_day: usize,
    /// Status -> days after the last two-way contact at which a follow-up is due (for example `[7, 21, 45]`).
    pub after_contact: BTreeMap<String, Vec<u32>>,
}

impl Default for FollowupConfig {
    fn default() -> Self {
        Self {
            attempt_days: vec![0, 1, 3, 5, 8, 14],
            on_hold_days: vec![30, 60, 90],
            awaiting_reply_days: 30,
            stale_per_day: 5,
            after_contact: BTreeMap::new(),
        }
    }
}

/// What saving an outcome does. Every field is optional; the default changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutcomeEffect {
    /// New status; empty keeps the current one. A status that is not in `statuses` is ignored (with a log line).
    pub status: String,
    /// Change the status only when it is one of these (empty: from any status).
    pub only_from: Vec<String>,
    /// The form requires a next date for this outcome (`muhatap log` refuses it without `--next-date`).
    pub needs_date: bool,
    /// How the contact happened when it is logged by hand: "" (phone), "whatsapp" or "in-person".
    pub channel: String,
    /// Written to `contacts.close_reason` when that column is mapped.
    pub close_reason: String,
    /// Writes `opt_out_value` to `contacts.permission` when that column is mapped.
    pub opt_out: bool,
}

/// The optional read-only history file another program keeps (`[history]`). Column names are matched case- and
/// Turkish-letter-insensitively; `time`, `result` and `summary` are optional.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// CSV path, absolute or relative to the data folder. Empty: no history file.
    pub file: String,
    /// Column with the contact id (matching `contacts.id`) or a phone number.
    pub contact: String,
    /// Date column: ISO, `D.M.YYYY` or `D/M/YYYY` (a time may follow in the same cell).
    pub date: String,
    /// Time column, `HH:MM[:SS]`. Rows without a time are placed at 12:00.
    pub time: String,
    /// Channel in free text: "whatsapp", "ofis"/"office"/"yüz yüze", "tel"/"phone"/"arama"; anything else is other.
    pub channel: String,
    pub direction: String,
    pub result: String,
    pub summary: String,
    /// Direction values meaning "they contacted us".
    pub in_values: Vec<String>,
    /// Direction values meaning "we contacted them".
    pub out_values: Vec<String>,
    /// Result values of a phone row that did not connect.
    pub unreached_values: Vec<String>,
    /// Texts that mark an incoming message as only a courtesy (a thank-you, an emoji). A row whose result contains
    /// one of them still counts as their reply but does not wait for ours. Empty: every incoming message waits.
    pub courtesy_values: Vec<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            file: String::new(),
            contact: String::new(),
            date: "date".into(),
            time: "time".into(),
            channel: "channel".into(),
            direction: "direction".into(),
            result: "result".into(),
            summary: "summary".into(),
            in_values: strings(&["in", "incoming", "gelen"]),
            out_values: strings(&["out", "outgoing", "giden"]),
            unreached_values: strings(&["missed", "no answer", "unanswered", "cevapsız", "açılmadı"]),
            courtesy_values: Vec::new(),
        }
    }
}

/// The built-in profiles: `(id, Turkish name, English name)`. The first one is the default.
pub const PRESETS: [(&str, &str, &str); 2] = [("general", "Genel", "General"), ("real-estate", "Emlak", "Real estate")];

/// Keys of the `[profile]` table, for completing a partial table from its preset.
const PROFILE_KEYS: [&str; 13] = [
    "name",
    "interests",
    "outcomes_reached",
    "outcomes_not_reached",
    "statuses",
    "closed_statuses",
    "on_hold_statuses",
    "appointment_statuses",
    "reply_ignores",
    "opt_out_value",
    "followup",
    "effects",
    "plus_room_counts",
];

impl Profile {
    /// A built-in profile in the given language. `None` for an id that is not in [`PRESETS`].
    pub fn preset(id: &str, lang: UiLanguage) -> Option<Profile> {
        let tr = lang == UiLanguage::Tr;
        let pick = |t: &[&str], e: &[&str]| strings(if tr { t } else { e });
        let effect = |status: &str,
                      only_from: &[&str],
                      needs_date: bool,
                      channel: &str,
                      close_reason: &str,
                      opt_out: bool|
         -> OutcomeEffect {
            OutcomeEffect {
                status: status.into(),
                only_from: strings(only_from),
                needs_date,
                channel: channel.into(),
                close_reason: close_reason.into(),
                opt_out,
            }
        };
        let p = match id {
            "general" => {
                let (statuses, outcomes_reached, outcomes_not_reached, opt_out_value, after_contact, effects) = if tr {
                    let statuses =
                        strings(&["yeni", "görüşülüyor", "randevu", "teklif verildi", "kazanıldı", "kaybedildi"]);
                    let effects = BTreeMap::from([
                        ("Görüştük".into(), effect("görüşülüyor", &["yeni"], false, "", "", false)),
                        ("Sonra ara".into(), effect("", &[], true, "", "", false)),
                        ("Randevu verildi".into(), effect("randevu", &[], true, "", "", false)),
                        ("İlgilenmiyor".into(), effect("kaybedildi", &[], false, "", "ilgilenmiyor", false)),
                        ("Aramayın dedi".into(), effect("kaybedildi", &[], false, "", "", true)),
                        ("Yanlış numara".into(), effect("kaybedildi", &[], false, "", "", false)),
                        ("Mesaj attım".into(), effect("", &[], false, "whatsapp", "", false)),
                    ]);
                    (
                        statuses,
                        strings(&[
                            "Görüştük",
                            "Sonra ara",
                            "Randevu verildi",
                            "İlgilenmiyor",
                            "Aramayın dedi",
                            "Yanlış numara",
                        ]),
                        strings(&["Açmadı", "Meşgul / reddetti", "Mesaj attım"]),
                        "ret".to_string(),
                        BTreeMap::from([
                            ("görüşülüyor".into(), vec![7, 21, 45]),
                            ("teklif verildi".into(), vec![3, 7, 14, 21, 28]),
                        ]),
                        effects,
                    )
                } else {
                    let statuses = strings(&["new", "in talks", "appointment", "quote sent", "won", "lost"]);
                    let effects = BTreeMap::from([
                        ("Talked".into(), effect("in talks", &["new"], false, "", "", false)),
                        ("Call back later".into(), effect("", &[], true, "", "", false)),
                        ("Appointment set".into(), effect("appointment", &[], true, "", "", false)),
                        ("Not interested".into(), effect("lost", &[], false, "", "not interested", false)),
                        ("Asked not to be contacted".into(), effect("lost", &[], false, "", "", true)),
                        ("Wrong number".into(), effect("lost", &[], false, "", "", false)),
                        ("Sent a message".into(), effect("", &[], false, "whatsapp", "", false)),
                    ]);
                    (
                        statuses,
                        strings(&[
                            "Talked",
                            "Call back later",
                            "Appointment set",
                            "Not interested",
                            "Asked not to be contacted",
                            "Wrong number",
                        ]),
                        strings(&["No answer", "Busy / declined", "Sent a message"]),
                        "no".to_string(),
                        BTreeMap::from([
                            ("in talks".into(), vec![7, 21, 45]),
                            ("quote sent".into(), vec![3, 7, 14, 21, 28]),
                        ]),
                        effects,
                    )
                };
                Profile {
                    name: id.into(),
                    interests: pick(
                        &["Bilgi", "Teklif", "Randevu", "Destek"],
                        &["Information", "Quote", "Appointment", "Support"],
                    ),
                    outcomes_reached,
                    outcomes_not_reached,
                    statuses,
                    closed_statuses: pick(&["kazanıldı", "kaybedildi"], &["won", "lost"]),
                    on_hold_statuses: Vec::new(),
                    appointment_statuses: pick(&["randevu"], &["appointment"]),
                    reply_ignores: Vec::new(),
                    opt_out_value,
                    followup: FollowupConfig { after_contact, ..Default::default() },
                    effects,
                    plus_room_counts: false,
                }
            }
            "real-estate" => {
                let (statuses, outcomes_reached, outcomes_not_reached, opt_out_value, after_contact, effects) = if tr {
                    let effects = BTreeMap::from([
                        ("Görüştük".into(), effect("görüşülüyor", &["yeni"], false, "", "", false)),
                        ("Ofise gelecek".into(), effect("randevu", &[], true, "", "", false)),
                        ("Sonra ara".into(), effect("", &[], true, "", "", false)),
                        ("İlgilenmiyor".into(), effect("kapalı", &[], false, "", "ilgilenmiyor", false)),
                        ("Aramayın dedi".into(), effect("kapalı", &[], false, "", "", true)),
                        ("Yanlış numara / aday değil".into(), effect("aday değil", &[], false, "", "", false)),
                        ("Mesaj attım".into(), effect("", &[], false, "whatsapp", "", false)),
                    ]);
                    (
                        strings(&[
                            "yeni",
                            "görüşülüyor",
                            "randevu",
                            "ofise geldi",
                            "teklif verildi",
                            "beklemede",
                            "satış",
                            "kapalı",
                            "aday değil",
                        ]),
                        strings(&[
                            "Görüştük",
                            "Ofise gelecek",
                            "Sonra ara",
                            "İlgilenmiyor",
                            "Aramayın dedi",
                            "Yanlış numara / aday değil",
                        ]),
                        strings(&["Açmadı", "Meşgul / reddetti", "Mesaj attım"]),
                        "ret".to_string(),
                        BTreeMap::from([
                            ("görüşülüyor".into(), vec![7, 21, 45]),
                            ("ofise geldi".into(), vec![3, 7, 14, 21, 28]),
                            ("teklif verildi".into(), vec![3, 7, 14, 21, 28]),
                        ]),
                        effects,
                    )
                } else {
                    let effects = BTreeMap::from([
                        ("Talked".into(), effect("in talks", &["new"], false, "", "", false)),
                        ("Will visit the office".into(), effect("appointment", &[], true, "", "", false)),
                        ("Call back later".into(), effect("", &[], true, "", "", false)),
                        ("Not interested".into(), effect("closed", &[], false, "", "not interested", false)),
                        ("Asked not to be contacted".into(), effect("closed", &[], false, "", "", true)),
                        ("Wrong number / not a lead".into(), effect("not a lead", &[], false, "", "", false)),
                        ("Sent a message".into(), effect("", &[], false, "whatsapp", "", false)),
                    ]);
                    (
                        strings(&[
                            "new",
                            "in talks",
                            "appointment",
                            "visited the office",
                            "offer made",
                            "on hold",
                            "sold",
                            "closed",
                            "not a lead",
                        ]),
                        strings(&[
                            "Talked",
                            "Will visit the office",
                            "Call back later",
                            "Not interested",
                            "Asked not to be contacted",
                            "Wrong number / not a lead",
                        ]),
                        strings(&["No answer", "Busy / declined", "Sent a message"]),
                        "no".to_string(),
                        BTreeMap::from([
                            ("in talks".into(), vec![7, 21, 45]),
                            ("visited the office".into(), vec![3, 7, 14, 21, 28]),
                            ("offer made".into(), vec![3, 7, 14, 21, 28]),
                        ]),
                        effects,
                    )
                };
                Profile {
                    name: id.into(),
                    interests: pick(
                        &["1+1", "2+1", "3+1", "4+1", "5+1", "Dükkân"],
                        &["1+1", "2+1", "3+1", "4+1", "5+1", "Shop"],
                    ),
                    outcomes_reached,
                    outcomes_not_reached,
                    statuses,
                    closed_statuses: pick(&["satış", "kapalı", "aday değil"], &["sold", "closed", "not a lead"]),
                    on_hold_statuses: pick(&["beklemede"], &["on hold"]),
                    appointment_statuses: pick(&["randevu"], &["appointment"]),
                    reply_ignores: pick(&["aday değil"], &["not a lead"]),
                    opt_out_value,
                    followup: FollowupConfig { after_contact, ..Default::default() },
                    effects,
                    plus_room_counts: true,
                }
            }
            _ => return None,
        };
        Some(p)
    }

    /// The preset `name` refers to, if any.
    pub fn preset_id(&self) -> Option<&'static str> {
        PRESETS.iter().map(|(id, _, _)| *id).find(|id| *id == self.name.trim())
    }

    /// Fills the keys the file did not give from the preset named by `name` (the default preset for an unknown
    /// name), so a partial table and keys added in later versions follow the profile the user chose.
    fn complete(&mut self, given: Option<&toml::Table>, lang: UiLanguage) {
        let empty = toml::Table::new();
        let given = given.unwrap_or(&empty);
        let base = Profile::preset(&self.name, lang)
            .or_else(|| Profile::preset(PRESETS[0].0, lang))
            .expect("the first preset is built in");
        for key in PROFILE_KEYS.iter().filter(|k| !given.contains_key(**k)) {
            match *key {
                "interests" => self.interests = base.interests.clone(),
                "outcomes_reached" => self.outcomes_reached = base.outcomes_reached.clone(),
                "outcomes_not_reached" => self.outcomes_not_reached = base.outcomes_not_reached.clone(),
                "statuses" => self.statuses = base.statuses.clone(),
                "closed_statuses" => self.closed_statuses = base.closed_statuses.clone(),
                "on_hold_statuses" => self.on_hold_statuses = base.on_hold_statuses.clone(),
                "appointment_statuses" => self.appointment_statuses = base.appointment_statuses.clone(),
                "reply_ignores" => self.reply_ignores = base.reply_ignores.clone(),
                "opt_out_value" => self.opt_out_value = base.opt_out_value.clone(),
                "followup" => self.followup = base.followup.clone(),
                "effects" => self.effects = base.effects.clone(),
                "plus_room_counts" => self.plus_room_counts = base.plus_room_counts,
                _ => {}
            }
        }
        // `[profile.followup]` given: its missing keys still follow the preset.
        if let Some(followup) = given.get("followup").and_then(toml::Value::as_table) {
            let (mine, base) = (&mut self.followup, base.followup.clone());
            if !followup.contains_key("attempt_days") {
                mine.attempt_days = base.attempt_days;
            }
            if !followup.contains_key("on_hold_days") {
                mine.on_hold_days = base.on_hold_days;
            }
            if !followup.contains_key("awaiting_reply_days") {
                mine.awaiting_reply_days = base.awaiting_reply_days;
            }
            if !followup.contains_key("stale_per_day") {
                mine.stale_per_day = base.stale_per_day;
            }
            if !followup.contains_key("after_contact") {
                mine.after_contact = base.after_contact;
            }
        }
        // `[profile.effects."X"]` given: the preset's other outcomes keep their effects.
        if given.contains_key("effects") {
            for (outcome, effect) in &base.effects {
                if !self.effects.keys().any(|k| crate::leads::fold(k.trim()) == crate::leads::fold(outcome.trim())) {
                    self.effects.insert(outcome.clone(), effect.clone());
                }
            }
        }
    }

    /// The effect configured for `outcome` (case and Turkish letters ignored).
    pub fn effect(&self, outcome: &str) -> Option<&OutcomeEffect> {
        let outcome = crate::leads::fold(outcome.trim());
        if outcome.is_empty() {
            return None;
        }
        self.effects.iter().find(|(name, _)| crate::leads::fold(name.trim()) == outcome).map(|(_, e)| e)
    }

    /// The outcome needs a next date (the form and `muhatap log` require one).
    pub fn needs_date(&self, outcome: &str) -> bool {
        self.effect(outcome).is_some_and(|e| e.needs_date)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum EngineChoice {
    /// NVIDIA GPU if present, otherwise CPU.
    #[default]
    Auto,
    Cuda,
    Cpu,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TranscriptionConfig {
    pub enabled: bool,
    /// Show the transcript on the card while the call is going on.
    pub live: bool,
    /// Transcribe the full recording after the call (cleaner than the live text).
    pub after_call: bool,
    /// Whisper language code ("tr", "en", "auto").
    pub language: String,
    pub engine: EngineChoice,
    /// Model id from `setup::catalog::models()`.
    pub model: String,
    /// Initial prompt: domain words improve recognition.
    pub prompt: String,
    /// Only transcribe calls with numbers that are in the contacts. Off by default: every call is transcribed except
    /// numbers marked personal (the rule is `transcribes` in `core/machine.rs`).
    pub contacts_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PhoneConfig {
    /// Work with a phone. Off: Muhatap is a contact list with notes and WhatsApp; it does not look for a phone,
    /// does not need the phone tools and does not start the speech engine.
    pub enabled: bool,
    /// adb.exe to use. `None` → Muhatap's own copy under `tools/`, then `PATH`.
    pub adb_path: Option<PathBuf>,
    /// Last device address that worked (`ip:port`), tried first.
    pub last_device: Option<String>,
    /// How `muhatap call` dials: `"dial"` opens the phone's dialler with the number filled in (the user presses the
    /// call key), `"call"` places the call at once, `"off"` disables dialling from the computer.
    pub dial_mode: DialMode,
}

impl Default for PhoneConfig {
    fn default() -> Self {
        Self { enabled: true, adb_path: None, last_device: None, dial_mode: DialMode::default() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DialMode {
    /// `android.intent.action.DIAL`: safe default, the user confirms on the phone.
    #[default]
    Dial,
    /// `android.intent.action.CALL`: dials immediately.
    Call,
    Off,
}

impl DialMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dial => "dial",
            Self::Call => "call",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SummaryConfig {
    /// Optional command that receives the transcript on stdin and prints a summary (e.g. `claude -p "Summarise"`).
    pub command: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ui_language: UiLanguage::Tr,
            data_dir: None,
            default_country_code: "90".into(),
            contacts: ContactColumns::default(),
            history: HistoryConfig::default(),
            profile: Profile::default(),
            transcription: TranscriptionConfig::default(),
            phone: PhoneConfig::default(),
            summary: SummaryConfig::default(),
            autostart: true,
            setup_done: false,
            update: crate::update::UpdateSettings::default(),
        }
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

impl Default for ContactColumns {
    fn default() -> Self {
        Self {
            file: "contacts.csv".into(),
            phone: "phone".into(),
            other_phones: Vec::new(),
            name: "name".into(),
            status: "status".into(),
            next_step: "next_step".into(),
            notes: "notes".into(),
            shown: strings(&["interest"]),
            interest: "interest".into(),
            source: "source".into(),
            id: String::new(),
            next_step_date: "next_step_date".into(),
            permission: String::new(),
            close_reason: String::new(),
            new_status: String::new(),
            lock_suffix: default_lock_suffix(),
        }
    }
}

impl ContactColumns {
    /// The columns as the contacts file is opened with: an empty `new_status` becomes the profile's first status.
    /// Done when the file is opened rather than in the saved config, so changing the profile (or its language)
    /// changes the status new leads get.
    pub fn for_profile(&self, profile: &Profile) -> Self {
        let mut c = self.clone();
        if c.new_status.trim().is_empty()
            && !c.status.trim().is_empty()
            && let Some(first) = profile.statuses.iter().map(|s| s.trim()).find(|s| !s.is_empty())
        {
            c.new_status = first.to_string();
        }
        c
    }
}

/// The neutral profile in Turkish (the default UI language). `Profile::preset` gives it in other languages.
impl Default for Profile {
    fn default() -> Self {
        Self::preset(PRESETS[0].0, UiLanguage::Tr).expect("the first preset is built in")
    }
}

/// The speech prompt of a Turkish setup; whisper takes it as the text before the call, which helps it start in Turkish.
pub const TURKISH_PROMPT: &str = "Alo, merhaba. Telefon görüşmesi.";

impl Default for TranscriptionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            live: true,
            after_call: true,
            language: "tr".into(),
            engine: EngineChoice::Auto,
            model: "large-v3-turbo".into(),
            prompt: TURKISH_PROMPT.into(),
            contacts_only: false,
        }
    }
}

impl Config {
    /// Loads `path`; a missing file yields defaults. Unknown keys are ignored, missing keys take defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// The configuration a file's text describes (a leading byte-order mark is skipped).
    fn parse(text: &str) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}');
        let mut cfg: Config = toml::from_str(text)?;
        // Parsed twice: the typed pass gives errors with line numbers, the table tells which profile keys were given.
        let table: toml::Table = toml::from_str(text)?;
        let lang = cfg.ui_language;
        cfg.profile.complete(table.get("profile").and_then(|v| v.as_table()), lang);
        if !table.contains_key("setup_done") {
            cfg.setup_done = written_by_setup(&table);
        }
        Ok(cfg)
    }

    /// Writes atomically and durably ([`crate::store::write_replace`]: a flushed temp file renamed over the old one),
    /// so a power cut leaves the old settings or the new ones, never an empty file that would load as all defaults.
    /// An existing file is edited in place: only the keys whose value changed are rewritten, so the user's comments,
    /// blank lines, key order and keys this version does not know stay. A missing file, or one that does not parse, is
    /// written whole. Saves are one at a time in this process: two threads (the settings screen and the remembered
    /// phone address) would otherwise share the temp file, and one of them would fail.
    pub fn save(&self, path: &Path) -> Result<()> {
        static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one_at_a_time = SAVING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let edited = std::fs::read_to_string(path).ok().and_then(|old| self.edit(&old));
        let text = match edited {
            Some(text) => text,
            None => toml::to_string_pretty(self).context("serialising config")?,
        };
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        crate::store::write_replace(path, text.as_bytes())?;
        Ok(())
    }

    /// `old` (the file's text) with every key whose value differs from `self` updated; `None` when `old` does not
    /// parse. The line endings of `old` are kept.
    fn edit(&self, old: &str) -> Option<String> {
        let crlf = old.contains("\r\n");
        let old = old.trim_start_matches('\u{feff}').replace("\r\n", "\n");
        let mut doc: toml_edit::DocumentMut = old.parse().ok()?;
        // What the file means now (defaults included) and what it should mean: only the difference is written.
        let before = toml::Value::try_from(Self::parse(&old).ok()?).ok()?;
        let after = toml::Value::try_from(self).ok()?;
        update_table(doc.as_table_mut(), before.as_table()?, after.as_table()?);
        let text = doc.to_string();
        Some(if crlf { text.replace('\n', "\r\n") } else { text })
    }

    /// Calls are transcribed: a phone is used and transcription is on. Without a phone there is no audio, so the
    /// speech engine is neither started nor installed.
    pub fn transcribes(&self) -> bool {
        self.phone.enabled && self.transcription.enabled
    }

    pub fn data_dir(&self, paths: &crate::paths::Paths) -> PathBuf {
        self.data_dir.clone().unwrap_or_else(|| paths.default_data_dir.clone())
    }
}

/// Whether a `config.toml` without `setup_done` (from a version before the key) holds what the setup writes: the
/// language, start at sign-in, the profile, the phone's or the transcription's settings. Such an install finished
/// its setup and is never asked again. A file the core wrote on its own counts as done on purpose: versions before the
/// key write a missing file whole (every default, no key), also when they only remember the phone's address while the
/// setup is open, and the one released version (0.1.0) skipped the setup for such a file too. What this version
/// writes into an existing file without the key is only what changed: the phone's address (`[phone] last_device`) or
/// the contacts' columns (the import writes them first), and neither is the setup's answer.
fn written_by_setup(table: &toml::Table) -> bool {
    let section = |name: &str, except: &str| {
        table.get(name).and_then(toml::Value::as_table).is_some_and(|t| t.keys().any(|k| k != except))
    };
    ["ui_language", "autostart"].iter().any(|k| table.contains_key(*k))
        || section("profile", "")
        || section("phone", "last_device")
        || section("transcription", "")
}

/// Brings `doc` from `before` to `after`: a changed value is replaced in place (the comment on its line stays), a new
/// key is added, a key that is gone (an option set back to none) is removed. Everything else in `doc` is untouched.
fn update_table(doc: &mut dyn toml_edit::TableLike, before: &toml::Table, after: &toml::Table) {
    let empty = toml::Table::new();
    for (key, new) in after {
        let old = before.get(key);
        if old == Some(new) {
            continue;
        }
        if let toml::Value::Table(new) = new {
            if !doc.get(key).is_some_and(toml_edit::Item::is_table_like) {
                doc.insert(key, toml_edit::Item::Table(toml_edit::Table::new()));
            }
            if let Some(table) = doc.get_mut(key).and_then(toml_edit::Item::as_table_like_mut) {
                update_table(table, old.and_then(toml::Value::as_table).unwrap_or(&empty), new);
            }
            continue;
        }
        let value = edit_value(new);
        match doc.get_mut(key) {
            Some(toml_edit::Item::Value(v)) => replace_value(v, value),
            _ => {
                doc.insert(key, toml_edit::Item::Value(value));
            }
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            doc.remove(key);
        }
    }
}

/// Puts `new` in the place of `old` with `old`'s surroundings; a comment after the value keeps its column.
fn replace_value(old: &mut toml_edit::Value, mut new: toml_edit::Value) {
    let bare = |v: &toml_edit::Value| {
        let mut v = v.clone();
        v.decor_mut().clear();
        v.to_string().chars().count()
    };
    let mut decor = old.decor().clone();
    if let Some(suffix) = decor.suffix().and_then(|s| s.as_str()) {
        let rest = suffix.trim_start_matches(' ');
        let pad = suffix.len() - rest.len();
        if rest.starts_with('#') && pad > 0 {
            let pad = (pad + bare(old)).saturating_sub(bare(&new)).max(1);
            decor.set_suffix(format!("{}{rest}", " ".repeat(pad)));
        }
    }
    *new.decor_mut() = decor;
    *old = new;
}

/// The `toml_edit` form of a value.
fn edit_value(v: &toml::Value) -> toml_edit::Value {
    match v {
        toml::Value::String(s) => s.as_str().into(),
        toml::Value::Integer(i) => (*i).into(),
        toml::Value::Float(f) => (*f).into(),
        toml::Value::Boolean(b) => (*b).into(),
        toml::Value::Datetime(d) => d.to_string().parse().unwrap_or_else(|_| d.to_string().into()),
        toml::Value::Array(items) => toml_edit::Value::Array(items.iter().map(edit_value).collect()),
        toml::Value::Table(t) => {
            toml_edit::Value::InlineTable(t.iter().map(|(k, v)| (k.as_str(), edit_value(v))).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.default_country_code, "90");
        assert_eq!(c.contacts.file, "contacts.csv");
        assert_eq!(c.profile.name, "general");
        assert!(!c.profile.plus_room_counts && c.profile.statuses[0] == "yeni");
        assert_eq!(c.contacts.lock_suffix, ".lock");
        assert!(c.contacts.id.is_empty() && c.contacts.new_status.is_empty());
        // A fresh install has a date column, and new leads get the profile's first status when the file is opened.
        assert_eq!(c.contacts.next_step_date, "next_step_date");
        assert_eq!(c.contacts.for_profile(&c.profile).new_status, "yeni");
        let own = ContactColumns { new_status: "aday".into(), ..ContactColumns::default() };
        assert_eq!(own.for_profile(&c.profile).new_status, "aday", "a status the user set is kept");
        let no_status = ContactColumns { status: String::new(), ..ContactColumns::default() };
        assert!(no_status.for_profile(&c.profile).new_status.is_empty(), "no status column, nothing to write");
        // A config written before the date column became the default keeps it unmapped.
        let old = Config::parse(
            "[contacts]
file = \"contacts.csv\"
",
        )
        .unwrap();
        assert!(old.contacts.next_step_date.is_empty());
        assert!(!c.transcription.contacts_only, "every call but personal ones is transcribed by default");
        assert!(c.phone.enabled && c.transcribes());
    }

    #[test]
    fn phone_can_be_turned_off() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "[phone]\nenabled = false\n[transcription]\nenabled = true\n").unwrap();
        let c = Config::load(&p).unwrap();
        assert!(!c.phone.enabled);
        assert!(!c.transcribes(), "no phone, no audio to transcribe");
        let p2 = dir.path().join("old.toml");
        std::fs::write(&p2, "[phone]\nlast_device = \"10.0.0.2:5555\"\n").unwrap();
        assert!(Config::load(&p2).unwrap().phone.enabled, "configs written before the switch keep the phone");
    }

    #[test]
    fn setup_is_done_only_once_its_last_step_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let done = |p: &Path| Config::load(p).unwrap().setup_done;
        assert!(!done(&p), "no file: a first start");

        // The phone connects during the setup and the core remembers its address: that file does not end the setup.
        let mut c = Config::load(&p).unwrap();
        c.phone.last_device = Some("192.168.1.5:5555".into());
        c.save(&p).unwrap();
        assert!(!done(&p));
        // The setup's last step.
        let mut c = Config::load(&p).unwrap();
        c.setup_done = true;
        c.save(&p).unwrap();
        assert!(done(&p));
        assert!(std::fs::read_to_string(&p).unwrap().contains("\nsetup_done = true\n"));

        // A file from before the key: an install that went through its setup is never asked again ...
        let whole = toml::to_string_pretty(&Config::default()).unwrap().replace("setup_done = false\n", "");
        assert!(!whole.contains("setup_done"));
        let older = [
            // The whole file an older core wrote on its own (the phone's address) counts as done too, on purpose.
            whole.as_str(),
            "ui_language = \"en\"\n",
            "[profile]\nname = \"real-estate\"\n",
            "[phone]\nenabled = false\n",
            "[phone]\nlast_device = \"10.0.0.2:5555\"\ndial_mode = \"call\"\n",
            "[transcription]\nmodel = \"small\"\n",
        ];
        for text in older {
            std::fs::write(&p, text).unwrap();
            assert!(done(&p), "{text}");
        }
        // ... an empty file is not, nor what this version writes into it while the setup is open: only what changed,
        // and the import writes the contacts' columns first.
        std::fs::write(&p, "").unwrap();
        assert!(!done(&p), "an empty file");
        let mut c = Config::load(&p).unwrap();
        c.contacts.file = "satis.csv".into();
        c.contacts.phone = "Cep Telefonu".into();
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        let written: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(written.keys().collect::<Vec<_>>(), ["contacts"], "{text}");
        assert!(!done(&p), "{text}");

        // Saving an older file keeps its answer without adding the key.
        std::fs::write(&p, "[profile]\nname = \"general\"\n").unwrap();
        let mut c = Config::load(&p).unwrap();
        c.phone.last_device = Some("192.168.1.5:5555".into());
        c.save(&p).unwrap();
        assert!(!std::fs::read_to_string(&p).unwrap().contains("setup_done"));
        assert!(done(&p));
    }

    #[test]
    fn presets_cover_both_languages() {
        for (id, _, _) in PRESETS {
            for lang in [UiLanguage::Tr, UiLanguage::En] {
                let p = Profile::preset(id, lang).unwrap();
                assert_eq!(p.preset_id(), Some(id));
                assert!(!p.statuses.is_empty() && !p.outcomes_reached.is_empty() && !p.outcomes_not_reached.is_empty());
            }
        }
        assert!(Profile::preset("nope", UiLanguage::Tr).is_none());
        assert_eq!(Profile::preset("general", UiLanguage::En).unwrap().statuses[0], "new");
        assert!(Profile::preset("real-estate", UiLanguage::Tr).unwrap().plus_room_counts);
    }

    #[test]
    fn partial_profile_follows_its_preset() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        // An older config: real estate written out, before `statuses` existed.
        std::fs::write(&p, "[profile]\nname = \"real-estate\"\ninterests = [\"Arsa\"]\nplus_room_counts = true\n")
            .unwrap();
        let c = Config::load(&p).unwrap();
        assert_eq!(c.profile.interests, ["Arsa"], "given keys are kept");
        assert_eq!(c.profile.statuses, Profile::preset("real-estate", UiLanguage::Tr).unwrap().statuses);
        assert_eq!(c.profile.outcomes_reached[..2], ["Görüştük", "Ofise gelecek"]);
        assert_eq!(c.profile.closed_statuses, ["satış", "kapalı", "aday değil"]);
        assert_eq!(c.profile.followup.after_contact["ofise geldi"], [3, 7, 14, 21, 28]);

        std::fs::write(&p, "ui_language = \"en\"\n").unwrap();
        let c = Config::load(&p).unwrap();
        assert_eq!(
            c.profile,
            Profile::preset("general", UiLanguage::En).unwrap(),
            "no table: the default in the UI language"
        );

        std::fs::write(&p, "[profile]\nname = \"Kuaför\"\nstatuses = []\n").unwrap();
        let c = Config::load(&p).unwrap();
        assert_eq!(c.profile.name, "Kuaför");
        assert!(c.profile.statuses.is_empty(), "an empty list is the user's choice");
        assert_eq!(c.profile.interests, Profile::preset("general", UiLanguage::Tr).unwrap().interests);
    }

    #[test]
    fn followup_keys_and_effects_complete_from_the_preset() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let text = "[profile]\nname = \"real-estate\"\n\
                    [profile.followup]\nstale_per_day = 2\n\
                    [profile.effects.\"aramayın dedi\"]\nstatus = \"kapalı\"\n\
                    [profile.effects.\"Kendi sonucum\"]\nneeds_date = true\n";
        std::fs::write(&p, text).unwrap();
        let c = Config::load(&p).unwrap();
        let preset = Profile::preset("real-estate", UiLanguage::Tr).unwrap();
        let f = &c.profile.followup;
        assert_eq!(
            (f.stale_per_day, &f.attempt_days, &f.after_contact),
            (2, &preset.followup.attempt_days, &preset.followup.after_contact)
        );
        // The given effect replaces the preset's (matched without case), the others stay, a new one is added.
        assert_eq!(c.profile.effect("Aramayın dedi").map(|e| e.opt_out), Some(false));
        assert!(c.profile.needs_date("Ofise gelecek") && c.profile.needs_date("KENDİ SONUCUM"));
        assert!(!c.profile.needs_date("Görüştük") && c.profile.effect("").is_none());
        assert_eq!(c.profile.effects.len(), preset.effects.len() + 1);
        // Saving the loaded config does not write the completed keys into the file.
        c.save(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    #[test]
    fn preset_effects_name_profile_statuses_and_outcomes() {
        for (id, _, _) in PRESETS {
            for lang in [UiLanguage::Tr, UiLanguage::En] {
                let p = Profile::preset(id, lang).unwrap();
                let outcomes: Vec<&String> = p.outcomes_reached.iter().chain(&p.outcomes_not_reached).collect();
                for (outcome, effect) in &p.effects {
                    assert!(outcomes.contains(&outcome), "{id} {lang:?}: {outcome}");
                    assert!(effect.status.is_empty() || p.statuses.contains(&effect.status), "{id}: {}", effect.status);
                    assert!(effect.only_from.iter().all(|s| p.statuses.contains(s)));
                }
                let all_known = |list: &[String]| list.iter().all(|s| p.statuses.contains(s));
                assert!(all_known(&p.closed_statuses) && all_known(&p.on_hold_statuses) && all_known(&p.reply_ignores));
                assert!(p.followup.after_contact.keys().all(|s| p.statuses.contains(s)));
                assert!(!p.opt_out_value.is_empty());
            }
        }
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(c.transcription.model, "large-v3-turbo");
        assert!(c.autostart, "start at sign-in is on unless turned off");
    }

    #[test]
    fn partial_file_fills_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(
            &p,
            "ui_language = \"en\"\nunknown_key = 1\n[contacts]\nphone = \"telefon\"\n[transcription]\nengine = \"cpu\"\n",
        )
        .unwrap();
        let c = Config::load(&p).unwrap();
        assert_eq!(c.ui_language, UiLanguage::En);
        assert_eq!(c.contacts.phone, "telefon");
        assert_eq!(c.contacts.name, "name");
        assert_eq!(c.contacts.lock_suffix, ".lock");
        assert_eq!(c.transcription.engine, EngineChoice::Cpu);
        assert_eq!(c.transcription.language, "tr");
        assert_eq!(c.default_country_code, "90");
    }

    #[test]
    fn save_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("config.toml");
        let mut c = Config { data_dir: Some(PathBuf::from("D:/data")), ..Config::default() };
        c.contacts.other_phones = vec!["diger_iletisim".into()];
        c.phone.last_device = Some("192.168.1.5:5555".into());
        c.summary.command = Some("claude -p x".into());
        c.autostart = true;
        c.save(&p).unwrap();
        assert!(!dir.path().join("sub").join("config.toml.tmp").exists());
        let back = Config::load(&p).unwrap();
        assert_eq!(back.data_dir, c.data_dir);
        assert_eq!(back.contacts.other_phones, c.contacts.other_phones);
        assert_eq!(back.phone.last_device, c.phone.last_device);
        assert_eq!(back.profile.interests, c.profile.interests);
        assert!(back.autostart);
    }

    /// core-store.8: two threads saving at the same moment (settings screen and remembered phone) both succeed and
    /// leave one whole file, no temp file.
    #[test]
    fn saves_from_two_threads_do_not_collide() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        Config::default().save(&p).unwrap();
        let savers: Vec<_> = (0..4)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for n in 0..15 {
                        let mut c = Config::default();
                        c.phone.last_device = Some(format!("192.168.1.{i}:{n}"));
                        c.save(&p).unwrap();
                    }
                })
            })
            .collect();
        for s in savers {
            s.join().unwrap();
        }
        assert!(Config::load(&p).unwrap().phone.last_device.is_some_and(|d| d.ends_with(":14")));
        assert!(!dir.path().join("config.toml.tmp").exists());
    }

    #[test]
    fn save_keeps_comments_key_order_and_unknown_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let original = format!(
            "{}\n[later_version]\nkeep = \"me\"   # a key this version does not know\n",
            include_str!("../config.example.toml").replace("\r\n", "\n")
        );
        std::fs::write(&p, &original).unwrap();
        let comments =
            |t: &str| t.lines().filter(|l| l.trim_start().starts_with('#')).map(String::from).collect::<Vec<_>>();
        let headers = |t: &str| t.lines().filter(|l| l.starts_with('[')).map(String::from).collect::<Vec<_>>();

        // Saving unchanged settings leaves the file as it was.
        let mut c = Config::load(&p).unwrap();
        c.save(&p).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), original);

        // Changed keys are rewritten in place: the comment after the value stays; a key that was only a comment is added.
        c.ui_language = UiLanguage::En;
        c.transcription.live = false;
        c.phone.last_device = Some("192.168.1.5:5555".into());
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("ui_language = \"en\"            # \"tr\" | \"en\"\n"), "{text}");
        assert!(text.contains("live = false                  # transcript on the card during the call\n"), "{text}");
        assert!(text.contains("\nlast_device = \"192.168.1.5:5555\"\n"), "{text}");
        assert!(text.contains("[later_version]\nkeep = \"me\"   # a key this version does not know\n"), "{text}");
        assert_eq!(comments(&text), comments(&original));
        assert_eq!(headers(&text), headers(&original));
        // Only those three lines differ.
        let changed = text.lines().filter(|l| !original.lines().any(|o| o == *l)).count();
        assert_eq!(changed, 3, "{text}");
        let back = Config::load(&p).unwrap();
        assert_eq!(back.ui_language, UiLanguage::En);
        assert!(!back.transcription.live);
        assert_eq!(back.phone.last_device.as_deref(), Some("192.168.1.5:5555"));

        // An option set back to none disappears again; its commented example stays.
        c.phone.last_device = None;
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.contains("\nlast_device ="), "{text}");
        assert_eq!(comments(&text), comments(&original));

        // A file with Windows line endings keeps them.
        std::fs::write(&p, original.replace('\n', "\r\n")).unwrap();
        let mut c = Config::load(&p).unwrap();
        c.autostart = false;
        c.save(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(!text.replace("\r\n", "").contains('\n'), "{text}");
        assert!(text.contains("autostart = false             # start at login, minimised\r\n"), "{text}");
        assert!(!Config::load(&p).unwrap().autostart);
    }
}
