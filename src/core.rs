//! The orchestrator. Owns the phone connection, the call state machine, the speech engine and the data files, and
//! publishes everything the UI needs in [`AppState`]. The UI never blocks: it reads `AppState` each frame and sends
//! [`Command`]s.
//!
//! Threads:
//! - connection: locate adb → find/connect phone → deploy dex → ensure recorder → load phone book → run watcher;
//!   on disconnect retry with backoff 5 s → 10 → 20 … → 120 s. `Command::Reconnect` retries immediately.
//! - commands: applies [`Command`]s.
//! - engine: starts `WhisperServer` when transcription is enabled and engine + model are installed.
//! - per call: live transcription, call-log duration lookup, after-call transcription.
//!
//! Call state machine (mirrors the phone's events):
//! - `Ringing(n)`        → new incoming card (phase Ringing). Not created for personal numbers that are not contacts.
//! - `Offhook(n)`        → if the newest card is not ended: it becomes Active (answered_at = now, reached = true for
//!   incoming). Otherwise a new outgoing card (Active; reached unknown until the call log says).
//!   Live transcription starts (not for compact cards, not for personal numbers).
//! - `Offhook` as the first state after connecting (Muhatap started or reconnected during a call) → the call
//!   tracker on the phone is asked once for the call's number, direction and start; the card says when the number
//!   could not be read, and the user picks the contact (`Command::PickNumber`).
//! - `Ringing` during an Active call is call waiting: the live card stays the call (its audio and recording), the
//!   waiting caller gets a card of its own, and the OFFHOOK that follows with the waiting number changes nothing.
//! - `Idle`              → every open card ends; a worker reads the call duration (retry 4× every 1.5 s). Outgoing
//!   with 0 s = not reached. Compact cards close 8 s after the end unless dirty. If reached and
//!   after-call transcription applies, wait ~15 s for the recorder's WAV, pull it, transcribe,
//!   save into the call's archive folder (`calls/…`, see `store::archive`), optionally summarise.
//! - A new call ends older calls and hides their cards, except dirty ones and those of a finished conversation whose
//!   note is not given yet (the user fills it in after the next call started; such a card goes when the call log
//!   says nobody answered after all). A hidden (or user-closed) card stays in the machine until its call ended, its
//!   duration is known, its after-call job is done and its note is written; the UI only ever sees the visible cards.
//!   A note saved during a call is staged and written once (and replaced, not added again, when the archive link
//!   arrives later).
//! - The phone connection lost during a call: the card says so and the call ends after five minutes unless the
//!   phone comes back.
//! - "Talked" / "no answer" are never chosen by the user: `reached` comes from the call log.
//! - Personal numbers (and every call while `personal.csv` cannot be read) are never transcribed.
//!
//! OWNER: core agent.

mod machine;
mod runtime;

pub use machine::StagedNote;
/// Reads the reason of a failed save back from a card's [`Card::message`] (the core writes it in plain words).
pub use machine::{SaveFailure, save_failure};

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use crossbeam_channel::Sender;

use crate::config::{Config, DialMode};
use crate::followup::{LastContact, Reason};
use crate::leads::{CallFix, Detail, ListRow, ManualCall, Patch};
use crate::paths::Paths;
use crate::store::archive::ArchiveState;
use crate::store::{CallRecord, Direction, HistoryInfo};
use crate::stt::Speaker;

