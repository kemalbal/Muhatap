//! The pure call state machine: events in, card changes and [`Effect`]s out. No IO, no clocks, no threads, so it is
//! fully unit-testable. The runtime (`runtime.rs`) performs the lookups an event needs, feeds the event in and then
//! executes the returned effects.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Local, TimeDelta};

use super::{CallPhase, Card, CardId, ContactView, LiveView};
use crate::config::{Config, UiLanguage};
use crate::store::{CallRecord, Direction};
use crate::stt::live::LiveEvent;

/// A compact card closes this long after the call ended, unless the user typed something.
const COMPACT_CLOSE_AFTER: TimeDelta = TimeDelta::seconds(8);
/// A card marked personal stays this long so the user sees the confirmation.
const PERSONAL_CLOSE_AFTER: TimeDelta = TimeDelta::seconds(2);
/// Live transcription keeps running briefly after the call ends so the tail of the audio is transcribed.
const LIVE_STOP_DELAY: Duration = Duration::from_secs(3);
/// A phone that went away during a call must not leave its card looking live forever: the card ends this long after
/// the connection was lost (a reconnect before that carries on with the same card).
const CONNECTION_LOST_END_AFTER: TimeDelta = TimeDelta::minutes(5);
/// A card the user closed (or a newer call superseded) stays in the machine, unseen, until its duration, archive
/// link and note are written. If that never happens it is removed this long after it was hidden and its call ended
/// (whichever is later), so nothing piles up. A call still going on is never removed.
const HIDDEN_MAX: TimeDelta = TimeDelta::minutes(30);
/// A call tracker's start this close to the open card's start is the same call (phone and computer clocks differ).
const JOINED_SAME_CALL_TOLERANCE: TimeDelta = TimeDelta::seconds(90);

/// The parts of [`Config`] that influence the state machine.
#[derive(Debug, Clone)]
pub struct MachineConfig {
    pub transcription: bool,
    pub live: bool,
    pub after_call: bool,
    pub contacts_only: bool,
    pub lang: UiLanguage,
}

impl Default for MachineConfig {
    fn default() -> Self {
        Self { transcription: true, live: true, after_call: true, contacts_only: false, lang: UiLanguage::Tr }
    }
}

impl From<&Config> for MachineConfig {
    fn from(c: &Config) -> Self {
        Self {
            transcription: c.transcription.enabled,
            live: c.transcription.live,
            after_call: c.transcription.after_call,
            contacts_only: c.transcription.contacts_only,
            lang: c.ui_language,
        }
    }
}

/// The one rule for which calls are transcribed: live on the card, after the call from the recording, and in the sweep
/// of calls the app never saw. A number marked personal never is, even when it is also a contact (the user said this
/// number is private; the contact still gets its card and its call record). Otherwise a number in the contacts always
/// is, and any other number (only in the phone book, unknown or hidden) is unless `contacts_only` is on.
pub fn transcribes(contacts_only: bool, contact: bool, personal: bool) -> bool {
    !personal && (contact || !contacts_only)
}

/// What the runtime found out about a number before an event is applied.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
    /// On the personal list.
    pub personal: bool,
    /// The personal list could not be read. Failing closed, the call is handled as personal for transcription (it
    /// still gets its card), because it might be on the list.
    pub personal_unknown: bool,
    /// In the user's contacts.
    pub contact: Option<ContactView>,
    /// In the phone's address book.
    pub phone_book_name: Option<String>,
    pub recent_calls: Vec<CallRecord>,
    pub display_number: String,
}

/// A call that was already going on when the phone connected (Muhatap started, or the connection came back, in the
/// middle of a call).
#[derive(Debug, Clone, PartialEq)]
pub struct JoinedCall {
    /// Empty when it could not be read.
    pub number: String,
    /// `None` when not known.
    pub direction: Option<Direction>,
    /// The first ring or the dialling; the moment of connecting when not known.
    pub started: DateTime<Local>,
    /// When an incoming call was answered, if known.
    pub answered_at: Option<DateTime<Local>>,
}

/// The note form of a card, kept until the call's row can be written with its duration and outcome.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StagedNote {
    pub outcome: String,
    pub note: String,
    pub next_call: String,
}

#[derive(Debug)]
pub enum Event {
    /// Phone: incoming call ringing. `number` is empty for hidden numbers. During an active call this is call waiting.
    Ringing {
        number: String,
        lookup: Lookup,
    },
    /// Phone: a call is active (incoming answered, or outgoing dialled).
    Offhook {
        number: String,
        lookup: Lookup,
    },
    /// Phone: the first state after connecting says a call is going on.
    Joined {
        call: JoinedCall,
        lookup: Lookup,
    },
    /// The user picked the contact (or typed the number) of a card whose number is unknown.
    NumberPicked {
        card: CardId,
        number: String,
        lookup: Lookup,
    },
    /// The phone's event stream ended. The live card says so and ends by itself unless the phone comes back.
    ConnectionLost,
    Idle,
    /// Periodic: closes cards that are due.
    Tick,
    /// The call-log duration lookup finished (`None` = not found).
    DurationRead {
        card: CardId,
        duration: Option<u32>,
    },
    Live {
        card: CardId,
        event: LiveEvent,
    },
    SetDirty {
        card: CardId,
        dirty: bool,
    },
    Expand {
        card: CardId,
    },
    /// The user closed the card. A call that is still going on, or whose duration and archive are not known yet, is
    /// only hidden: it keeps its tracking and is removed once that work is done.
    Close {
        card: CardId,
    },
    ContactAdded {
        card: CardId,
        view: ContactView,
    },
    MarkedPersonal {
        card: CardId,
    },
    /// The note form was saved. The row is written once the call has ended and its duration is known
    /// ([`Effect::SaveRecord`]); a later save replaces that row.
    NoteStaged {
        card: CardId,
        note: StagedNote,
    },
    /// The card's row is in `calls.csv` as `record`.
    NoteSaved {
        card: CardId,
        record: CallRecord,
    },
    /// Writing the card's row failed; `text` says why in the user's language.
    NoteSaveFailed {
        card: CardId,
        text: String,
    },
    Message {
        card: CardId,
        text: String,
    },
    Transcript {
        card: CardId,
        status: String,
        path: Option<PathBuf>,
        summary: Option<String>,
    },
    /// The call's archive folder exists (the card links to it).
    Archive {
        card: CardId,
        folder: PathBuf,
    },
    /// The call's recording is complete in its archive folder, so the card can play it.
    Recording {
        card: CardId,
        path: PathBuf,
    },
}

/// Everything the after-call worker needs, copied out of the card.
#[derive(Debug, Clone, PartialEq)]
pub struct AfterCallJob {
    pub card: CardId,
    pub number: String,
    pub name: String,
    pub direction: Direction,
    pub started: DateTime<Local>,
    pub duration_sec: Option<u32>,
    pub answered_at: Option<DateTime<Local>>,
    pub ended_at: Option<DateTime<Local>>,
    pub reached: Option<bool>,
}

/// A line for the status window's activity list. `key` names its text in `ui::i18n`, where `{who}` stands for the
/// display number and name and `{d}` for `detail`. The UI shows it in the interface language; the log gets the
/// English text with the number only (the log masks it), never the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub key: &'static str,
    pub number: String,
    pub name: String,
    pub detail: String,
}

impl Activity {
    pub fn new(key: &'static str) -> Self {
        Self { key, number: String::new(), name: String::new(), detail: String::new() }
    }

    pub fn detail(key: &'static str, detail: impl Into<String>) -> Self {
        Self { detail: detail.into(), ..Self::new(key) }
    }

    pub fn who(key: &'static str, number: impl Into<String>, name: impl Into<String>) -> Self {
        Self { number: number.into(), name: name.into(), ..Self::new(key) }
    }

    /// The line with `text` as the key's template; `with_name` false leaves the name out (for the log).
    pub fn render(&self, template: &str, with_name: bool) -> String {
        let name = if with_name { self.name.as_str() } else { "" };
        let who = [self.number.as_str(), name].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" ");
        let line = template.replace("{who}", &who).replace("{d}", &self.detail);
        // An empty placeholder must not leave a dangling separator ("Not kaydedildi: 0532 …  ").
        line.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches([':', ' ']).to_string()
    }
}

#[derive(Debug)]
pub enum Effect {
    /// A line for the status window's activity list.
    Activity(Activity),
    StartLive {
        card: CardId,
    },
    StopLive {
        card: CardId,
        delay: Duration,
    },
    /// Read the call duration from the phone's call log (the runtime retries).
    ReadDuration {
        card: CardId,
        number: String,
        since: DateTime<Local>,
    },
    AfterCall(AfterCallJob),
    /// A card closed without a saved note: append a record with an empty outcome.
    LogUnsaved(Box<Card>),
    /// Write the card's row with `note`: append it, or replace `previous` (the row this card wrote before). The
    /// runtime answers with [`Event::NoteSaved`] or [`Event::NoteSaveFailed`].
    SaveRecord {
        card: Box<Card>,
        note: StagedNote,
        previous: Option<CallRecord>,
    },
    /// Mirror the note into the archive folder's `call.json`.
    ArchiveNote {
        folder: PathBuf,
        note: StagedNote,
    },
}

/// Texts the core itself puts on cards (everything else is formatted by the UI).
#[derive(Debug, Clone, Copy)]
pub enum Text {
    Preparing,
    WaitingRecording,
    NoteSaved,
    ContactAdded,
    MarkedPersonal,
    HiddenNumber,
    SaveFailed,
    BadDate,
    EngineNotReady,
    PhoneNotConnected,
    Transcribing,
    TranscriptSaved,
    /// The recording or the engine is not available yet; the call stays in the pending queue.
    TranscriptPending,
    /// Another worker (for example on another PC) is already processing this call.
    ArchiveBusy,
    /// Pulling the recording from the phone.
    Fetching,
    NoSpeech,
    /// The phone has no recording of the call; it is not searched for again.
    NoRecording,
    TranscriptFailed,
    /// A note saved during the call waits for the call to end (its row needs the duration).
    NoteStaged,
    /// The phone went away during the call.
    ConnectionLost,
    /// A demo card's button was used: demo calls never write to the user's files.
    DemoNotSaved,
    /// A data file is held open by another program (Excel, a sync tool); the file name follows after a colon.
    FileBusy,
    /// Another writer holds the file's lock.
    FileLocked,
    /// The data folder cannot be written to.
    FolderNotWritable,
    /// A character cannot be stored in the file, which is saved as Turkish ANSI (Windows-1254).
    CannotEncode,
    /// `calls.csv`'s first line lacks a column every row needs (`time`, `number`…), so nothing is added to it.
    CallsHeaderBroken,
    /// No plain reason is known; the details are in the log.
    SomethingWrong,
    /// The contact list has no column mapped for what was asked (status, next step, date): set it in `[contacts]`.
    ColumnNotMapped,
    /// A list save was refused: the outcome needs a next call date and none was given.
    NeedsDate,
    /// A column the settings name is not in the contact list's header.
    ColumnNotInFile,
    /// More than one row of the contact list matches the contact, so none is changed.
    ManyRowsMatch,
    /// Rows of calls closed without a note wait to be written to `calls.csv`; the reason follows in brackets, after the
    /// name of the file held open when that is the reason (it may be `calls.pending.csv`, not `calls.csv`).
    CallsWaiting,
    /// Rows `calls.csv` could never take as it is were kept in `calls.unsaved.csv` for the user to move by hand.
    CallsSetAside,
    /// `personal.csv` cannot be read: no call is transcribed until it can (fail closed).
    PersonalUnreadable,
    /// Columns named in `[contacts]` are not in the contacts file's header; their names follow after a colon.
    ColumnsMissing,
    // ---- list tab notices
    Saved,
    CallLogged,
    AlreadyInContacts,
    /// A list key no longer matches (the file changed under the tab).
    ListChanged,
    /// The call is in the log but the contact could not be updated; the reason follows after a colon.
    CallLoggedNoContact,
    WhatsAppOpened,
    /// WhatsApp opened without a chat, for a contact it knows only by an ID; the name was copied.
    WhatsAppOpenedFind,
    /// The chat of a contact WhatsApp knows only by an ID opened in WhatsApp on the phone.
    WhatsAppOpenedOnPhone,
    Dialling,
    DialFilled,
    /// Dialling refused: `phone.dial_mode = "off"`.
    DialOff,
    /// Dialling refused: a call is ringing or going on.
    DialBusy,
    /// Dialling refused: no phone connected.
    DialNoPhone,
    /// The phone was asked to dial and failed; the reason follows after a colon.
    DialFailed,
    CallFixed,
    CallRemoved,
    /// The record was corrected but the contact's date could not follow; the reason follows after a colon.
    CallFixedNoContact,
    /// The call record to correct changed in the file meanwhile.
    CallChanged,
}