pub type CardId = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    /// Phone use is turned off in the settings (`phone.enabled = false`).
    Off,
    /// No adb found: the setup wizard must install platform-tools.
    NeedsAdb,
    Searching,
    Connected {
        serial: String,
    },
    /// Waiting before the next attempt; `retry_in_sec` counts down. The status line shows `reason` with
    /// [`crate::phone::PhoneError::text`], in the interface language.
    Failed {
        reason: crate::phone::PhoneError,
        retry_in_sec: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineState {
    Disabled,
    /// Engine or model missing: setup wizard.
    NotInstalled,
    Starting,
    Ready(String),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    Ringing,
    Active,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContactView {
    pub name: String,
    pub status: String,
    pub next_step: String,
    pub notes: String,
    /// `ContactColumns::shown` columns (header, value), non-empty values only.
    pub extra: Vec<(String, String)>,
    /// The latest contact event (calls.csv or the history file), for the card's "Son temas" line.
    pub last_contact: Option<LastContact>,
    /// Why the follow-up rules list this contact today (or not), for the card.
    pub reason: Option<Reason>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LiveView {
    pub running: bool,
    /// Latest status text from the live session ("", "waiting for audio", "no recording found", …).
    pub status: String,
    pub lines: Vec<(Speaker, String)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub id: CardId,
    /// As reported by the phone (may be empty for hidden numbers).
    pub number: String,
    /// Human-friendly number.
    pub display_number: String,
    /// `number` is empty because it could not be read (the phone connected in the middle of the call), not because
    /// it is hidden. The card says so and lets the user pick the contact ([`Command::PickNumber`]).
    pub number_unknown: bool,
    pub direction: Direction,
    /// The phone connected in the middle of the call and did not tell the direction; `direction` is a stand-in.
    pub direction_unknown: bool,
    pub started: DateTime<Local>,
    pub phase: CallPhase,
    pub answered_at: Option<DateTime<Local>>,
    pub ended_at: Option<DateTime<Local>>,
    /// Seconds talked, from the phone's call log after the call.
    pub duration_sec: Option<u32>,
    /// Other side reached: incoming answered, or outgoing with duration > 0.
    pub reached: Option<bool>,
    pub contact: Option<ContactView>,
    /// Name in the phone's own address book.
    pub phone_book_name: Option<String>,
    pub recent_calls: Vec<CallRecord>,
    /// In the phone book but not a contact: small card that closes itself.
    pub compact: bool,
    /// The user typed something not yet saved: keep the card open.
    pub dirty: bool,
    pub note_saved: bool,
    /// The note of the row this card last wrote to the call log. The card clears its form only when this is the
    /// note it sent, so text typed after Save, or a second Save that is not written yet, is never wiped.
    pub saved_note: Option<StagedNote>,
    pub live: LiveView,
    /// After-call transcription progress text ("", "transcribing…", "saved", error).
    pub transcript_status: String,
    /// `transcript.txt` of the call's archive folder.
    pub transcript_path: Option<PathBuf>,
    /// The call's archive folder (audio, transcript, live text, summary, `call.json`).
    pub archive: Option<PathBuf>,
    /// The call's recording (`call.wav` in the archive folder) once it is complete there, about 20 s after the call
    /// ended, so the card can play it. The file may still go later (a personal mark discards it): the card checks
    /// that it exists before it offers the player.
    pub recording: Option<PathBuf>,
    pub summary: Option<String>,
    /// One-line feedback for the user ("Added to contacts", "Marked personal", errors). A failed save reads
    /// "Could not save: <plain reason>"; [`save_failure`] tells the reason.
    pub message: Option<String>,
    /// A simulated call ("Deneme araması"). Nothing of it is written to the user's call log, contacts, personal list
    /// or archive; the card should say it is a demo.
    pub demo: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AppState {
    pub connection: Connection,
    pub engine: EngineState,
    /// Open cards, oldest first.
    pub cards: Vec<Card>,
    /// A call is ringing or going on, also behind a card the user closed (which only hides it): updates and restarts
    /// must wait for it, as `cards` alone would miss it.
    pub call_in_progress: bool,
    /// Recent activity for the status window, newest last (max 200).
    pub activity: VecDeque<String>,
    pub contacts_count: usize,
    pub demo_running: bool,
    /// Contacts for the list tab, behind an `Arc` because the UI clones `AppState` every frame.
    pub list: Arc<ListSnapshot>,
    /// The contact open in the list tab, loaded by [`Command::LoadDetail`].
    pub detail: Option<Arc<DetailView>>,
    /// The list tab's latest message.
    pub list_notice: Option<Notice>,
    /// Every archived call for the recordings tab, loaded by [`Command::LoadRecordings`] and kept fresh afterwards.
    pub recordings: Option<Arc<RecordingsView>>,
    /// Grows each time another launch of `muhatap.exe` asks this one to show its window (it may sit in the tray).
    /// The UI restores the window when the number changes.
    pub show_requests: u64,
    /// Calls waiting in the archive's pending queue (recording or transcript not done yet). They are retried while
    /// the phone is connected.
    pub pending_calls: usize,
    /// The data files are still being opened (the core reads them on its own thread, after the first frame).
    pub loading: bool,
    /// A problem with the user's data files that must stay visible until it is solved (an unreadable personal list,
    /// contact columns missing from the header), in the user's language.
    pub data_warning: Option<String>,
    /// The configuration the core is using now, hand edits of `config.toml` included. The settings screen should
    /// start from this one; `revision` grows with each change.
    pub config: ConfigSnapshot,
}

/// The core's current configuration, shared without copying. Two snapshots are equal when their revisions are.
#[derive(Debug, Clone, Default)]
pub struct ConfigSnapshot {
    pub revision: u64,
    pub config: Arc<Config>,
}

impl PartialEq for ConfigSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
    }
}

impl AppState {
    /// The state before the core has done anything.
    pub fn new(config: Config) -> Self {
        Self {
            connection: Connection::Searching,
            engine: EngineState::Disabled,
            cards: Vec::new(),
            call_in_progress: false,
            activity: VecDeque::new(),
            contacts_count: 0,
            demo_running: false,
            list: Arc::default(),
            detail: None,
            list_notice: None,
            recordings: None,
            show_requests: 0,
            pending_calls: 0,
            loading: true,
            data_warning: None,
            config: ConfigSnapshot { revision: 0, config: Arc::new(config) },
        }
    }
}

/// The contact list for the list tab. The core rebuilds it when the contacts change; `revision` grows each time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ListSnapshot {
    pub revision: u64,
    /// Contacts in file order.
    pub rows: Vec<ListRow>,
    /// Statuses in use, with how many contacts have each.
    pub statuses: Vec<(String, usize)>,
    /// Why the list could not be read (missing or unreadable contacts file).
    pub error: Option<String>,
    /// The status column is mapped, so statuses can be shown, filtered and edited.
    pub has_status: bool,
    /// The next-step date column is mapped, so dates can be shown, filtered ("due today") and edited.
    pub has_date: bool,
    /// State of the optional read-only external history source.
    pub history: Option<HistoryInfo>,
    /// Sync-conflict copies next to the contacts file (`contacts (1).csv`, `contacts-DESKTOP-AB12.csv`): changes made
    /// on another computer may be in them. File names only; the list tab should warn about them.
    pub conflict_copies: Vec<String>,
}

/// The recordings tab: every archive folder, newest first.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RecordingsView {
    /// Grows with every load.
    pub revision: u64,
    pub rows: Vec<RecordingRow>,
}

/// One archived call.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordingRow {
    pub folder: PathBuf,
    pub start: DateTime<Local>,
    /// Contact or phone-book name; empty when unknown.
    pub name: String,
    /// The number as shown to the user; empty for hidden numbers.
    pub number: String,
    pub direction: Direction,
    pub duration_sec: Option<u32>,
    /// `None` when `call.json` cannot be read.
    pub state: Option<ArchiveState>,
    /// `call.wav`, when it was fetched.
    pub audio: Option<PathBuf>,
    /// The after-call transcript, else the live text.
    pub transcript: Option<PathBuf>,
}

/// The contact open in the list tab.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailView {
    /// Grows with every load (also a reload of the same contact), so the tab can refill its forms.
    pub revision: u64,
    /// The key it was loaded with (see [`Command::LoadDetail`]).
    pub key: String,
    pub detail: Option<Detail>,
    pub error: Option<String>,
}

/// A write the list tab asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListOp {
    /// `UpdateContact`
    Update,
    /// `AddNote`
    Note,
    /// `LogCall`
    Call,
    /// `AddListContact`
    Add,
    /// `FixCall`
    Fix,
}

/// A short message for the list tab ("Saved", errors). `seq` grows with every new notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub seq: u64,
    /// The id of the [`Command::List`] this notice answers (0: a command sent without one). The tab clears or keeps
    /// a form only on its own write's answer, never on another command's notice or after a timeout.
    pub id: u64,
    /// Everything went through. A notice can be `ok: false` with `done` set: the call was logged but the contact's
    /// date or status could not be written.
    pub ok: bool,
    pub text: String,
    /// The write that went through, so the tab can clear that form; `None` when nothing was written.
    pub done: Option<ListOp>,
    /// List key of the contact the tab should select (an added contact, or the one a number already belonged to).
    pub select: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimulatedCall {
    pub number: String,
    pub outgoing: bool,
    pub answered: bool,
    /// Stereo 16 kHz WAV played as live audio (L = me, R = them).
    pub audio: Option<PathBuf>,
}