pub fn text(lang: UiLanguage, t: Text) -> &'static str {
    use Text::*;
    match (lang, t) {
        (UiLanguage::Tr, Preparing) => "Canlı yazı hazırlanıyor…",
        (UiLanguage::En, Preparing) => "Preparing live transcript…",
        (UiLanguage::Tr, WaitingRecording) => "Kayıt bekleniyor…",
        (UiLanguage::En, WaitingRecording) => "Waiting for the recording…",
        (UiLanguage::Tr, NoteSaved) => "Not kaydedildi",
        (UiLanguage::En, NoteSaved) => "Note saved",
        (UiLanguage::Tr, ContactAdded) => "Kişilere eklendi",
        (UiLanguage::En, ContactAdded) => "Added to contacts",
        (UiLanguage::Tr, MarkedPersonal) => "Kişisel olarak işaretlendi; bu numarada kart açılmaz",
        (UiLanguage::En, MarkedPersonal) => "Marked personal; no card will open for this number",
        (UiLanguage::Tr, HiddenNumber) => "Numara gizli",
        (UiLanguage::En, HiddenNumber) => "The number is hidden",
        (UiLanguage::Tr, SaveFailed) => "Kaydedilemedi",
        (UiLanguage::En, SaveFailed) => "Could not save",
        (UiLanguage::Tr, BadDate) => "Tarih YYYY-AA-GG olmalı",
        (UiLanguage::En, BadDate) => "The date must be YYYY-MM-DD",
        (UiLanguage::Tr, EngineNotReady) => "konuşma motoru hazır değil",
        (UiLanguage::En, EngineNotReady) => "speech engine is not ready",
        (UiLanguage::Tr, PhoneNotConnected) => "telefon bağlı değil",
        (UiLanguage::En, PhoneNotConnected) => "phone is not connected",
        (UiLanguage::Tr, Transcribing) => "Döküm çıkarılıyor…",
        (UiLanguage::En, Transcribing) => "Transcribing…",
        (UiLanguage::Tr, TranscriptSaved) => "Döküm kaydedildi",
        (UiLanguage::Tr, TranscriptPending) => "Kayıt bekliyor, telefon bağlanınca işlenecek",
        (UiLanguage::En, TranscriptPending) => "Waiting; will be processed once the phone is connected",
        (UiLanguage::Tr, ArchiveBusy) => "Başka bir bilgisayar işliyor",
        (UiLanguage::En, ArchiveBusy) => "Another computer is processing this call",
        (UiLanguage::Tr, Fetching) => "Kayıt telefondan alınıyor…",
        (UiLanguage::En, Fetching) => "Fetching the recording from the phone…",
        (UiLanguage::En, TranscriptSaved) => "Transcript saved",
        (UiLanguage::Tr, NoRecording) => "Telefonda bu görüşmenin kaydı yok",
        (UiLanguage::En, NoRecording) => "The phone has no recording of this call",
        (UiLanguage::Tr, NoSpeech) => "Kayıtta konuşma bulunamadı",
        (UiLanguage::En, NoSpeech) => "No speech found in the recording",
        (UiLanguage::Tr, TranscriptFailed) => "Döküm alınamadı",
        (UiLanguage::En, TranscriptFailed) => "Transcription failed",
        (UiLanguage::Tr, NoteStaged) => "Not alındı; görüşme bitince süresiyle birlikte kaydedilecek",
        (UiLanguage::En, NoteStaged) => "Note taken; it is saved with the call's duration when the call ends",
        (UiLanguage::Tr, ConnectionLost) => {
            "Telefon bağlantısı kesildi; bağlantı dönmezse görüşme birkaç dakika içinde kapanır"
        }
        (UiLanguage::En, ConnectionLost) => {
            "The phone connection was lost; unless it comes back the call is closed in a few minutes"
        }
        (UiLanguage::Tr, DemoNotSaved) => "Deneme araması: hiçbir dosyaya yazılmaz",
        (UiLanguage::En, DemoNotSaved) => "Demo call: nothing is written to your files",
        (UiLanguage::Tr, FileBusy) => "Dosya başka bir programda açık (Excel?); kapatıp yeniden deneyin",
        (UiLanguage::En, FileBusy) => "The file is open in another program (Excel?); close it and try again",
        (UiLanguage::Tr, FileLocked) => "Dosyayı şu an başka bir program kaydediyor; birazdan yeniden deneyin",
        (UiLanguage::En, FileLocked) => "Another program is saving the file right now; try again in a moment",
        (UiLanguage::Tr, FolderNotWritable) => "Veri klasörüne yazılamıyor (salt okunur ya da izin yok)",
        (UiLanguage::En, FolderNotWritable) => "The data folder cannot be written to (read-only or no permission)",
        (UiLanguage::Tr, CannotEncode) => {
            "Yazılan bir karakter (ör. emoji) bu dosyada saklanamıyor; o karakteri silip yeniden deneyin"
        }
        (UiLanguage::En, CannotEncode) => {
            "A character you typed (such as an emoji) cannot be stored in this file; remove it and try again"
        }
        (UiLanguage::Tr, CallsHeaderBroken) => {
            "calls.csv dosyasının ilk satırında Muhatap'ın sütunlarından biri (ör. time, number) yok; dosyayı düzeltin"
        }
        (UiLanguage::En, CallsHeaderBroken) => {
            "The first line of calls.csv lacks one of Muhatap's columns (such as time, number); fix the file"
        }
        (UiLanguage::Tr, SomethingWrong) => "bir sorun çıktı; ayrıntı günlükte",
        (UiLanguage::En, SomethingWrong) => "something went wrong; the details are in the log",
        (UiLanguage::Tr, ColumnNotMapped) => "kişi listesinde bunun için sütun eşlenmemiş (config.toml'da [contacts])",
        (UiLanguage::En, ColumnNotMapped) => {
            "the contact list has no column mapped for this (set [contacts] in config.toml)"
        }
        (UiLanguage::Tr, NeedsDate) => "Bu sonuç için sonraki arama tarihi gerekli; tarihi girip yeniden kaydedin",
        (UiLanguage::En, NeedsDate) => "This outcome needs a next call date; enter one and save again",
        (UiLanguage::Tr, ColumnNotInFile) => {
            "Ayarlarda adı geçen bir sütun kişi listesinde yok; Ayarlar > Kişi listesi bölümünden sütunu seçin"
        }
        (UiLanguage::En, ColumnNotInFile) => {
            "A column named in the settings is not in the contact list; choose it in Settings > Contact list"
        }
        (UiLanguage::Tr, ManyRowsMatch) => {
            "Kişi listesinde bu kişiye uyan birden çok satır var; fazla satırı silin ya da düzeltin"
        }
        (UiLanguage::En, ManyRowsMatch) => {
            "More than one row of the contact list matches this contact; remove or fix the extra row"
        }
        (UiLanguage::Tr, CallsWaiting) => {
            "Not yazılmadan kapanan bazı aramalar calls.csv dosyasına henüz yazılamadı; sorun giderilince kendiliğinden \
             yazılacak"
        }
        (UiLanguage::En, CallsWaiting) => {
            "Some calls closed without a note are not in calls.csv yet; they are written as soon as the problem is solved"
        }
        (UiLanguage::Tr, CallsSetAside) => {
            "Bazı aramalar calls.csv dosyasına yazılamadığı için calls.unsaved.csv dosyasında duruyor; sorunu \
             giderip satırları elle calls.csv dosyasına taşıyın, sonra calls.unsaved.csv dosyasını silin"
        }
        (UiLanguage::En, CallsSetAside) => {
            "Some calls could not be written to calls.csv and are kept in calls.unsaved.csv; fix the problem, move \
             the rows into calls.csv by hand, then delete calls.unsaved.csv"
        }
        (UiLanguage::Tr, PersonalUnreadable) => {
            "Kişisel numaralar listesi (personal.csv) okunamadı; okunana kadar hiçbir arama yazıya dökülmez"
        }
        (UiLanguage::En, PersonalUnreadable) => {
            "The personal numbers list (personal.csv) cannot be read; no call is transcribed until it can"
        }
        (UiLanguage::Tr, ColumnsMissing) => "Kişi dosyasında ayarlarda adı geçen sütunlar yok",
        (UiLanguage::En, ColumnsMissing) => "The contacts file lacks columns named in the settings",
        (UiLanguage::Tr, Saved) => "Kaydedildi",
        (UiLanguage::En, Saved) => "Saved",
        (UiLanguage::Tr, CallLogged) => "Arama kaydedildi",
        (UiLanguage::En, CallLogged) => "Call logged",
        (UiLanguage::Tr, AlreadyInContacts) => "Numara zaten kişilerde, değiştirilmedi",
        (UiLanguage::Tr, ListChanged) => "Liste değişti; kişiyi yeniden seç",
        (UiLanguage::En, ListChanged) => "The list changed; select the contact again",
        (UiLanguage::Tr, CallLoggedNoContact) => "Arama kaydedildi ama kişiye yazılamadı",
        (UiLanguage::En, CallLoggedNoContact) => "Call logged, but the contact could not be updated",
        (UiLanguage::En, AlreadyInContacts) => "The number is already in the contacts; left unchanged",
        (UiLanguage::Tr, WhatsAppOpened) => "WhatsApp açıldı",
        (UiLanguage::En, WhatsAppOpened) => "WhatsApp opened",
        (UiLanguage::Tr, WhatsAppOpenedOnPhone) => "WhatsApp sohbeti telefonda açıldı",
        (UiLanguage::En, WhatsAppOpenedOnPhone) => "The WhatsApp chat opened on the phone",
        (UiLanguage::Tr, WhatsAppOpenedFind) => {
            "WhatsApp açıldı. Numara gizli olduğu için sohbeti WhatsApp'ta adıyla arayın (ad panoya kopyalandı)"
        }
        (UiLanguage::En, WhatsAppOpenedFind) => {
            "WhatsApp opened. The number is hidden, so search for the chat by name there (the name is copied)"
        }
        (UiLanguage::Tr, Dialling) => "Telefon arıyor…",
        (UiLanguage::En, Dialling) => "The phone is dialling…",
        (UiLanguage::Tr, DialFilled) => "Numara telefonun çeviricisine yazıldı",
        (UiLanguage::En, DialFilled) => "The number is in the phone's dialler",
        (UiLanguage::Tr, DialOff) => "Bilgisayardan arama kapalı (Ayarlar > Telefon); numarayı telefondan çevirin",
        (UiLanguage::En, DialOff) => "Dialling from the computer is off (Settings > Phone); dial from the phone",
        (UiLanguage::Tr, DialBusy) => "Şu an çalan ya da süren bir görüşme var",
        (UiLanguage::En, DialBusy) => "A call is ringing or in progress",
        (UiLanguage::Tr, DialNoPhone) => "Telefon bağlı değil; numarayı telefondan çevirin",
        (UiLanguage::En, DialNoPhone) => "No phone connected; dial from the phone",
        (UiLanguage::Tr, DialFailed) => "Telefon aramayı başlatamadı",
        (UiLanguage::En, DialFailed) => "The phone could not start the call",
        (UiLanguage::Tr, CallFixed) => "Arama kaydı düzeltildi",
        (UiLanguage::En, CallFixed) => "Call record corrected",
        (UiLanguage::Tr, CallRemoved) => "Arama kaydı silindi; kişinin durumu ve tarihi değişmedi",
        (UiLanguage::En, CallRemoved) => "Call record removed; the contact's status and date are unchanged",
        (UiLanguage::Tr, CallFixedNoContact) => "Kayıt düzeltildi ama kişinin tarihi yazılamadı",
        (UiLanguage::En, CallFixedNoContact) => "The record was corrected but the contact's date could not be written",
        (UiLanguage::Tr, CallChanged) => "Arama kaydı bu arada değişmiş; kişiyi yeniden seçin",
        (UiLanguage::En, CallChanged) => "The call record changed meanwhile; select the contact again",
    }
}

/// Why a save on a card failed, read back from the card's message. The core writes such a message as the
/// `SaveFailed` text, a colon and the plain reason; the card shows its own sentence for each reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFailure {
    /// No plain reason is known (the details are in the log).
    Other,
    /// The file is open in another program (Excel): close it and save again.
    FileBusy,
    /// Another program is saving the file right now: save again in a moment.
    FileLocked,
    /// The data folder cannot be written to.
    FolderNotWritable,
    /// A character cannot be stored in the file's encoding (Turkish ANSI).
    CannotEncode,
    /// `calls.csv`'s first line lacks a column every row needs.
    CallsHeaderBroken,
}

impl SaveFailure {
    /// The reasons with the text the core writes for each.
    const REASONS: [(Text, SaveFailure); 5] = [
        (Text::FileBusy, SaveFailure::FileBusy),
        (Text::FileLocked, SaveFailure::FileLocked),
        (Text::FolderNotWritable, SaveFailure::FolderNotWritable),
        (Text::CannotEncode, SaveFailure::CannotEncode),
        (Text::CallsHeaderBroken, SaveFailure::CallsHeaderBroken),
    ];

    /// The text the core writes for this reason (`None` for [`SaveFailure::Other`]).
    pub fn text(self, lang: UiLanguage) -> Option<&'static str> {
        Self::REASONS.iter().find(|(_, f)| *f == self).map(|(t, _)| text(lang, *t))
    }

    /// The card message the core writes for this failure: "Could not save", then the plain reason after a colon.
    pub fn message(self, lang: UiLanguage) -> String {
        let failed = text(lang, Text::SaveFailed);
        self.text(lang).map_or_else(|| failed.to_string(), |why| format!("{failed}: {why}"))
    }

    /// The failure a reason text names (`None` for a text that is no save failure's reason).
    pub(super) fn of(reason: Text) -> Option<Self> {
        Self::REASONS
            .iter()
            .find(|(t, _)| std::mem::discriminant(t) == std::mem::discriminant(&reason))
            .map(|(_, f)| *f)
    }
}

/// The save failure a card message reports, in either interface language (the language may have changed since the
/// message was written); `None` when the message is not a save failure.
pub fn save_failure(message: &str) -> Option<SaveFailure> {
    for lang in [UiLanguage::Tr, UiLanguage::En] {
        let Some(rest) = message.strip_prefix(text(lang, Text::SaveFailed)) else { continue };
        let reason = rest.trim_start_matches(':').trim_start();
        let found = SaveFailure::REASONS.iter().find(|(t, _)| reason.starts_with(text(lang, *t)));
        return Some(found.map_or(SaveFailure::Other, |(_, f)| *f));
    }
    None
}

/// Per-card bookkeeping that the UI does not need to see.
#[derive(Debug, Default)]
struct Meta {
    /// An Offhook was seen (or the call log says the call was answered): the call was connected.
    talked: bool,
    live_started: bool,
    /// The duration lookup is over (found, failed or not applicable).
    duration_checked: bool,
    after_call_requested: bool,
    /// The after-call worker reported back (done, busy, failed or postponed).
    after_call_finished: bool,
    /// Marked personal on this card: nothing is transcribed and no row is written.
    personal: bool,
    /// Not transcribed (on the personal list, or the list could not be read), but logged like any other call.
    quiet: bool,
    /// A second call that rang during an active call (call waiting). It never owns the live audio, the recording or
    /// the after-call job; the phone's call log tells whether it was answered.
    waiting: bool,
    /// Closed by the user or superseded while work was left: not shown, removed once [`CallMachine::finished`].
    hidden_at: Option<DateTime<Local>>,
    /// Kept on screen by a newer call only because it awaits its note ([`CallMachine::awaits_note`]), not because
    /// the user typed into it. When the call log then says nobody answered, it leaves the screen after all.
    kept_for_note: bool,
    /// The phone's event stream ended while this call was going on.
    connection_lost_at: Option<DateTime<Local>>,
    close_at: Option<DateTime<Local>>,
    /// Close at `close_at` even when the card is dirty.
    force_close: bool,
    /// The note form, kept until the row can be written.
    staged: Option<StagedNote>,
    /// The row must be (re)written: a new note, or the archive link appeared after the row was written.
    needs_save: bool,
    /// A [`Effect::SaveRecord`] is out and not answered yet.
    save_in_flight: bool,
    /// The `calls.csv` row this card wrote; a later save replaces it rather than adding another.
    saved_record: Option<CallRecord>,
}

#[derive(Debug)]
pub struct CallMachine {
    cfg: MachineConfig,
    cards: Vec<Card>,
    meta: HashMap<CardId, Meta>,
    /// The card of the call that is going on now (not yet ended).
    active: Option<CardId>,
    next_id: CardId,
}

fn parts<'a>(
    cards: &'a mut [Card],
    meta: &'a mut HashMap<CardId, Meta>,
    id: CardId,
) -> Option<(&'a mut Card, &'a mut Meta)> {
    let card = cards.iter_mut().find(|c| c.id == id)?;
    Some((card, meta.entry(id).or_default()))
}

/// Whether two numbers as different sources write them (`0532…`, `+90532…`, `532…`) are the same number.
fn same_number(a: &str, b: &str) -> bool {
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
    let (a, b) = (digits(a), digits(b));
    if a.len() < 7 || b.len() < 7 {
        return a == b;
    }
    let n = a.len().min(b.len()).min(10);
    a[a.len() - n..] == b[b.len() - n..]
}

impl CallMachine {
    pub fn new(cfg: MachineConfig) -> Self {
        Self { cfg, cards: Vec::new(), meta: HashMap::new(), active: None, next_id: 1 }
    }

    pub fn set_config(&mut self, cfg: MachineConfig) {
        self.cfg = cfg;
    }

    /// Every card the machine tracks, hidden ones included.
    pub fn cards(&self) -> &[Card] {
        &self.cards
    }

    /// The cards the UI shows: everything except cards that were closed while their call still had work left.
    pub fn visible_cards(&self) -> Vec<Card> {
        self.cards.iter().filter(|c| !self.is_hidden(c.id)).cloned().collect()
    }

    /// A call is ringing or going on, also behind a closed card (dialling must wait).
    pub fn busy(&self) -> bool {
        self.cards.iter().any(|c| c.phase != CallPhase::Ended)
    }

    pub fn card(&self, id: CardId) -> Option<&Card> {
        self.cards.iter().find(|c| c.id == id)
    }

    fn is_hidden(&self, id: CardId) -> bool {
        self.meta.get(&id).is_some_and(|m| m.hidden_at.is_some())
    }

    /// Marks cards created by a simulated call, before their effects run, so nothing of theirs reaches the user's
    /// files and the card can say it is a demo.
    pub fn mark_demo(&mut self, ids: &[CardId]) {
        for card in &mut self.cards {
            if ids.contains(&card.id) {
                card.demo = true;
            }
        }
    }

    /// Applies one event at time `now`.
    pub fn handle(&mut self, ev: Event, now: DateTime<Local>) -> Vec<Effect> {
        let mut fx = Vec::new();
        match ev {
            Event::Ringing { number, lookup } => self.ringing(number, lookup, now, &mut fx),
            Event::Offhook { number, lookup } => self.offhook(number, lookup, now, &mut fx),
            Event::Joined { call, lookup } => self.joined(call, lookup, now, &mut fx),
            Event::NumberPicked { card, number, lookup } => self.number_picked(card, number, lookup, &mut fx),
            Event::ConnectionLost => self.connection_lost(now),
            Event::Idle => {
                // The phone has no call left: the live call and any call-waiting card end.
                self.active = None;
                let open: Vec<CardId> =
                    self.cards.iter().filter(|c| c.phase != CallPhase::Ended).map(|c| c.id).collect();
                for id in open {
                    self.end_card(id, now, &mut fx);
                }
            }
            Event::Tick => self.tick(now, &mut fx),
            Event::DurationRead { card, duration } => self.duration_read(card, duration, now, &mut fx),
            Event::Live { card, event } => {
                if let Some(c) = self.cards.iter_mut().find(|c| c.id == card) {
                    apply_live(&mut c.live, event);
                }
            }
            Event::SetDirty { card, dirty } => {
                if let Some(c) = self.cards.iter_mut().find(|c| c.id == card) {
                    c.dirty = dirty;
                }
            }
            Event::Expand { card } => self.expand(card, &mut fx),
            Event::Close { card } => self.close(card, now, &mut fx),
            Event::ContactAdded { card, view } => {
                let msg = text(self.cfg.lang, Text::ContactAdded);
                if let Some(c) = self.cards.iter_mut().find(|c| c.id == card) {
                    c.contact = Some(view);
                    c.dirty = false;
                    c.message = Some(msg.to_string());
                }
                self.expand(card, &mut fx);
                self.maybe_after_call(card, &mut fx);
            }
            Event::MarkedPersonal { card } => self.marked_personal(card, now, &mut fx),
            Event::NoteStaged { card, note } => self.stage_note(card, note, &mut fx),
            Event::NoteSaved { card, record } => {
                let msg = text(self.cfg.lang, Text::NoteSaved);
                if let Some((c, meta)) = parts(&mut self.cards, &mut self.meta, card) {
                    c.note_saved = true;
                    c.saved_note = Some(StagedNote {
                        outcome: record.outcome.clone(),
                        note: record.note.clone(),
                        next_call: record.next_call.clone(),
                    });
                    c.message = Some(msg.to_string());
                    meta.saved_record = Some(record);
                    meta.save_in_flight = false;
                }
                // A newer note (or the archive link) may have arrived while this row was being written.
                self.maybe_save(card, &mut fx);
                self.finish_if_hidden(card, &mut fx);
            }
            Event::NoteSaveFailed { card, text } => {
                if let Some((c, meta)) = parts(&mut self.cards, &mut self.meta, card) {
                    c.message = Some(text);
                    meta.save_in_flight = false;
                    meta.needs_save = true;
                    // The user has to see that the note is not saved, so a hidden card comes back.
                    meta.hidden_at = None;
                }
            }
            Event::Message { card, text } => {
                if let Some(c) = self.cards.iter_mut().find(|c| c.id == card) {
                    c.message = Some(text);
                }
            }
            Event::Archive { card, folder } => {
                if let Some((c, meta)) = parts(&mut self.cards, &mut self.meta, card) {
                    c.archive = Some(folder.clone());
                    if let Some(note) = &meta.staged {
                        fx.push(Effect::ArchiveNote { folder, note: note.clone() });
                        // The row written before has no archive link yet.
                        meta.needs_save = true;
                    }
                }
                self.maybe_save(card, &mut fx);
                self.finish_if_hidden(card, &mut fx);
            }
            Event::Recording { card, path } => {
                if let Some(c) = self.cards.iter_mut().find(|c| c.id == card) {
                    c.recording = Some(path);
                }
            }
            Event::Transcript { card, status, path, summary } => {
                if let Some((c, meta)) = parts(&mut self.cards, &mut self.meta, card) {
                    c.transcript_status = status;
                    if path.is_some() {
                        c.transcript_path = path;
                    }
                    if summary.is_some() {
                        c.summary = summary;
                    }
                    meta.after_call_finished = true;
                }
                self.finish_if_hidden(card, &mut fx);
            }
        }
        fx
    }

    /// Closes every card (application exit) so unsaved calls still get a log record.
    pub fn shutdown(&mut self) -> Vec<Effect> {
        let mut fx = Vec::new();
        let ids: Vec<CardId> = self.cards.iter().map(|c| c.id).collect();
        for id in ids {
            self.remove(id, &mut fx);
        }
        self.active = None;
        fx
    }

    fn ringing(&mut self, number: String, lookup: Lookup, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        if lookup.personal && lookup.contact.is_none() {
            fx.push(Effect::Activity(Activity::who("act.personal_no_card", lookup.display_number, "")));
            return;
        }
        // A repeated RINGING for a call that is already ringing (the live one or a waiting one) changes nothing.
        let ringing = self.cards.iter().find(|c| c.phase == CallPhase::Ringing && c.number == number);
        if let Some(id) = ringing.map(|c| c.id) {
            self.reconnected(id);
            return;
        }
        // During an active call RINGING is call waiting. The live call keeps the audio, its recording and the IDLE
        // that ends it; the waiting caller gets a card of its own and the call log says whether it was answered.
        if self.active.is_some_and(|id| self.card(id).is_some_and(|c| c.phase == CallPhase::Active)) {
            let id = self.create_card(number, Direction::Incoming, CallPhase::Ringing, lookup, now, false);
            if let Some(m) = self.meta.get_mut(&id) {
                m.waiting = true;
            }
            fx.push(Effect::Activity(self.describe("act.call_waiting", id)));
            return;
        }
        let id = self.open_card(number, Direction::Incoming, CallPhase::Ringing, lookup, now, fx);
        fx.push(Effect::Activity(self.describe("act.incoming", id)));
    }