/// Why [`Command::Dial`] did not dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialError {
    /// Dialling was refused on purpose: a call is going on, no phone is connected or `phone.dial_mode = "off"`.
    Refused(String),
    /// The phone was asked and failed.
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum Command {
    AddContact {
        card: CardId,
        name: String,
        interest: String,
        note: String,
    },
    MarkPersonal {
        card: CardId,
    },
    SaveNote {
        card: CardId,
        outcome: String,
        note: String,
        next_call: String,
    },
    SetDirty {
        card: CardId,
        dirty: bool,
    },
    /// Expand a compact card into the full card (e.g. to add the caller as a contact).
    Expand {
        card: CardId,
    },
    /// The number of a card whose number is unknown (hidden, or not readable): picked from the contacts or typed.
    PickNumber {
        card: CardId,
        number: String,
    },
    CloseCard {
        card: CardId,
    },
    /// Dial `number` on the phone with the configured `phone.dial_mode`; the outcome goes to `reply`. Refused while a
    /// card is ringing or active, when the phone is not connected, or when the mode is `off`.
    Dial {
        number: String,
        reply: Sender<Result<DialMode, DialError>>,
    },
    // ---- list tab. `key` is the contact's id, or its E.164 number when the id column is not mapped.
    /// One of the list commands below with an id the tab chose: the notice it ends with carries it as
    /// [`Notice::id`], so the tab knows which of its writes a notice answers.
    List {
        id: u64,
        cmd: Box<Command>,
    },
    /// Load every archived call into [`AppState::recordings`].
    LoadRecordings,
    /// Load the contact into [`AppState::detail`].
    LoadDetail {
        key: String,
    },
    /// Change status, next step or next-step date.
    UpdateContact {
        key: String,
        patch: Patch,
    },
    AddNote {
        key: String,
        text: String,
    },
    /// Log a call the user placed by hand.
    LogCall {
        key: String,
        call: ManualCall,
    },
    /// Correct one of the contact's call records (`old` as shown in the detail), or remove it.
    FixCall {
        key: String,
        old: Box<CallRecord>,
        fix: CallFix,
    },
    /// Add a contact from the list tab's form.
    AddListContact {
        number: String,
        name: String,
        interest: String,
        note: String,
    },
    /// Dial the contact on the phone, with the same rules as [`Command::Dial`]; the outcome becomes the list notice.
    DialContact {
        key: String,
    },
    /// Open a WhatsApp chat with the contact.
    OpenWhatsApp {
        key: String,
    },
    Reconnect,
    /// New settings from the settings screen (saved to disk by the core).
    ApplyConfig(Box<Config>),
    /// Engine or model (re)installed: (re)start the speech engine.
    RestartEngine,
    Simulate(SimulatedCall),
    /// Another launch of `muhatap.exe` asked for the window: bumps [`AppState::show_requests`].
    ShowWindow,
    Shutdown,
}

pub struct Core {
    state: Arc<Mutex<AppState>>,
    commands: Sender<Command>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Core {
    /// Starts all background threads. `repaint` is called whenever `AppState` changes (wakes the UI).
    pub fn start(config: Config, paths: Paths, repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (state, commands, threads) = runtime::start(config, paths, repaint);
        Self { state, commands, threads: Mutex::new(threads) }
    }

    pub fn state(&self) -> Arc<Mutex<AppState>> {
        self.state.clone()
    }

    /// A handle for sending commands from other threads (the control socket).
    pub fn sender(&self) -> Sender<Command> {
        self.commands.clone()
    }

    /// Queues a command; never blocks.
    pub fn send(&self, cmd: Command) {
        if self.commands.send(cmd).is_err() {
            log::debug!("command ignored: the core has shut down");
        }
    }
}

impl Drop for Core {
    /// Shuts the threads down and waits for them, but never longer than a few seconds in total.
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(5);
        let threads = match self.threads.get_mut() {
            Ok(t) => std::mem::take(t),
            Err(poisoned) => std::mem::take(poisoned.into_inner()),
        };
        for handle in threads {
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                log::warn!("a core thread did not stop in time; detaching it");
            }
        }
    }
}