    fn offhook(&mut self, number: String, lookup: Lookup, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let live_card = self.active.filter(|id| self.card(*id).is_some_and(|c| c.phase != CallPhase::Ended));
        let waiting =
            self.cards.iter().any(|c| c.phase != CallPhase::Ended && self.meta.get(&c.id).is_some_and(|m| m.waiting));
        if let Some(id) = live_card
            && waiting
        {
            // With a call waiting the phone reports OFFHOOK again with the waiting caller's number, whether that call
            // was answered or rejected. The live card must not change: its recording belongs to the first call.
            self.reconnected(id);
            return;
        }
        let id = match live_card {
            Some(id) => {
                self.reconnected(id);
                if let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) {
                    if card.phase == CallPhase::Ringing {
                        card.phase = CallPhase::Active;
                        card.answered_at = Some(now);
                        if card.direction == Direction::Incoming {
                            card.reached = Some(true);
                        }
                    }
                    meta.talked = true;
                    // A hidden number whose real number shows up now.
                    if card.number.is_empty() && !number.is_empty() {
                        card.number = number;
                        card.display_number = lookup.display_number;
                        card.contact = lookup.contact;
                        card.compact = lookup.phone_book_name.is_some()
                            && !transcribes(self.cfg.contacts_only, card.contact.is_some(), false);
                        card.phone_book_name = lookup.phone_book_name;
                        card.recent_calls = lookup.recent_calls;
                        meta.quiet |= lookup.personal || lookup.personal_unknown;
                    }
                }
                id
            }
            None => {
                // OFFHOOK without a preceding RINGING: an outgoing call (the phone reports it at dial time).
                if lookup.personal && lookup.contact.is_none() {
                    fx.push(Effect::Activity(Activity::who("act.personal_no_card", lookup.display_number, "")));
                    return;
                }
                let id = self.open_card(number, Direction::Outgoing, CallPhase::Active, lookup, now, fx);
                if let Some((_, meta)) = parts(&mut self.cards, &mut self.meta, id) {
                    meta.talked = true;
                }
                fx.push(Effect::Activity(self.describe("act.outgoing", id)));
                id
            }
        };
        self.maybe_start_live(id, fx);
    }

    /// The phone connected during a call. While the card of that call is still open (the connection dropped and came
    /// back), it carries on as after an OFFHOOK. When the call tracker describes a different call (another number,
    /// or a start far from the card's), the old call ended during the gap: its card ends and a new one opens.
    /// Otherwise a card opens with what is known of the call; without a number it says so, and the user can pick the
    /// contact ([`Event::NumberPicked`]).
    fn joined(&mut self, call: JoinedCall, lookup: Lookup, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let live = self.active.filter(|id| self.card(*id).is_some_and(|c| c.phase != CallPhase::Ended));
        if let Some(id) = live {
            let different = call.direction.is_some()
                && self.card(id).is_some_and(|c| {
                    let other_number =
                        !call.number.is_empty() && !c.number.is_empty() && !same_number(&call.number, &c.number);
                    // A card opened by an earlier join without the tracker's note has the connect time as its start.
                    let other_start =
                        !c.direction_unknown && (call.started - c.started).abs() > JOINED_SAME_CALL_TOLERANCE;
                    other_number || other_start
                });
            if !different {
                self.offhook(call.number, lookup, now, fx);
                return;
            }
            self.active = None;
            self.end_card(id, now, fx);
        }
        if lookup.personal && lookup.contact.is_none() {
            fx.push(Effect::Activity(Activity::who("act.personal_no_card", lookup.display_number, "")));
            return;
        }
        // An unknown direction is handled like an outgoing call: only the call log tells whether anyone answered.
        let direction = call.direction.unwrap_or(Direction::Outgoing);
        let id = self.open_card(call.number, direction, CallPhase::Active, lookup, now, fx);
        if let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) {
            meta.talked = true;
            // The phone's clock may run a little ahead of the computer's.
            card.started = call.started.min(now);
            // An incoming call that rang without a number has a hidden number; otherwise the number was not readable.
            card.number_unknown = card.number.is_empty() && call.direction != Some(Direction::Incoming);
            card.direction_unknown = call.direction.is_none();
            if call.direction == Some(Direction::Incoming) {
                card.answered_at = Some(call.answered_at.unwrap_or(now).min(now));
                card.reached = Some(true);
            }
        }
        fx.push(Effect::Activity(self.describe("act.in_progress", id)));
        self.maybe_start_live(id, fx);
    }

    /// Fills a card whose number is unknown (hidden, or not readable) with the number the user picked. A call that
    /// already ended without a readable number waited for this: its duration is read now, then its after-call runs.
    fn number_picked(&mut self, id: CardId, number: String, lookup: Lookup, fx: &mut Vec<Effect>) {
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        if !card.number.is_empty() || number.is_empty() {
            return;
        }
        card.number = number;
        card.display_number = lookup.display_number;
        card.contact = lookup.contact;
        card.phone_book_name = lookup.phone_book_name;
        card.recent_calls = lookup.recent_calls;
        meta.quiet |= lookup.personal || lookup.personal_unknown;
        let was_unknown = std::mem::take(&mut card.number_unknown);
        // Picked by hand: the full card, also for a number that is only in the phone book.
        card.compact = false;
        if was_unknown && card.phase == CallPhase::Ended && !meta.duration_checked {
            fx.push(Effect::ReadDuration { card: id, number: card.number.clone(), since: card.started });
        }
        fx.push(Effect::Activity(self.describe("act.number_picked", id)));
        self.maybe_start_live(id, fx);
        self.maybe_after_call(id, fx);
        self.finish_if_hidden(id, fx);
    }

    /// Creates the card of a new call. Older cards are superseded first.
    fn open_card(
        &mut self,
        number: String,
        direction: Direction,
        phase: CallPhase,
        lookup: Lookup,
        now: DateTime<Local>,
        fx: &mut Vec<Effect>,
    ) -> CardId {
        self.supersede(now, fx);
        self.create_card(number, direction, phase, lookup, now, true)
    }

    /// Adds a card; `active` makes it the card of the call going on now.
    fn create_card(
        &mut self,
        number: String,
        direction: Direction,
        phase: CallPhase,
        lookup: Lookup,
        now: DateTime<Local>,
        active: bool,
    ) -> CardId {
        let id = self.next_id;
        self.next_id += 1;
        // A number only in the phone book gets the small card that closes by itself, unless its call is transcribed.
        let compact =
            lookup.phone_book_name.is_some() && !transcribes(self.cfg.contacts_only, lookup.contact.is_some(), false);
        self.cards.push(Card {
            id,
            number,
            display_number: lookup.display_number,
            number_unknown: false,
            direction,
            direction_unknown: false,
            started: now,
            phase,
            answered_at: None,
            ended_at: None,
            duration_sec: None,
            reached: None,
            contact: lookup.contact,
            phone_book_name: lookup.phone_book_name,
            recent_calls: lookup.recent_calls,
            compact,
            dirty: false,
            note_saved: false,
            saved_note: None,
            live: LiveView::default(),
            transcript_status: String::new(),
            transcript_path: None,
            archive: None,
            recording: None,
            summary: None,
            message: None,
            demo: false,
        });
        self.meta.insert(id, Meta { quiet: lookup.personal || lookup.personal_unknown, ..Meta::default() });
        if active {
            self.active = Some(id);
        }
        id
    }

    /// A new call ends every older call still open. An older card stays on screen when the user still has something
    /// to do on it: a dirty card, and the card of a finished conversation whose note is not given yet
    /// ([`Self::awaits_note`]). The user must be able to fill in a finished conversation's card after the next call
    /// started; hiding it would write its row without a note. Every other card (a missed call, a compact card, one
    /// marked personal or whose note was saved) leaves the screen, but stays in the machine until its duration,
    /// archive link and note are written (a quick next call must not lose them). A card kept only for its note
    /// leaves later if the call log says nobody answered ([`Self::duration_read`]), so a row of unanswered outgoing
    /// calls dialled one after the other does not pile up.
    fn supersede(&mut self, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        self.active = None;
        let ids: Vec<CardId> = self.cards.iter().map(|c| c.id).collect();
        for id in ids {
            self.end_card(id, now, fx);
            // Ending it may have removed a card that was already hidden and had nothing left to do.
            if self.card(id).is_none_or(|c| c.dirty) {
                continue;
            }
            if self.awaits_note(id) {
                if let Some(m) = self.meta.get_mut(&id) {
                    m.kept_for_note = true;
                }
                continue;
            }
            self.hide(id, now);
            self.finish_if_hidden(id, fx);
        }
    }

    /// The card's call ended and the user has not given its note yet, on a card that takes one: full (not compact),
    /// not marked personal, still on screen, no note staged, and its call was a conversation or may have been one.
    /// After [`Self::end_card`] only a call nobody can have answered (it rang and stopped) is `reached == Some(false)`
    /// at once; an outgoing call, an answered or rejected waiting call and a call whose phone went away stay unknown
    /// until the call log is read, and keep their card meanwhile.
    fn awaits_note(&self, id: CardId) -> bool {
        let (Some(card), Some(meta)) = (self.card(id), self.meta.get(&id)) else { return false };
        !card.compact
            && !meta.personal
            && meta.hidden_at.is_none()
            && meta.staged.is_none()
            && card.reached != Some(false)
    }

    fn end_card(&mut self, id: CardId, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        if card.phase == CallPhase::Ended {
            return;
        }
        card.phase = CallPhase::Ended;
        card.ended_at = Some(now);
        // A call-waiting card, or a ringing card whose phone went away, may have been answered without us seeing it:
        // the call log decides. A plain ringing card that ends was missed.
        if meta.talked || meta.waiting || meta.connection_lost_at.is_some() {
            if card.number.is_empty() {
                // A hidden number cannot be looked up. A number that could not be read waits for the user's pick
                // (archiving it under no number would make the next sweep archive the same call again), unless the
                // user already closed the card.
                if !card.number_unknown || meta.hidden_at.is_some() {
                    meta.duration_checked = true;
                }
            } else {
                fx.push(Effect::ReadDuration { card: id, number: card.number.clone(), since: card.started });
            }
        } else {
            card.reached = Some(false);
            card.duration_sec = Some(0);
            meta.duration_checked = true;
        }
        meta.connection_lost_at = None;
        if meta.live_started {
            fx.push(Effect::StopLive { card: id, delay: LIVE_STOP_DELAY });
        }
        if card.compact {
            meta.close_at = Some(now + COMPACT_CLOSE_AFTER);
        }
        fx.push(Effect::Activity(self.describe("act.call_ended", id)));
        self.maybe_after_call(id, fx);
        self.maybe_save(id, fx);
        self.finish_if_hidden(id, fx);
    }

    fn duration_read(&mut self, id: CardId, duration: Option<u32>, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        meta.duration_checked = true;
        if let Some(d) = duration {
            card.duration_sec = Some(d);
            // Outgoing calls report OFFHOOK at dial time, and a waiting or connection-lost incoming call was never
            // seen answered: only the duration says whether anyone answered.
            if card.direction == Direction::Outgoing || card.answered_at.is_none() {
                card.reached = Some(d > 0);
                if d > 0 && !meta.waiting {
                    meta.talked = true;
                }
            }
        }
        // Kept on screen by a newer call only for its note, but nobody answered: it leaves as a missed call would.
        let not_answered = meta.kept_for_note && card.reached == Some(false) && !card.dirty;
        let key = match duration {
            Some(_) if card.reached == Some(false) => "act.not_answered",
            Some(_) => "act.duration",
            None => "act.duration_unknown",
        };
        let mut line = self.describe(key, id);
        line.detail = duration.map(|d| d.to_string()).unwrap_or_default();
        fx.push(Effect::Activity(line));
        self.maybe_after_call(id, fx);
        self.maybe_save(id, fx);
        if not_answered {
            self.hide(id, now);
        }
        self.finish_if_hidden(id, fx);
    }

    fn maybe_start_live(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        let cfg = &self.cfg;
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        if !(cfg.transcription && cfg.live)
            || card.phase != CallPhase::Active
            || card.compact
            || meta.live_started
            || meta.waiting
            || !transcribes(cfg.contacts_only, card.contact.is_some(), meta.personal || meta.quiet)
        {
            return;
        }
        meta.live_started = true;
        card.live.running = true;
        card.live.status = text(cfg.lang, Text::Preparing).to_string();
        fx.push(Effect::StartLive { card: id });
    }

    fn maybe_after_call(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        let cfg = &self.cfg;
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        if meta.after_call_requested
            || meta.waiting
            || !meta.talked
            || !meta.duration_checked
            || card.phase != CallPhase::Ended
            || card.reached == Some(false)
            || card.compact
            || !(cfg.transcription && cfg.after_call)
            || !transcribes(cfg.contacts_only, card.contact.is_some(), meta.personal || meta.quiet)
        {
            return;
        }
        meta.after_call_requested = true;
        card.transcript_status = text(cfg.lang, Text::WaitingRecording).to_string();
        let name =
            card.contact.as_ref().map(|c| c.name.clone()).or_else(|| card.phone_book_name.clone()).unwrap_or_default();
        fx.push(Effect::AfterCall(AfterCallJob {
            card: id,
            number: card.number.clone(),
            name,
            direction: card.direction,
            started: card.started,
            duration_sec: card.duration_sec,
            answered_at: card.answered_at,
            ended_at: card.ended_at,
            reached: card.reached,
        }));
    }

    fn stage_note(&mut self, id: CardId, note: StagedNote, fx: &mut Vec<Effect>) {
        let msg = text(self.cfg.lang, Text::NoteStaged);
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        if meta.personal {
            return;
        }
        meta.staged = Some(note);
        meta.needs_save = true;
        card.dirty = false;
        card.message = Some(msg.to_string());
        self.maybe_save(id, fx);
    }

    /// Writes the staged note once the call has ended and its duration is known.
    fn maybe_save(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        let Some(note) = meta.staged.clone() else { return };
        if !meta.needs_save || meta.save_in_flight || card.phase != CallPhase::Ended || !meta.duration_checked {
            return;
        }
        meta.needs_save = false;
        meta.save_in_flight = true;
        fx.push(Effect::SaveRecord { card: Box::new(card.clone()), note, previous: meta.saved_record.clone() });
    }

    fn expand(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        if let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) {
            card.compact = false;
            if !meta.force_close {
                meta.close_at = None;
            }
        }
        self.maybe_start_live(id, fx);
    }

    fn marked_personal(&mut self, id: CardId, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let msg = text(self.cfg.lang, Text::MarkedPersonal);
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        meta.personal = true;
        meta.staged = None;
        meta.needs_save = false;
        meta.close_at = Some(now + PERSONAL_CLOSE_AFTER);
        meta.force_close = true;
        card.dirty = false;
        card.message = Some(msg.to_string());
        if meta.live_started {
            card.live.running = false;
            fx.push(Effect::StopLive { card: id, delay: Duration::ZERO });
        }
        fx.push(Effect::Activity(Activity::who("act.marked_personal", card.display_number.clone(), "")));
    }

    /// Nothing of the card's call is left to do: it ended, its duration is known (or cannot be), the after-call job
    /// linked the archive or gave up, and its note is written.
    fn finished(&self, id: CardId) -> bool {
        let (Some(card), Some(meta)) = (self.card(id), self.meta.get(&id)) else { return false };
        if card.phase != CallPhase::Ended {
            return false;
        }
        if meta.personal {
            return true;
        }
        meta.duration_checked
            && (!meta.after_call_requested || meta.after_call_finished || card.archive.is_some())
            && !meta.save_in_flight
            && !meta.needs_save
    }

    fn hide(&mut self, id: CardId, now: DateTime<Local>) {
        if let Some(m) = self.meta.get_mut(&id) {
            m.hidden_at.get_or_insert(now);
        }
    }

    /// The user closed the card. It goes at once when its call is finished, otherwise it is only hidden.
    fn close(&mut self, id: CardId, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id) else { return };
        // A call that ended without a readable number waited for the pick; the user gave up on that.
        let unpicked = card.phase == CallPhase::Ended && card.number_unknown && !meta.duration_checked;
        if unpicked {
            meta.duration_checked = true;
            self.maybe_after_call(id, fx);
        }
        self.hide(id, now);
        // A note whose save failed is tried again (the user closing the card is the next chance).
        self.maybe_save(id, fx);
        self.finish_if_hidden(id, fx);
    }

    fn finish_if_hidden(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        if self.is_hidden(id) && self.finished(id) {
            self.remove(id, fx);
        }
    }

    /// Removes the card for good and writes its row if nothing did yet.
    fn remove(&mut self, id: CardId, fx: &mut Vec<Effect>) {
        let Some(idx) = self.cards.iter().position(|c| c.id == id) else { return };
        let card = self.cards.remove(idx);
        let meta = self.meta.remove(&id).unwrap_or_default();
        if self.active == Some(id) {
            self.active = None;
        }
        if meta.live_started {
            fx.push(Effect::StopLive { card: id, delay: Duration::ZERO });
        }
        if meta.personal {
            return;
        }
        match meta.staged {
            // The note is not written in its latest form (the call never got its duration, or the save failed).
            Some(note) if meta.needs_save || (meta.saved_record.is_none() && !meta.save_in_flight) => {
                fx.push(Effect::SaveRecord { card: Box::new(card), note, previous: meta.saved_record });
            }
            Some(_) => {}
            None => fx.push(Effect::LogUnsaved(Box::new(card))),
        }
    }

    fn tick(&mut self, now: DateTime<Local>, fx: &mut Vec<Effect>) {
        if let Some(id) = self.active
            && self
                .meta
                .get(&id)
                .and_then(|m| m.connection_lost_at)
                .is_some_and(|at| now - at >= CONNECTION_LOST_END_AFTER)
        {
            self.active = None;
            self.end_card(id, now, fx);
        }
        // A closed card of a call that is still going on keeps tracking it: its clock starts when the call ends.
        let stale: Vec<CardId> = self
            .cards
            .iter()
            .filter(|c| {
                let Some(hidden) = self.meta.get(&c.id).and_then(|m| m.hidden_at) else { return false };
                c.phase == CallPhase::Ended && now - hidden.max(c.ended_at.unwrap_or(hidden)) >= HIDDEN_MAX
            })
            .map(|c| c.id)
            .collect();
        for id in stale {
            self.remove(id, fx);
        }
        let due: Vec<CardId> = self
            .cards
            .iter()
            .filter(|c| {
                self.meta
                    .get(&c.id)
                    .is_some_and(|m| m.close_at.is_some_and(|t| t <= now) && (m.force_close || !c.dirty))
            })
            .map(|c| c.id)
            .collect();
        for id in due {
            self.close(id, now, fx);
        }
    }

    /// An activity line about card `id`: its display number and the name it is known by.
    fn describe(&self, key: &'static str, id: CardId) -> Activity {
        self.card(id).map_or_else(
            || Activity::new(key),
            |c| {
                let who = c.contact.as_ref().map(|v| v.name.as_str()).or(c.phone_book_name.as_deref()).unwrap_or("");
                Activity::who(key, c.display_number.clone(), who)
            },
        )
    }

    fn connection_lost(&mut self, now: DateTime<Local>) {
        let msg = text(self.cfg.lang, Text::ConnectionLost);
        if let Some(id) = self.active
            && let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id)
            && card.phase != CallPhase::Ended
        {
            meta.connection_lost_at.get_or_insert(now);
            card.message = Some(msg.to_string());
        }
    }

    /// The phone is back and still reports the call of card `id`.
    fn reconnected(&mut self, id: CardId) {
        let msg = text(self.cfg.lang, Text::ConnectionLost);
        if let Some((card, meta)) = parts(&mut self.cards, &mut self.meta, id)
            && meta.connection_lost_at.take().is_some()
            && card.message.as_deref() == Some(msg)
        {
            card.message = None;
        }
    }
}

fn apply_live(live: &mut LiveView, ev: LiveEvent) {
    match ev {
        LiveEvent::Status(s) => live.status = s,
        LiveEvent::Line { speaker, text, .. } => live.lines.push((speaker, text)),
        LiveEvent::Finished => live.running = false,
    }
}

/// The call-log record for `card`. `number` is the E.164 form (computed by the caller).
pub fn record_for(card: &Card, number: String, outcome: &str, note: &str, next_call: &str) -> CallRecord {
    let name =
        card.contact.as_ref().map(|c| c.name.clone()).or_else(|| card.phone_book_name.clone()).unwrap_or_default();
    CallRecord {
        time: card.started.format("%Y-%m-%d %H:%M").to_string(),
        number,
        name,
        direction: card.direction,
        duration_sec: card.duration_sec,
        reached: card.reached,
        outcome: outcome.to_string(),
        note: note.to_string(),
        next_call: next_call.to_string(),
        archive: String::new(),
        channel: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stt::Speaker;
    use chrono::TimeZone;

    const NUM: &str = "+905321234567";

    fn t0() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 25, 10, 0, 0).unwrap()
    }

    fn at(secs: i64) -> DateTime<Local> {
        t0() + TimeDelta::seconds(secs)
    }

    fn machine() -> CallMachine {
        CallMachine::new(MachineConfig::default())
    }

    fn known() -> Lookup {
        Lookup {
            contact: Some(ContactView { name: "Ayşe".into(), ..Default::default() }),
            display_number: "0532 123 45 67".into(),
            ..Default::default()
        }
    }

    fn unknown() -> Lookup {
        Lookup { display_number: "0532 123 45 67".into(), ..Default::default() }
    }

    fn ring(m: &mut CallMachine, l: Lookup, now: DateTime<Local>) -> Vec<Effect> {
        m.handle(Event::Ringing { number: NUM.into(), lookup: l }, now)
    }

    fn offhook(m: &mut CallMachine, l: Lookup, now: DateTime<Local>) -> Vec<Effect> {
        m.handle(Event::Offhook { number: NUM.into(), lookup: l }, now)
    }

    fn has(fx: &[Effect], pred: impl Fn(&Effect) -> bool) -> bool {
        fx.iter().any(pred)
    }

    #[test]
    fn incoming_answered() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        assert_eq!(m.cards()[0].phase, CallPhase::Ringing);
        assert_eq!(m.cards()[0].direction, Direction::Incoming);
        assert_eq!(m.cards()[0].reached, None);

        let fx = offhook(&mut m, known(), at(3));
        let c = &m.cards()[0];
        assert_eq!(c.phase, CallPhase::Active);
        assert_eq!(c.answered_at, Some(at(3)));
        assert_eq!(c.reached, Some(true));
        assert!(c.live.running);
        assert!(has(&fx, |e| matches!(e, Effect::StartLive { card: 1 })));

        let fx = m.handle(Event::Idle, at(60));
        assert_eq!(m.cards()[0].phase, CallPhase::Ended);
        assert_eq!(m.cards()[0].ended_at, Some(at(60)));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })));
        assert!(has(&fx, |e| matches!(e, Effect::StopLive { card: 1, .. })));
        // The duration is not known yet: no after-call job before the lookup.
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));

        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(55) }, at(63));
        assert_eq!(m.cards()[0].duration_sec, Some(55));
        assert_eq!(m.cards()[0].reached, Some(true));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.name == "Ayşe" && j.duration_sec == Some(55))));
        // Only once.
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(55) }, at(64));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
    }

    #[test]
    fn incoming_missed() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        let fx = m.handle(Event::Idle, at(20));
        let c = &m.cards()[0];
        assert_eq!(c.phase, CallPhase::Ended);
        assert_eq!(c.reached, Some(false));
        assert_eq!(c.duration_sec, Some(0));
        assert!(!has(&fx, |e| matches!(
            e,
            Effect::ReadDuration { .. } | Effect::AfterCall(_) | Effect::StopLive { .. }
        )));
    }

    #[test]
    fn outgoing_without_ringing_reached() {
        let mut m = machine();
        let fx = offhook(&mut m, known(), at(0));
        let c = &m.cards()[0];
        assert_eq!(c.direction, Direction::Outgoing);
        assert_eq!(c.phase, CallPhase::Active);
        assert_eq!(c.reached, None, "the call log decides, not the OFFHOOK");
        assert!(has(&fx, |e| matches!(e, Effect::StartLive { .. })));

        m.handle(Event::Idle, at(40));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(31) }, at(42));
        assert_eq!(m.cards()[0].reached, Some(true));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(_))));
    }

    #[test]
    fn outgoing_not_reached_has_no_after_call() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(25));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(0) }, at(27));
        assert_eq!(m.cards()[0].reached, Some(false));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
    }

    #[test]
    fn outgoing_duration_not_found_stays_unknown() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(25));
        m.handle(Event::DurationRead { card: 1, duration: None }, at(27));
        assert_eq!(m.cards()[0].reached, None);
        assert_eq!(m.cards()[0].duration_sec, None);
    }

    #[test]
    fn personal_number_is_ignored_unless_contact() {
        let mut m = machine();
        let personal = Lookup { personal: true, ..unknown() };
        let fx = ring(&mut m, personal.clone(), at(0));
        assert!(m.cards().is_empty());
        assert!(has(&fx, |e| matches!(e, Effect::Activity(_))));
        // The phone then reports OFFHOOK for the same call: still no card, no live transcript.
        let fx = offhook(&mut m, personal.clone(), at(3));
        assert!(m.cards().is_empty());
        assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })));
        assert!(m.handle(Event::Idle, at(9)).is_empty());
        // A personal number that is also in the contacts still gets a card.
        ring(&mut m, Lookup { personal: true, ..known() }, at(20));
        assert_eq!(m.cards().len(), 1);
    }

    #[test]
    fn marking_personal_stops_everything_and_closes_without_log() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        let fx = m.handle(Event::MarkedPersonal { card: 1 }, at(5));
        assert!(has(&fx, |e| matches!(e, Effect::StopLive { delay, .. } if delay.is_zero())));
        assert!(m.cards()[0].message.is_some());
        m.handle(Event::Idle, at(6));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(5) }, at(8));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))), "no transcription for personal numbers");
        let fx = m.handle(Event::Tick, at(8));
        assert!(m.cards().is_empty());
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
    }

    /// The old default: only numbers in the contacts are transcribed.
    fn contacts_only() -> CallMachine {
        CallMachine::new(MachineConfig { contacts_only: true, ..Default::default() })
    }

    fn phone_book() -> Lookup {
        Lookup { phone_book_name: Some("Mehmet Usta".into()), ..unknown() }
    }

    /// Ends the call of card 1 after 25 s of talk; returns the effects of reading its duration.
    fn end_call(m: &mut CallMachine) -> Vec<Effect> {
        m.handle(Event::Idle, at(30));
        m.handle(Event::DurationRead { card: 1, duration: Some(25) }, at(32))
    }

    #[test]
    fn the_transcription_rule() {
        // (contacts_only, contact, personal)
        assert!(transcribes(false, false, false), "a number only in the phone book, unknown or hidden");
        assert!(transcribes(false, true, false));
        assert!(!transcribes(false, false, true), "personal");
        assert!(transcribes(true, true, false));
        assert!(!transcribes(true, false, false), "contacts_only: not in the contacts");
        assert!(!transcribes(true, true, true), "personal wins; a personal contact still gets its card");
        assert!(!transcribes(false, true, true));
    }

    #[test]
    fn by_default_every_call_but_personal_numbers_is_transcribed() {
        for (who, lookup) in [("contact", known()), ("phone book", phone_book()), ("unknown", unknown())] {
            let mut m = machine();
            ring(&mut m, lookup.clone(), at(0));
            assert!(!m.cards()[0].compact, "{who}: the full card, where the text flows");
            let fx = offhook(&mut m, lookup, at(2));
            assert!(has(&fx, |e| matches!(e, Effect::StartLive { card: 1 })), "{who}: live");
            assert!(has(&end_call(&mut m), |e| matches!(e, Effect::AfterCall(_))), "{who}: after the call");
        }
        // A number marked personal opens no card: nothing is transcribed.
        let mut m = machine();
        let personal = Lookup { personal: true, ..phone_book() };
        ring(&mut m, personal.clone(), at(0));
        let fx = offhook(&mut m, personal, at(2));
        assert!(m.cards().is_empty() && !has(&fx, |e| matches!(e, Effect::StartLive { .. })));
        // Marked personal during the call: no transcript after it either.
        let mut m = machine();
        offhook(&mut m, unknown(), at(0));
        m.handle(Event::MarkedPersonal { card: 1 }, at(5));
        assert!(!has(&end_call(&mut m), |e| matches!(e, Effect::AfterCall(_))));
    }

    #[test]
    fn contacts_only_transcribes_only_numbers_in_the_contacts() {
        let mut m = contacts_only();
        let fx = offhook(&mut m, known(), at(0));
        assert!(has(&fx, |e| matches!(e, Effect::StartLive { card: 1 })));
        assert!(has(&end_call(&mut m), |e| matches!(e, Effect::AfterCall(_))));
        for (who, lookup) in [("phone book", phone_book()), ("unknown", unknown())] {
            let mut m = contacts_only();
            let fx = offhook(&mut m, lookup, at(0));
            assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })), "{who}: no live text");
            assert!(!has(&end_call(&mut m), |e| matches!(e, Effect::AfterCall(_))), "{who}: no after-call");
        }
    }

    #[test]
    fn compact_card_for_phone_book_entries_with_contacts_only() {
        let mut m = contacts_only();
        ring(&mut m, phone_book(), at(0));
        assert!(m.cards()[0].compact);
        let fx = offhook(&mut m, phone_book(), at(2));
        assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })), "compact cards are not transcribed live");
        m.handle(Event::Idle, at(30));
        m.handle(Event::DurationRead { card: 1, duration: Some(25) }, at(31));
        m.handle(Event::Tick, at(37));
        assert_eq!(m.cards().len(), 1, "closes 8 s after the end, not before");
        let fx = m.handle(Event::Tick, at(38));
        assert!(m.cards().is_empty());
        assert!(has(
            &fx,
            |e| matches!(e, Effect::LogUnsaved(c) if c.phone_book_name.as_deref() == Some("Mehmet Usta"))
        ));
    }

    #[test]
    fn with_contacts_only_a_phone_book_call_is_transcribed_once_added_as_contact() {
        let mut m = contacts_only();
        ring(&mut m, phone_book(), at(0));
        offhook(&mut m, phone_book(), at(2));
        assert!(!has(&end_call(&mut m), |e| matches!(e, Effect::AfterCall(_))));
        let view = ContactView { name: "Mehmet Usta".into(), ..ContactView::default() };
        let fx = m.handle(Event::ContactAdded { card: 1, view }, at(33));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.reached == Some(true))));
    }

    #[test]
    fn expanded_compact_card_stays_and_adding_the_contact_starts_live() {
        let mut m = contacts_only();
        ring(&mut m, phone_book(), at(0));
        offhook(&mut m, phone_book(), at(2));
        m.handle(Event::SetDirty { card: 1, dirty: true }, at(3));
        let fx = m.handle(Event::Expand { card: 1 }, at(4));
        assert!(!m.cards()[0].compact);
        assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })), "not in the contacts yet");
        let view = ContactView { name: "Mehmet Usta".into(), ..ContactView::default() };
        let fx = m.handle(Event::ContactAdded { card: 1, view }, at(5));
        assert!(has(&fx, |e| matches!(e, Effect::StartLive { card: 1 })));
        m.handle(Event::Idle, at(30));
        m.handle(Event::Tick, at(100));
        assert_eq!(m.cards().len(), 1);
    }

    #[test]
    fn dirty_compact_card_is_not_auto_closed() {
        let mut m = contacts_only();
        ring(&mut m, phone_book(), at(0));
        offhook(&mut m, phone_book(), at(2));
        m.handle(Event::Idle, at(30));
        m.handle(Event::SetDirty { card: 1, dirty: true }, at(31));
        m.handle(Event::Tick, at(100));
        assert_eq!(m.cards().len(), 1);
    }

    #[test]
    fn new_call_hides_clean_cards_but_keeps_dirty_ones() {
        let mut m = contacts_only();
        // Card 1: dirty, ended.
        offhook(&mut m, known(), at(0));
        m.handle(Event::SetDirty { card: 1, dirty: true }, at(1));
        m.handle(Event::Idle, at(10));
        // Card 2: a compact card (the phone book only), clean, ended; card 1 survives its arrival because it is dirty.
        ring(&mut m, phone_book(), at(20));
        offhook(&mut m, phone_book(), at(21));
        m.handle(Event::Idle, at(30));
        assert_eq!(m.cards().len(), 2);
        // A third call arrives.
        ring(&mut m, known(), at(40));
        assert_eq!(shown(&m), vec![1, 3], "the clean card left, the dirty one stayed");
        // Card 2 still waits for its duration before it is logged (4.3: back-to-back calls keep it).
        assert!(m.card(2).is_some());
        let fx = m.handle(Event::DurationRead { card: 2, duration: Some(9) }, at(41));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.id == 2 && c.duration_sec == Some(9))));
        assert!(m.card(2).is_none());
    }

    /// The ids of the cards the UI shows, oldest first.
    fn shown(m: &CallMachine) -> Vec<CardId> {
        m.visible_cards().iter().map(|c| c.id).collect()
    }

    fn dial_other(m: &mut CallMachine, now: DateTime<Local>) -> Vec<Effect> {
        let lookup = Lookup { display_number: "0555 000 00 02".into(), ..Default::default() };
        m.handle(Event::Offhook { number: OTHER.into(), lookup }, now)
    }

    /// The user's report: a call ended, its details were not entered yet, and the next call took its card away. The
    /// card of a finished conversation stays until its note is written or the user closes it.
    #[test]
    fn a_finished_conversation_keeps_its_card_when_the_next_call_comes() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(2));
        end_call(&mut m);
        let fx = ring_other(&mut m, at(40));
        let cards: Vec<_> = m.visible_cards().iter().map(|c| (c.id, c.phase)).collect();
        assert_eq!(cards, vec![(1, CallPhase::Ended), (2, CallPhase::Ringing)]);
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))), "its row is not written without the note");
        // The after-call job ends during the next call: the card still waits for the user.
        let fx = m.handle(Event::Transcript { card: 1, status: String::new(), path: None, summary: None }, at(60));
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
        assert_eq!(shown(&m), vec![1, 2]);
        // The note written now goes into the first call's row.
        let fx = m.handle(Event::NoteStaged { card: 1, note: note("geri arayacak") }, at(70));
        assert!(has(&fx, |e| matches!(e, Effect::SaveRecord { card, note, .. }
            if card.id == 1 && card.duration_sec == Some(25) && note.note == "geri arayacak")));
    }

    #[test]
    fn a_missed_call_leaves_when_the_next_call_comes() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        m.handle(Event::Idle, at(20));
        let fx = ring_other(&mut m, at(30));
        assert_eq!(shown(&m), vec![2]);
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.id == 1 && c.reached == Some(false))));
        assert!(m.card(1).is_none());
    }

    /// The next number is dialled before the call log was read: the first call may have been a talk, so its card
    /// stays, until the call log says nobody answered. Text typed into it keeps it.
    #[test]
    fn an_unanswered_outgoing_call_leaves_once_the_call_log_says_so() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(20));
        dial_other(&mut m, at(25));
        assert_eq!(shown(&m), vec![1, 2]);
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(0) }, at(26));
        assert_eq!(shown(&m), vec![2], "nobody answered: it goes as a missed call would");
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.id == 1 && c.reached == Some(false))));

        // The same, but the user typed into it before the call log answered.
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(20));
        dial_other(&mut m, at(25));
        m.handle(Event::SetDirty { card: 1, dirty: true }, at(26));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(0) }, at(27));
        assert_eq!(shown(&m), vec![1, 2]);
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));

        // Answered after all: it stays for its note.
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(20));
        dial_other(&mut m, at(25));
        m.handle(Event::DurationRead { card: 1, duration: Some(14) }, at(26));
        assert_eq!(shown(&m), vec![1, 2]);
        assert_eq!(m.card(1).unwrap().reached, Some(true));
    }

    #[test]
    fn a_card_whose_note_was_saved_leaves_when_the_next_call_comes() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(2));
        m.handle(Event::NoteStaged { card: 1, note: note("teklif istedi") }, at(10));
        let fx = end_call(&mut m);
        assert!(has(&fx, |e| matches!(e, Effect::SaveRecord { .. })));
        ring_other(&mut m, at(40));
        assert_eq!(shown(&m), vec![2]);
        assert!(m.card(1).is_some(), "it stays in the machine until its row is written and its after-call is done");
    }

    #[test]
    fn a_compact_card_leaves_when_the_next_call_comes() {
        let mut m = contacts_only();
        ring(&mut m, phone_book(), at(0));
        offhook(&mut m, phone_book(), at(2));
        end_call(&mut m);
        // Before its own 8 s are over.
        let fx = ring_other(&mut m, at(33));
        assert_eq!(shown(&m), vec![2]);
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.id == 1)));
    }

    #[test]
    fn an_answered_call_of_an_unknown_number_keeps_its_card() {
        // Not in the contacts: the card offers to add it, and takes a note once it is added.
        let mut m = machine();
        ring(&mut m, unknown(), at(0));
        offhook(&mut m, unknown(), at(2));
        end_call(&mut m);
        ring_other(&mut m, at(40));
        assert_eq!(shown(&m), vec![1, 2]);
        // A number that could not be read (the phone connected during the call): the user still has to pick it.
        let mut m = machine();
        let call = JoinedCall { number: String::new(), direction: None, started: at(0), answered_at: None };
        m.handle(Event::Joined { call, lookup: Lookup::default() }, at(0));
        m.handle(Event::Idle, at(30));
        let fx = ring_other(&mut m, at(40));
        assert_eq!(shown(&m), vec![1, 2]);
        assert!(m.card(1).unwrap().number_unknown);
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
    }

    #[test]
    fn the_recording_reaches_the_card() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        end_call(&mut m);
        let path = PathBuf::from("calls").join("call.wav");
        let fx = m.handle(Event::Recording { card: 1, path: path.clone() }, at(50));
        assert!(fx.is_empty(), "{fx:?}");
        assert_eq!(m.card(1).unwrap().recording, Some(path.clone()));
        // A card that is gone is ignored.
        assert!(m.handle(Event::Recording { card: 99, path }, at(51)).is_empty());
    }

    const OTHER: &str = "+905550000002";

    /// What the call tracker says of an incoming call after a reconnect.
    fn incoming_joined(number: &str, started: DateTime<Local>) -> JoinedCall {
        JoinedCall { number: number.into(), direction: Some(Direction::Incoming), started, answered_at: None }
    }

    fn ring_other(m: &mut CallMachine, now: DateTime<Local>) -> Vec<Effect> {
        let lookup = Lookup { display_number: "0555 000 00 02".into(), ..Default::default() };
        m.handle(Event::Ringing { number: OTHER.into(), lookup }, now)
    }

    /// 4.0: Android reports a waiting call as RINGING while the first call is OFFHOOK, then OFFHOOK again with the
    /// waiting caller's number. The first card must stay the live call; the waiting caller gets its own card.
    #[test]
    fn call_waiting_keeps_the_live_call_and_gets_its_own_card() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        let fx = ring_other(&mut m, at(10));
        assert!(has(&fx, |e| matches!(e, Effect::Activity(a) if a.key == "act.call_waiting")));
        assert!(!has(&fx, |e| matches!(e, Effect::StopLive { .. })), "the live call goes on");
        assert_eq!(m.cards().len(), 2);
        assert_eq!((m.cards()[0].phase, m.cards()[1].phase), (CallPhase::Active, CallPhase::Ringing));
        // The waiting call is answered (or rejected): OFFHOOK with its number changes nothing.
        let fx = m.handle(Event::Offhook { number: OTHER.into(), lookup: Lookup::default() }, at(15));
        assert!(fx.is_empty(), "{fx:?}");
        assert_eq!(m.cards()[0].phase, CallPhase::Active);
        // IDLE ends both; both look their duration up, the waiting one never starts a live transcript.
        let fx = m.handle(Event::Idle, at(60));
        assert!(m.cards().iter().all(|c| c.phase == CallPhase::Ended));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 2, number, .. } if number == OTHER)));
        // Answered: the call log has a duration; no after-call for the waiting card (its audio is the first call's).
        let fx = m.handle(Event::DurationRead { card: 2, duration: Some(20) }, at(61));
        assert_eq!(m.card(2).unwrap().reached, Some(true));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(59) }, at(62));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.card == 1)));
    }

    /// A waiting call is only known to be a talk once the call log answers. A call that comes before that keeps its
    /// card, as for an outgoing call; rejected, it leaves as a missed call would.
    #[test]
    fn a_waiting_call_keeps_its_card_until_the_call_log_answers() {
        let third = || Lookup { display_number: "0555 000 00 03".into(), ..Default::default() };
        for (duration, after) in [(Some(20), vec![1, 2, 3]), (Some(0), vec![1, 3])] {
            let mut m = machine();
            ring(&mut m, known(), at(0));
            offhook(&mut m, known(), at(1));
            ring_other(&mut m, at(10));
            m.handle(Event::Idle, at(60));
            m.handle(Event::Ringing { number: "+905550000003".into(), lookup: third() }, at(65));
            assert_eq!(shown(&m), vec![1, 2, 3], "before the call log, the waiting call may have been answered");
            m.handle(Event::DurationRead { card: 2, duration }, at(66));
            assert_eq!(shown(&m), after, "call log said {duration:?}");
        }
    }

    #[test]
    fn a_rejected_waiting_call_is_not_reached() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        ring_other(&mut m, at(5));
        ring_other(&mut m, at(6));
        assert_eq!(m.cards().len(), 2, "a repeated RINGING of the waiting call adds nothing");
        m.handle(Event::Idle, at(30));
        m.handle(Event::DurationRead { card: 2, duration: Some(0) }, at(31));
        assert_eq!(m.card(2).unwrap().reached, Some(false));
        assert_eq!(m.cards()[0].number, NUM, "the live card kept its number");
    }

    /// 4.1: a note saved during the call is written once, after the call ended and its duration is known; the
    /// archive link that comes later replaces that row instead of adding a second one.
    #[test]
    fn a_note_saved_during_the_call_is_written_once_after_the_duration() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        let fx = m.handle(Event::NoteStaged { card: 1, note: note("first") }, at(10));
        assert!(!has(&fx, |e| matches!(e, Effect::SaveRecord { .. })), "not while the call goes on");
        let fx = m.handle(Event::NoteStaged { card: 1, note: note("second") }, at(20));
        assert!(!has(&fx, |e| matches!(e, Effect::SaveRecord { .. })));
        let fx = m.handle(Event::Idle, at(60));
        assert!(!has(&fx, |e| matches!(e, Effect::SaveRecord { .. })), "the duration is not known yet");
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(58) }, at(61));
        let saves: Vec<_> = fx.iter().filter(|e| matches!(e, Effect::SaveRecord { .. })).collect();
        assert_eq!(saves.len(), 1);
        assert!(matches!(saves[0], Effect::SaveRecord { card, note, previous: None }
            if card.duration_sec == Some(58) && note.note == "second"));
        saved(&mut m, &fx, at(61));
        // The archive link arrives: the call.json gets the note, and the row is replaced, not added.
        let fx = m.handle(Event::Archive { card: 1, folder: PathBuf::from("call-1") }, at(70));
        assert!(has(&fx, |e| matches!(e, Effect::ArchiveNote { note, .. } if note.note == "second")));
        assert!(has(&fx, |e| matches!(e, Effect::SaveRecord { previous: Some(p), card, .. }
            if p.note == "second" && card.archive.is_some())));
        saved(&mut m, &fx, at(70));
        // Closing the finished card writes nothing more.
        m.handle(Event::Transcript { card: 1, status: String::new(), path: None, summary: None }, at(80));
        let fx = m.handle(Event::Close { card: 1 }, at(81));
        assert!(!has(&fx, |e| matches!(e, Effect::SaveRecord { .. } | Effect::LogUnsaved(_))));
        assert!(m.cards().is_empty());
    }

    #[test]
    fn a_failed_save_brings_the_card_back_and_is_retried() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(30));
        m.handle(Event::DurationRead { card: 1, duration: Some(25) }, at(31));
        // Hidden, not gone: the after-call job has not finished.
        m.handle(Event::Close { card: 1 }, at(32));
        assert!(m.visible_cards().is_empty());
        let fx = m.handle(Event::NoteStaged { card: 1, note: note("x") }, at(33));
        assert!(has(&fx, |e| matches!(e, Effect::SaveRecord { .. })));
        m.handle(Event::NoteSaveFailed { card: 1, text: "Kaydedilemedi".into() }, at(34));
        assert_eq!(m.visible_cards().len(), 1, "the user must see the note is not saved");
        let fx = m.handle(Event::Close { card: 1 }, at(35));
        assert!(has(&fx, |e| matches!(e, Effect::SaveRecord { .. })), "the next chance writes it");
    }

    /// 4.2: closing the card of a call that still rings or goes on only hides it; the call is still tracked and its
    /// row is written when it ended and its duration is known.
    #[test]
    fn closing_a_running_call_keeps_tracking_it() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        let fx = m.handle(Event::Close { card: 1 }, at(2));
        assert!(fx.is_empty(), "{fx:?}");
        assert!(m.visible_cards().is_empty());
        assert!(m.busy(), "dialling still waits for the call");
        offhook(&mut m, known(), at(3));
        assert_eq!(m.cards().len(), 1, "the answer goes to the same (hidden) card");
        assert_eq!(m.cards()[0].phase, CallPhase::Active);
        let fx = m.handle(Event::Idle, at(40));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })));
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(36) }, at(41));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(_))));
        let fx = m.handle(Event::Transcript { card: 1, status: String::new(), path: None, summary: None }, at(50));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.duration_sec == Some(36))));
        assert!(m.cards().is_empty());
    }

    /// core-store.5: a card closed during a long call is not dropped while the call goes on; it waits for the call's
    /// end, and is removed only half an hour after that if its work never finishes.
    #[test]
    fn a_closed_card_of_a_long_call_stays_until_the_call_ends() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Close { card: 1 }, at(5));
        let fx = m.handle(Event::Tick, at(5 + 31 * 60));
        assert!(fx.is_empty(), "{fx:?}");
        assert_eq!(m.cards().len(), 1, "still tracking the call");
        assert!(m.busy(), "dialling still waits");
        let fx = m.handle(Event::Idle, at(45 * 60));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })), "the call's duration is read");
        // The duration lookup never answers: the card goes half an hour after the call ended, not before.
        assert!(m.handle(Event::Tick, at(45 * 60 + 29 * 60)).is_empty());
        assert_eq!(m.cards().len(), 1);
        let fx = m.handle(Event::Tick, at(45 * 60 + 30 * 60));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
        assert!(m.cards().is_empty());
    }

    /// ui-docs.2: the reason the core puts on a card is read back in either language.
    #[test]
    fn save_failures_are_read_back_from_the_card_message() {
        for lang in [UiLanguage::Tr, UiLanguage::En] {
            let failed = text(lang, Text::SaveFailed);
            for (t, kind) in SaveFailure::REASONS {
                assert_eq!(save_failure(&format!("{failed}: {} (calls.csv)", text(lang, t))), Some(kind));
                assert_eq!(kind.text(lang), Some(text(lang, t)));
            }
            assert_eq!(save_failure(failed), Some(SaveFailure::Other));
            assert_eq!(save_failure(text(lang, Text::NoteSaved)), None);
            assert_eq!(save_failure(text(lang, Text::HiddenNumber)), None);
        }
    }

    /// 4.3: a new call right after the last one must not cut the last one's duration and archive.
    #[test]
    fn back_to_back_calls_keep_the_first_calls_duration() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(30));
        // The next call starts before the call log was read; the first card waits for its note.
        ring_other(&mut m, at(31));
        assert_eq!(shown(&m), vec![1, 2]);
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(28) }, at(32));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.card == 1 && j.duration_sec == Some(28))));
        let fx = m.handle(Event::Archive { card: 1, folder: PathBuf::from("call-1") }, at(40));
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_))), "still on screen for its note");
        // Closed without a note: the row has the duration and the archive link.
        let fx = m.handle(Event::Close { card: 1 }, at(50));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(c) if c.archive.is_some() && c.duration_sec == Some(28))));
    }

    /// 4.11: a call that ended without a readable number waits for the user's pick (the archive needs the number),
    /// and closing the card without picking still finishes it.
    #[test]
    fn an_unknown_number_waits_for_the_pick_or_the_close() {
        let mut m = machine();
        let call = JoinedCall { number: String::new(), direction: None, started: at(0), answered_at: None };
        m.handle(Event::Joined { call: call.clone(), lookup: Lookup::default() }, at(0));
        let fx = m.handle(Event::Idle, at(30));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_) | Effect::ReadDuration { .. })), "waits for the pick");
        let fx = m.handle(Event::NumberPicked { card: 1, number: NUM.into(), lookup: known() }, at(40));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })));
        // Closed without a pick: after-call runs without the number, then the card goes.
        let mut m = machine();
        m.handle(Event::Joined { call, lookup: Lookup::default() }, at(0));
        m.handle(Event::Idle, at(30));
        let fx = m.handle(Event::Close { card: 1 }, at(31));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.number.is_empty())));
        let fx = m.handle(Event::Transcript { card: 1, status: String::new(), path: None, summary: None }, at(40));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
    }

    /// 4.14: when the phone connection drops during a call, the card says so and the call ends after five minutes
    /// unless the phone comes back.
    #[test]
    fn a_lost_connection_ends_the_call_after_a_while_unless_it_comes_back() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        m.handle(Event::ConnectionLost, at(10));
        assert!(m.cards()[0].message.is_some());
        m.handle(Event::Tick, at(10 + 299));
        assert_eq!(m.cards()[0].phase, CallPhase::Active);
        let fx = m.handle(Event::Tick, at(10 + 300));
        assert_eq!(m.cards()[0].phase, CallPhase::Ended);
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })), "the call log decides");
        // Back in time: the message goes and nothing ends.
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        m.handle(Event::ConnectionLost, at(10));
        let call = incoming_joined(NUM, at(0));
        m.handle(Event::Joined { call, lookup: known() }, at(60));
        assert!(m.cards()[0].message.is_none());
        m.handle(Event::Tick, at(400));
        assert_eq!(m.cards()[0].phase, CallPhase::Active);
    }

    /// 4.15: after a reconnect the call tracker describes another call: the old card ends, a new one opens.
    #[test]
    fn joining_a_different_call_ends_the_old_card() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(1));
        let call = JoinedCall { direction: Some(Direction::Outgoing), ..incoming_joined(OTHER, at(200)) };
        let fx = m.handle(Event::Joined { call, lookup: Lookup::default() }, at(210));
        assert_eq!(m.cards().len(), 2);
        assert_eq!(m.cards()[0].phase, CallPhase::Ended);
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, .. })));
        assert_eq!((m.cards()[1].number.as_str(), m.cards()[1].phase), (OTHER, CallPhase::Active));
        // The same number with a start far from the card's is another call too.
        let mut m = machine();
        let first = incoming_joined(NUM, at(0));
        m.handle(Event::Joined { call: first, lookup: known() }, at(5));
        let again = incoming_joined(NUM, at(600));
        m.handle(Event::Joined { call: again, lookup: known() }, at(610));
        assert_eq!(m.cards().len(), 2);
    }

    /// Personal numbers that are contacts get their card, but nothing of theirs is transcribed; an unreadable
    /// personal list (fail closed) does the same for every call.
    #[test]
    fn personal_contacts_and_an_unreadable_personal_list_are_not_transcribed() {
        for lookup in [Lookup { personal: true, ..known() }, Lookup { personal_unknown: true, ..known() }] {
            let mut m = machine();
            ring(&mut m, lookup.clone(), at(0));
            let fx = offhook(&mut m, lookup, at(1));
            assert_eq!(m.cards().len(), 1);
            assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })));
            let fx = end_call(&mut m);
            assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
        }
    }

    #[test]
    fn hidden_number() {
        let mut m = machine();
        let hidden = Lookup::default();
        m.handle(Event::Ringing { number: String::new(), lookup: hidden.clone() }, at(0));
        assert_eq!(m.cards()[0].number, "");
        assert!(!m.cards()[0].compact);
        m.handle(Event::Offhook { number: String::new(), lookup: hidden }, at(2));
        assert_eq!(m.cards()[0].reached, Some(true));
        let fx = m.handle(Event::Idle, at(30));
        assert!(!has(&fx, |e| matches!(e, Effect::ReadDuration { .. })), "cannot look up a hidden number");
        // Not a contact, but contacts_only is off in the default config: transcribed.
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(_))));
    }

    #[test]
    fn joined_call_with_the_trackers_note_gets_number_direction_and_start() {
        let mut m = machine();
        let call = JoinedCall {
            number: NUM.into(),
            direction: Some(Direction::Incoming),
            started: at(-120),
            answered_at: Some(at(-110)),
        };
        let fx = m.handle(Event::Joined { call, lookup: known() }, at(0));
        let c = &m.cards()[0];
        assert_eq!((c.number.as_str(), c.direction, c.phase), (NUM, Direction::Incoming, CallPhase::Active));
        assert_eq!((c.started, c.answered_at, c.reached), (at(-120), Some(at(-110)), Some(true)));
        assert!(!c.number_unknown && !c.direction_unknown);
        assert_eq!(c.contact.as_ref().map(|v| v.name.as_str()), Some("Ayşe"));
        assert!(has(&fx, |e| matches!(e, Effect::StartLive { card: 1 })));
        // The call log is searched from the real start, not from the moment of connecting.
        let fx = m.handle(Event::Idle, at(60));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, since, .. } if *since == at(-120))));
    }

    #[test]
    fn joined_call_without_a_number_lets_the_user_pick_the_contact() {
        let mut m = machine();
        let call = JoinedCall { number: String::new(), direction: None, started: at(0), answered_at: None };
        m.handle(Event::Joined { call, lookup: Lookup::default() }, at(0));
        let c = &m.cards()[0];
        assert!(c.number.is_empty() && c.number_unknown && c.direction_unknown);
        assert_eq!(c.phase, CallPhase::Active);
        assert!(c.contact.is_none());

        let fx = m.handle(Event::NumberPicked { card: 1, number: NUM.into(), lookup: known() }, at(20));
        let c = &m.cards()[0];
        assert_eq!(c.number, NUM);
        assert_eq!(c.contact.as_ref().map(|v| v.name.as_str()), Some("Ayşe"));
        assert!(!c.number_unknown);
        assert!(has(&fx, |e| matches!(e, Effect::Activity(a) if a.key == "act.number_picked")));
        // With the number the call log can be read when the call ends, and the after-call job carries it.
        let fx = m.handle(Event::Idle, at(60));
        assert!(has(&fx, |e| matches!(e, Effect::ReadDuration { card: 1, number, .. } if number == NUM)));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(70) }, at(62));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.number == NUM && j.name == "Ayşe")));
        // A card that has a number keeps it.
        m.handle(Event::NumberPicked { card: 1, number: "+905329876543".into(), lookup: unknown() }, at(70));
        assert_eq!(m.cards()[0].number, NUM);
    }

    #[test]
    fn joined_hidden_incoming_call_is_hidden_not_unknown() {
        let mut m = machine();
        let call = JoinedCall {
            number: String::new(),
            direction: Some(Direction::Incoming),
            started: at(0),
            answered_at: None,
        };
        m.handle(Event::Joined { call, lookup: Lookup::default() }, at(5));
        let c = &m.cards()[0];
        assert!(c.number.is_empty() && !c.number_unknown);
        assert_eq!(c.answered_at, Some(at(5)));
    }

    #[test]
    fn reconnecting_during_a_call_keeps_its_card() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        offhook(&mut m, known(), at(3));
        // The connection drops and comes back while the call goes on: the same card carries on.
        let call = JoinedCall { number: String::new(), direction: None, started: at(40), answered_at: None };
        m.handle(Event::Joined { call, lookup: Lookup::default() }, at(40));
        assert_eq!(m.cards().len(), 1);
        let c = &m.cards()[0];
        assert_eq!((c.number.as_str(), c.direction, c.answered_at), (NUM, Direction::Incoming, Some(at(3))));
    }

    #[test]
    fn hidden_number_resolved_on_offhook() {
        let mut m = machine();
        m.handle(Event::Ringing { number: String::new(), lookup: Lookup::default() }, at(0));
        offhook(&mut m, known(), at(2));
        let c = &m.cards()[0];
        assert_eq!(c.number, NUM);
        assert_eq!(c.contact.as_ref().map(|v| v.name.as_str()), Some("Ayşe"));
    }

    #[test]
    fn repeated_ringing_does_not_duplicate_the_card() {
        let mut m = machine();
        ring(&mut m, known(), at(0));
        ring(&mut m, known(), at(1));
        assert_eq!(m.cards().len(), 1);
    }

    #[test]
    fn contacts_only_skips_after_call_for_unknown_numbers() {
        let mut m = contacts_only();
        offhook(&mut m, unknown(), at(0));
        m.handle(Event::Idle, at(30));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(20) }, at(32));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
        // Adding the caller as a contact afterwards starts it (the call was real).
        let view = ContactView { name: "Yeni".into(), ..Default::default() };
        let fx = m.handle(Event::ContactAdded { card: 1, view }, at(40));
        assert!(has(&fx, |e| matches!(e, Effect::AfterCall(j) if j.name == "Yeni")));
    }

    #[test]
    fn disabled_transcription_starts_nothing() {
        let mut m = CallMachine::new(MachineConfig { transcription: false, ..Default::default() });
        let fx = offhook(&mut m, known(), at(0));
        assert!(!has(&fx, |e| matches!(e, Effect::StartLive { .. })));
        m.handle(Event::Idle, at(30));
        let fx = m.handle(Event::DurationRead { card: 1, duration: Some(20) }, at(32));
        assert!(!has(&fx, |e| matches!(e, Effect::AfterCall(_))));
    }

    /// The runtime's answer to a [`Effect::SaveRecord`]: the row is written.
    fn saved(m: &mut CallMachine, fx: &[Effect], now: DateTime<Local>) -> Vec<Effect> {
        let Some(Effect::SaveRecord { card, note, .. }) = fx.iter().find(|e| matches!(e, Effect::SaveRecord { .. }))
        else {
            panic!("no SaveRecord in {fx:?}");
        };
        let record = record_for(card, card.number.clone(), &note.outcome, &note.note, &note.next_call);
        m.handle(Event::NoteSaved { card: card.id, record }, now)
    }

    fn note(text: &str) -> StagedNote {
        StagedNote { outcome: "Interested".into(), note: text.into(), next_call: String::new() }
    }

    #[test]
    fn closing_logs_only_unsaved_cards() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(5));
        m.handle(Event::DurationRead { card: 1, duration: Some(0) }, at(6));
        let fx = m.handle(Event::NoteStaged { card: 1, note: note("x") }, at(6));
        saved(&mut m, &fx, at(6));
        assert!(m.card(1).unwrap().note_saved);
        // The card tells which note the row holds, so the UI clears only the form it sent.
        assert_eq!(m.card(1).unwrap().saved_note, Some(note("x")));
        let fx = m.handle(Event::Close { card: 1 }, at(7));
        assert!(!has(&fx, |e| matches!(e, Effect::LogUnsaved(_) | Effect::SaveRecord { .. })));
        assert!(m.card(1).is_none());

        // A card closed after its call: logged once its duration is known and its after-call is done.
        offhook(&mut m, known(), at(10));
        m.handle(Event::Idle, at(20));
        m.handle(Event::DurationRead { card: 2, duration: Some(0) }, at(21));
        let fx = m.handle(Event::Close { card: 2 }, at(22));
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
        assert!(has(&fx, |e| matches!(e, Effect::StopLive { card: 2, .. })));
        // The ended call must not leave a dangling active card.
        assert!(m.handle(Event::Idle, at(23)).is_empty());
    }

    #[test]
    fn live_events_update_the_card() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Live { card: 1, event: LiveEvent::Status("waiting for audio".into()) }, at(1));
        m.handle(
            Event::Live {
                card: 1,
                event: LiveEvent::Line { speaker: Speaker::Them, start_sec: 1.0, text: "Merhaba".into() },
            },
            at(2),
        );
        let c = &m.cards()[0];
        assert_eq!(c.live.status, "waiting for audio");
        assert_eq!(c.live.lines, vec![(Speaker::Them, "Merhaba".to_string())]);
        m.handle(Event::Live { card: 1, event: LiveEvent::Finished }, at(3));
        assert!(!m.cards()[0].live.running);
        // Events for gone cards are ignored.
        m.handle(Event::Live { card: 99, event: LiveEvent::Finished }, at(4));
    }

    #[test]
    fn shutdown_logs_every_open_card() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        let fx = m.shutdown();
        assert!(m.cards().is_empty());
        assert!(has(&fx, |e| matches!(e, Effect::LogUnsaved(_))));
    }

    #[test]
    fn record_for_copies_the_card() {
        let mut m = machine();
        offhook(&mut m, known(), at(0));
        m.handle(Event::Idle, at(30));
        m.handle(Event::DurationRead { card: 1, duration: Some(25) }, at(32));
        let rec = record_for(m.card(1).unwrap(), NUM.into(), "Interested", "call back", "2026-12-01");
        assert_eq!(rec.time, "2026-11-25 10:00");
        assert_eq!(rec.name, "Ayşe");
        assert_eq!(rec.direction, Direction::Outgoing);
        assert_eq!(rec.duration_sec, Some(25));
        assert_eq!(rec.reached, Some(true));
        assert_eq!(rec.outcome, "Interested");
        assert_eq!(rec.next_call, "2026-12-01");
    }
}
