//! The impure half of the core: threads, lookups and the execution of [`Effect`]s. All state-machine decisions live
//! in `machine.rs`; this file only feeds it events and does what it asks.
//!
//! Locking rules: the `AppState` mutex and the machine mutex are only held for in-memory work, never across IO.
//! Lock order, where both are needed: machine, then state.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, NaiveDate};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};

use super::machine::{
    Activity, AfterCallJob, CallMachine, Effect, Event, JoinedCall, Lookup, MachineConfig, SaveFailure, StagedNote,
    Text, record_for, text, transcribes,
};
use super::{
    AppState, Command, ConfigSnapshot, Connection, ContactView, DetailView, DialError, EngineState, ListOp,
    ListSnapshot, Notice, RecordingRow, RecordingsView, SimulatedCall,
};
use crate::config::{Config, ContactColumns, DialMode, EngineChoice, UiLanguage};
use crate::leads::{CallFix, ContactSummary, Leads, LeadsError, ManualCall, Patch, STALE_CALL, STALE_KEY};
use crate::paths::Paths;
use crate::phone::device::{
    CallLogRow, CurrentCall, HELPERS_RETRY_AFTER, HelperReport, PhoneAudioSource, RecorderStatus, RemoteFile,
};
use crate::phone::{Adb, Device, PhoneError, PhoneEvent, adb, discovery, number};
use crate::setup::catalog::{self, EngineVariant};
use crate::setup::install;
use crate::store::archive::{
    self, AUDIO_FILE, ArchiveState, CallFolder, CallMeta, Claim, LIVE_FILE, MAX_ATTEMPTS, SUMMARY_FILE, TRANSCRIPT_FILE,
};
use crate::store::calllog::HeaderBroken;
use crate::store::history::history_path;
use crate::store::{CallLog, CallRecord, Contact, ContactBook, Direction, FileBusy, LockError, PersonalList};
use crate::stt::engine::{Segment, TranscribeError, TranscribeOptions, Transcriber};
use crate::stt::live::{AudioSource, LiveEvent, LiveSession, STATUS_ENGINE_STOPPED, WavAudioSource};
use crate::stt::postcall;
use crate::stt::server::{StartError, WhisperServer};
use crate::ui::i18n;

const ACTIVITY_MAX: usize = 200;
const RETRY_MIN: u32 = 5;
const RETRY_MAX: u32 = 120;
/// The recorder merges the two raw channels into the WAV when the call ends; give it time.
const RECORDER_MERGE_WAIT: Duration = Duration::from_secs(15);
/// Looks for the call's recording on the phone this often (5 s apart) right after the call.
const RECORDING_SEARCH_TRIES: usize = 6;
/// A recording whose last change is later than the call's end plus this is another call's.
const RECORDING_SLACK_SECS: i64 = 600;
/// A recording named up to this long before the moment its call's audio began is still that call's (the recorder
/// starts a moment before or after the watcher reports the call, and the clocks differ by a second or two).
const RECORDING_EARLY_SECS: i64 = 5;
/// ...and up to this long after it.
const RECORDING_LATE_SECS: i64 = 30;
/// An incoming call whose answer time is unknown: its recording began while it rang, at most this long after the
/// first ring.
const RING_ALLOWANCE_SECS: i64 = 90;
/// A recording kept on the phone for an archived call without audio may have begun this far from the times its
/// folder gives ([`kept_for`]).
const KEEP_SLACK_SECS: i64 = 300;
/// A call-log row fits a recording whose name or end lies this much outside the row's times ([`fits_recording`]), and
/// has a say in whether a recording goes when its call comes this close to the recording's time
/// ([`around_recording`]).
const FIT_SLACK_SECS: i64 = 15;
/// The call log decides about a recording only while it finished at most this long ago ([`call_log_places`]).
const EXPENDABLE_MAX_SECS: i64 = 4 * 86_400;
/// After a call ends the recorder merges its two sides into the `.wav`: its last change comes up to this much later.
const MERGE_SLACK_SECS: i64 = 120;
/// Recordings archived for calls of this many days are not taken for another call.
const TAKEN_LOOKBACK_DAYS: i64 = 8;
/// Archived calls of this many days are checked for a phone copy that is still there.
const PHONE_CLEANUP_DAYS: i64 = 60;
/// Failed calls of this many days are looked at again when the reason was the speech engine.
const REQUEUE_DAYS: i64 = 60;
/// Right after a call the recording is checked this often (5 s apart) until the recorder finished writing it.
const SETTLE_TRIES: usize = 6;
/// The call watcher must say READY within this long after it starts, or the connection counts as failed.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
/// A connection that lasted this long resets the retry delay; a shorter one (a helper that crashes right after
/// connecting) keeps backing off.
const STABLE_SESSION: Duration = Duration::from_secs(30);
/// At most this many automatic restarts of a crashed speech engine within [`ENGINE_CRASH_WINDOW`].
const ENGINE_CRASH_RESTARTS: usize = 3;
const ENGINE_CRASH_WINDOW: Duration = Duration::from_secs(600);
/// A restart command this soon after a settings change that restarted the engine already is skipped.
const RESTART_DEDUP: Duration = Duration::from_secs(10);
/// A whole-call transcription waits at most this long for live transcripts to end.
const LIVE_WAIT_MAX: Duration = Duration::from_secs(20 * 60);
/// A call whose recording the engine answered with an error this often in one run is marked failed.
const RESPONSE_FAILURES_MAX: u32 = 3;
/// How long the pending worker waits for a starting speech engine.
const ENGINE_WAIT: Duration = Duration::from_secs(120);
const DURATION_ATTEMPTS: usize = 4;
const DURATION_RETRY_EVERY: Duration = Duration::from_millis(1500);
/// How long a demo call that nobody answers rings.
/// How often a contacts file that could not be read is tried again while it does not change.
const LIST_RETRY: Duration = Duration::from_secs(5);
const DEMO_RING: Duration = Duration::from_secs(8);
const DEMO_ANSWER_AFTER: Duration = Duration::from_secs(3);
const DEMO_NO_AUDIO_TALK: Duration = Duration::from_secs(20);
const DEMO_UNANSWERED_OUTGOING: Duration = Duration::from_secs(6);
/// While the phone is connected, pending calls are retried after this long, doubling up to [`PENDING_RETRY_MAX`]
/// while some stay pending (the engine was starting, the recording was not on the phone yet, a pull failed).
const PENDING_RETRY_MIN: Duration = Duration::from_secs(60);
const PENDING_RETRY_MAX: Duration = Duration::from_secs(10 * 60);
/// With nothing pending, the archive worker still runs this often while the phone is connected: it deletes the phone
/// recordings of unanswered and personal calls ([`expendable_recordings`]).
const PHONE_CLEANUP_EVERY: Duration = Duration::from_secs(60 * 60);
/// `config.toml` is compared with the file this often (a hand edit is applied without a restart).
const CONFIG_CHECK_EVERY: Duration = Duration::from_secs(2);
/// A call row that `calls.csv` did not take (held open by Excel, its lock busy) is tried again this often.
const UNSAVED_RETRY: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    match thread::Builder::new().name(name.to_string()).spawn(f) {
        Ok(h) => Some(h),
        Err(e) => {
            log::error!("cannot start thread {name}: {e}");
            None
        }
    }
}

/// The user's data files, opened from `Config::data_dir`.
#[derive(Default)]
struct Deps {
    contacts: Option<ContactBook>,
    calls: Option<CallLog>,
    personal: Option<PersonalList>,
    /// Why `personal.csv` cannot be read. While set, no call is transcribed: the list fails closed, because a number
    /// on it could be any caller.
    personal_error: Option<String>,
}

impl Deps {
    /// Opens whatever is not open yet and re-reads a personal list that changed or could not be read; returns one
    /// message per failure.
    fn fill(&mut self, cfg: &Config, paths: &Paths) -> Vec<String> {
        let dir = cfg.data_dir(paths);
        let cc = cfg.default_country_code.as_str();
        let mut errors = Vec::new();
        if self.contacts.is_none() {
            match ContactBook::load(&dir, &cfg.contacts.for_profile(&cfg.profile), cc) {
                Ok(b) => self.contacts = Some(b),
                Err(e) => errors.push(format!("contacts: {e:#}")),
            }
        }
        if self.calls.is_none() {
            self.calls = Some(CallLog::open(&dir));
        }
        let personal = match self.personal.as_mut() {
            Some(p) => p.refresh().map(|_| ()),
            None => PersonalList::load(&dir, cc).map(|p| self.personal = Some(p)),
        };
        match personal {
            Ok(()) => self.personal_error = None,
            Err(e) => {
                let why = format!("{e:#}");
                if self.personal_error.as_ref() != Some(&why) {
                    errors.push(format!("personal list: {why}"));
                }
                self.personal_error = Some(why);
            }
        }
        errors
    }

    /// Whether `number` is personal, and whether that is unknown because the list cannot be read.
    fn personal(&self, number: &str) -> (bool, bool) {
        let unknown = self.personal_error.is_some();
        let on_list = !number.is_empty() && self.personal.as_ref().is_some_and(|p| p.contains(number));
        (on_list, unknown)
    }
}

fn contact_view(book: &ContactBook, c: &Contact, cols: &ContactColumns) -> ContactView {
    ContactView {
        name: book.name_of(c),
        status: c.get(&cols.status).to_string(),
        next_step: c.get(&cols.next_step).to_string(),
        notes: c.get(&cols.notes).to_string(),
        extra: cols
            .shown
            .iter()
            .filter_map(|h| {
                let v = c.get(h).trim();
                (!v.is_empty()).then(|| (h.clone(), v.to_string()))
            })
            .collect(),
        last_contact: None,
        reason: None,
    }
}

/// Modified times of the files the list is computed from (`None`: missing or unreadable).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ListSourceTimes {
    contacts: Option<SystemTime>,
    calls: Option<SystemTime>,
    history: Option<SystemTime>,
}

/// Deletes the texts made of a call (whole-call transcript, live text, summary) because its number is personal.
fn discard_texts(folder: &CallFolder) {
    for name in [TRANSCRIPT_FILE, LIVE_FILE, SUMMARY_FILE] {
        match std::fs::remove_file(folder.file(name)) {
            Ok(()) => log::info!("{name} of {} deleted: the number is personal", folder.path().display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("deleting {name} of {}: {e}", folder.path().display()),
        }
    }
}

/// Deletes `call.wav` of a call whose number is personal while the phone still has its own copy, so the recording
/// stays only where the phone's recorder put it. A `call.wav` that may be the only copy ([`CallMeta::only_copy`]:
/// the phone's was already deleted) is kept, since deleting it would lose the recording everywhere; the log says why.
fn discard_audio(folder: &CallFolder) {
    if !folder.has_audio() {
        return;
    }
    let shown = folder.path().display();
    match folder.read_meta() {
        Ok(meta) if meta.only_copy() => {
            log::info!(
                "call.wav of {shown} kept although the number is personal: the phone's copy is gone, it is the only one"
            );
        }
        Ok(_) => match std::fs::remove_file(folder.audio()) {
            Ok(()) => log::info!("call.wav of {shown} deleted: the number is personal (the phone keeps its recording)"),
            Err(e) => log::warn!("deleting call.wav of {shown}: {e}"),
        },
        Err(e) => log::warn!("call.wav of {shown} kept, call.json cannot be read: {e:#}"),
    }
}

/// The plain reason a write failed, when one is known: the file is held by another program, its lock is held, the
/// folder cannot be written to, a character does not fit the file's Turkish ANSI encoding, or `calls.csv`'s header
/// is broken. The technical chain belongs in the log, never on screen.
fn failure_reason(e: &anyhow::Error) -> Option<Text> {
    if FileBusy::find(e).is_some() {
        return Some(Text::FileBusy);
    }
    if HeaderBroken::find(e).is_some() {
        return Some(Text::CallsHeaderBroken);
    }
    match LockError::find(e) {
        Some(LockError::Busy { .. }) => return Some(Text::FileLocked),
        Some(LockError::NotWritable { .. }) => return Some(Text::FolderNotWritable),
        None => {}
    }
    e.chain().find_map(|c| reason_in_message(&c.to_string()))
}

/// The plain reason in an error that reached the core as text only (the encoding error, a contact update the leads
/// reported as a string, a refusal of the rules), found by the store's and the rules' own wording: every word of an
/// entry must be in the message.
fn reason_in_message(msg: &str) -> Option<Text> {
    let reasons: [(&[&str], Text); 9] = [
        (&["is open in another program"], Text::FileBusy),
        (&["is saving this file"], Text::FileLocked),
        (&["cannot be written to"], Text::FolderNotWritable),
        (&["Windows-1254"], Text::CannotEncode),
        (&["lacks the column"], Text::CallsHeaderBroken),
        (&["is not mapped"], Text::ColumnNotMapped),
        (&["needs a next date"], Text::NeedsDate),
        (&["has no \"", "\" column"], Text::ColumnNotInFile),
        (&["rows match", "refusing"], Text::ManyRowsMatch),
    ];
    reasons.into_iter().find(|(words, _)| words.iter().all(|w| msg.contains(w))).map(|(_, t)| t)
}

/// "Could not save" in `lang`, then the plain reason when one is known (see [`failure_reason`]) and the name of a
/// file held open; the card reads the reason back with [`super::save_failure`].
fn save_failed_text(lang: UiLanguage, e: &anyhow::Error) -> String {
    let why = failure_reason(e).and_then(SaveFailure::of).unwrap_or(SaveFailure::Other);
    let mut message = why.message(lang);
    if let (SaveFailure::FileBusy, Some(busy)) = (why, FileBusy::find(e)) {
        message.push_str(&format!(" ({})", busy.name()));
    }
    message
}

/// A list command's error in plain words: a changed list or call record, a file held open, a lock, a folder that
/// cannot be written to, a character that does not fit. Any other failure of the files says the details are in the
/// log, which has the whole chain. Refusals the user can act on are said in plain words too: a column that is not
/// mapped or not in the file, an outcome that needs a date, several rows matching the contact. The rules' other
/// refusals are English sentences: the English interface shows them, the Turkish one the log hint, so it never shows
/// English.
fn list_error_text(lang: UiLanguage, e: &LeadsError) -> String {
    let shown = e.to_string();
    if shown == STALE_KEY {
        return text(lang, Text::ListChanged).to_string();
    }
    if shown == STALE_CALL {
        return text(lang, Text::CallChanged).to_string();
    }
    let reason = match e {
        LeadsError::Other(err) => failure_reason(err),
        _ => reason_in_message(&shown),
    };
    match (reason, e, lang) {
        (Some(t), _, _) => text(lang, t).to_string(),
        (None, LeadsError::Other(_), _) | (None, _, UiLanguage::Tr) => text(lang, Text::SomethingWrong).to_string(),
        (None, _, UiLanguage::En) => shown,
    }
}

/// Why the contact did not follow a logged or corrected call, in plain words (as [`list_error_text`]); the leads
/// report it as text.
fn contact_reason_text(lang: UiLanguage, reason: &str) -> String {
    match (reason_in_message(reason), lang) {
        (Some(t), _) => text(lang, t).to_string(),
        (None, UiLanguage::En) => reason.to_string(),
        (None, UiLanguage::Tr) => text(lang, Text::SomethingWrong).to_string(),
    }
}

/// Records the outcome, note and next call in the archive folder's `call.json`.
fn archive_note(folder: &CallFolder, note: &StagedNote) {
    let result = folder.update_meta(|m| {
        m.outcome.clone_from(&note.outcome);
        m.note.clone_from(&note.note);
        m.next_call.clone_from(&note.next_call);
    });
    if let Err(e) = result {
        log::warn!("updating {}: {e:#}", folder.path().display());
    }
}

/// File names (without folders) for the list's sync-conflict banner.
fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect()
}

/// The name a card shows: the contact's, else the phone book's.
fn card_name(card: &super::Card) -> String {
    card.contact.as_ref().map(|c| c.name.clone()).or_else(|| card.phone_book_name.clone()).unwrap_or_default()
}

/// Seconds of audio in a WAV file.
fn wav_seconds(path: &Path) -> Option<f64> {
    let r = hound::WavReader::open(path).ok()?;
    Some(f64::from(r.duration()) / f64::from(r.spec().sample_rate.max(1)))
}

/// Result of processing one archive folder.
enum Processed {
    Done {
        transcript: PathBuf,
        summary: Option<String>,
        no_speech: bool,
    },
    /// The folder was finished before (another PC or an earlier run).
    AlreadyDone {
        transcript: Option<PathBuf>,
    },
    /// Another worker holds the folder.
    Busy,
}

/// Why a folder was not finished.
enum Failure {
    /// Stays `pending`: phone gone, engine not ready, recording not there yet.
    Retry(anyhow::Error),
    /// `call.json` says `failed: <reason>`.
    Fatal(anyhow::Error),
    /// `call.json` says `no-recording`: the phone has no recording of the call, so it is not searched for again.
    NoRecording,
    /// The number is personal (marked while the job ran, or before a pending folder was processed): nothing of the
    /// call is transcribed, the texts made so far are deleted, so is `call.wav` while the phone still has its copy
    /// ([`discard_audio`]), and the folder is closed.
    Personal,
}

/// Why call rows wait, in plain words for the activity list and the data warning: the reason, after the name of the
/// file another program holds open when that is the reason, so the user knows which file to close.
fn waiting_reason(lang: UiLanguage, reason: Text, held: Option<&str>) -> String {
    match held {
        Some(name) => format!("{name}: {}", text(lang, reason)),
        None => text(lang, reason).to_string(),
    }
}

/// Rows of cards closed without a note that `calls.csv` did not take. They wait in `calls.pending.csv`, or in
/// `calls.pending.more.csv` while that one is held open (see [`CallLog::write_rows`]), and are tried again on the tick
/// and at start-up, oldest first, so the follow-up rules still see these calls after a quit, a crash or a power cut.
/// A row `calls.csv` can never take goes to `calls.unsaved.csv` instead and holds back no other.
#[derive(Default)]
struct UnsavedRows {
    /// Rows not on disk: new ones until the next flush, and those no file took (the folder cannot be written to),
    /// which are given again with every try and logged at exit.
    rows: VecDeque<CallRecord>,
    /// Rows waiting in `calls.pending.csv` and `calls.pending.more.csv` after the last try.
    waiting: usize,
    /// When the next try is due.
    retry_at: Option<Instant>,
    /// The plain reason of the last failure, while rows wait.
    reason: Option<Text>,
    /// The name of the file another program held open at the last failure, while rows wait: the user must close that
    /// one, and it need not be `calls.csv` (Excel showing `calls.pending.csv`).
    held: Option<String>,
    /// The plain reason the last row was set aside in this session.
    set_aside: Option<Text>,
    /// `calls.unsaved.csv` existed at the last try: the data warning names it until the user deletes it.
    unsaved_file: bool,
}

/// Live lines of a call kept until `live.txt` can be written.
#[derive(Default)]
struct LiveLog {
    lines: Vec<postcall::TranscriptLine>,
    finished: bool,
    /// The card as it was at the last line: after it closes, its facts name the folder for `live.txt`.
    card: Option<super::Card>,
}

/// What the speech engine's restarts remember.
#[derive(Default)]
struct EngineRestart {
    /// A restart waits until the transcription going on is over (see [`Shared::restart_engine`]).
    pending: bool,
    /// When a settings change last restarted the engine.
    by_config: Option<Instant>,
    /// Restarts after a crash, for the limit.
    after_crash: VecDeque<Instant>,
}

/// Counts a transcription with the speech engine while it runs (see [`Shared::engine_in_use`]).
struct InUse<'a>(&'a AtomicUsize);

impl<'a> InUse<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The local end of the call watcher's stream. Dropping it ends the stream, and the watcher on the phone ends with
/// it.
struct WatcherStream(Child);

impl Drop for WatcherStream {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How the watcher's start-up ended.
enum Startup {
    /// READY, with the last call state the watcher reported before it: the watcher's first report of the phone's
    /// state comes from another thread on the phone and can overtake READY.
    Ready(Option<PhoneEvent>),
    End(SessionEnd),
}

/// The speech engine as a live session sees it: each request goes to the engine running at that moment. A session
/// that began with an engine that was then restarted (after a crash, or a settings change) so goes on with the new
/// one, and it does not keep a stopped engine's server alive.
struct CurrentEngine(Weak<Shared>);

impl CurrentEngine {
    fn engine(&self) -> Result<Arc<dyn Transcriber>> {
        self.0
            .upgrade()
            .and_then(|sh| lock(&sh.engine).clone())
            .ok_or_else(|| TranscribeError::Gone("no speech engine is running".into()).into())
    }
}

impl Transcriber for CurrentEngine {
    fn transcribe(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.engine()?.transcribe(samples, opts)
    }

    fn transcribe_live(&self, samples: &[f32], opts: &TranscribeOptions) -> Result<Vec<Segment>> {
        self.engine()?.transcribe_live(samples, opts)
    }

    fn describe(&self) -> String {
        self.engine().map_or_else(|_| "none".into(), |e| e.describe())
    }
}

/// When a call's audio can have begun and ended, from its `call.json`, in Unix seconds of this computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CallWindow {
    /// First ring (incoming) or dialling (outgoing).
    started: i64,
    /// When an incoming call was answered: its recording begins then.
    answered: Option<i64>,
    ended: Option<i64>,
    duration: Option<i64>,
    incoming: bool,
}

impl CallWindow {
    fn of(meta: &CallMeta) -> Self {
        let ts =
            |t: &Option<String>| t.as_deref().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.timestamp());
        Self {
            started: meta.started().unwrap_or_else(Local::now).timestamp(),
            answered: ts(&meta.answer),
            ended: ts(&meta.end),
            duration: meta.duration_sec.map(i64::from),
            incoming: meta.direction == Direction::Incoming,
        }
    }
}

/// The recording of a call; never one in `taken` (archived for another call), so one file never goes to two calls.
///
/// The recorder names a recording after the moment the call's audio began (`call_<yyMMdd_HHmmss>`): dialling for an
/// outgoing call, answering for an incoming one. The recording named nearest to that moment, from 5 s before to 30 s
/// after it (90 s after the first ring when the answer time is unknown), and not after the call's end, is the call's.
/// A call joined midway began before its noted start: then a recording begun earlier that was still being written
/// when the call ended is taken. A file without a time in its name is matched by its last change: the oldest one not
/// older than the call and, when the call's end or length is known, not finished long after it.
fn pick_recording(files: Vec<RemoteFile>, call: CallWindow, taken: &HashSet<String>) -> Option<RemoteFile> {
    let files: Vec<RemoteFile> = files.into_iter().filter(|f| !taken.contains(&f.path)).collect();
    let anchor = if call.incoming { call.answered.unwrap_or(call.started) } else { call.started };
    let late = if call.incoming && call.answered.is_none() { RING_ALLOWANCE_SECS } else { RECORDING_LATE_SECS };
    let earliest = anchor - RECORDING_EARLY_SECS;
    let latest = call.ended.map_or(anchor + late, |end| (anchor + late).min(end + RECORDING_EARLY_SECS));
    let named = files
        .iter()
        .filter_map(|f| f.started.map(|s| (f, s)))
        .filter(|(_, s)| (earliest..=latest).contains(s))
        .min_by_key(|(_, s)| (s - anchor).abs())
        .map(|(f, _)| f.clone());
    if named.is_some() {
        return named;
    }
    let spanning = call.ended.and_then(|end| {
        files
            .iter()
            .filter(|f| f.started.is_some_and(|s| s < earliest) && f.mtime >= end - RECORDING_EARLY_SECS)
            .max_by_key(|f| f.started)
            .cloned()
    });
    if spanning.is_some() {
        return spanning;
    }
    let not_before = call.started - RECORDING_EARLY_SECS;
    let not_after = call.ended.or(call.duration.map(|d| call.started + d)).map(|t| t + RECORDING_SLACK_SECS);
    files
        .into_iter()
        .filter(|f| f.started.is_none() && f.mtime >= not_before && not_after.is_none_or(|t| f.mtime <= t))
        .min_by_key(|f| f.mtime)
}

/// The earliest call start the sweep reads from the phone's call log: the newest archived call (`folders`, oldest
/// first), at most back to `horizon` ([`archive::sweep_horizon`]), less a margin for the same call. No later sweep
/// reads further back, since folders are only added and the horizon moves forward: a recording begun before it is one
/// no sweep will queue.
fn sweep_floor(folders: &[archive::Listed], horizon: DateTime<Local>) -> DateTime<Local> {
    folders.last().map_or(horizon, |l| l.start.max(horizon)) - chrono::Duration::seconds(archive::SAME_CALL_SECS + 60)
}

/// Where the sweep reads from: the floor `held` since a connect while no sweep has completed, else the
/// [`sweep_floor`] of `folders`. A sweep that failed at connect (the call log could not be read) is tried again
/// later; by then the calls of this session have folders, and their floor would skip the calls made while the phone
/// was away (a weekend). Never further back than `horizon`.
fn sweep_since(
    held: Option<DateTime<Local>>,
    folders: &[archive::Listed],
    horizon: DateTime<Local>,
) -> DateTime<Local> {
    let floor = sweep_floor(folders, horizon);
    held.map_or(floor, |held| held.max(sweep_floor(&[], horizon)).min(floor))
}

/// Whether a card's call was joined midway: the watcher connected during it, so its recording holds the backlog of
/// a call this computer did not see begin. Its card has no direction then, or the tracker's start, which lies before
/// the connection (`connected_at`); a call that rang or was dialled while connected started after it.
fn joined_midway(direction_unknown: bool, started: DateTime<Local>, connected_at: Option<DateTime<Local>>) -> bool {
    direction_unknown || connected_at.is_some_and(|t| started < t)
}

/// The recordings on the phone the cleanup looks at: written by the recorder (`call_…`, with the time in the name),
/// finished more than [`archive::NO_RECORDING_AFTER`] ago (no new call searches for one that old), named by no folder
/// (`named`) and kept for no archived call without audio (`keep`, see [`keeps_its_recording`] and [`kept_for`]).
/// Whether one of them goes is [`expendable_recordings`]'s call. Times are Unix seconds.
fn cleanup_candidates<'a>(
    files: &'a [RemoteFile],
    named: &HashSet<String>,
    keep: &[CallWindow],
    now: i64,
) -> Vec<&'a RemoteFile> {
    let kept: HashSet<&str> =
        keep.iter().flat_map(|call| kept_for(files, *call, named)).map(|f| f.path.as_str()).collect();
    files
        .iter()
        .filter(|f| is_recorder_file(&f.path) && f.started.is_some())
        .filter(|f| now - f.mtime >= archive::NO_RECORDING_AFTER.num_seconds())
        .filter(|f| !named.contains(&f.path) && !kept.contains(f.path.as_str()))
        .collect()
}

/// Whether the call log can still tell what a recording that finished at `mtime` was: it finished at most
/// [`EXPENDABLE_MAX_SECS`] ago. The phone keeps only so many call-log rows per SIM card (500 on stock Android) and
/// the user can delete rows, so after a while the row of a recording's own call may be gone while an unanswered try on
/// the other SIM card next to it stays. An older recording is never deleted by what the call log shows.
fn call_log_places(f: &RemoteFile, now: i64) -> bool {
    now - f.mtime <= EXPENDABLE_MAX_SECS
}

/// Of the [`cleanup_candidates`], the recordings that go: the call log shows them as the recording of a call nobody
/// talked in (no talk time: an unanswered try) or of a personal number (`personal`, which answers `false` while that
/// is not known), and nothing else. A recording goes only when a call-log row fits it ([`fits_recording`]: its name
/// and its last change both agree with the row, so a name read in another time zone fits nothing) and every row
/// around it ([`around_recording`]) is such a call: a redial after an unanswered try, or a call waiting during a
/// conversation, keeps it. Only recordings the call log still places go ([`call_log_places`]). Every other recording
/// stays on the phone: one of a call the sweep never reached, one archived by another computer, one whose folder was
/// lost or never made. Muhatap never deletes a recording because no call claims it; a recording no folder names is not
/// proof that nobody needs it.
fn expendable_recordings(
    candidates: &[&RemoteFile],
    rows: &[CallLogRow],
    personal: impl Fn(&str) -> bool,
    now: i64,
) -> Vec<String> {
    candidates
        .iter()
        .filter(|f| call_log_places(f, now))
        .filter(|f| {
            let Some(started) = f.started else { return false };
            let near: Vec<&CallLogRow> = rows.iter().filter(|r| around_recording(f, started, r)).collect();
            near.iter().any(|r| fits_recording(f, started, r))
                && near.iter().all(|r| r.duration == 0 || (!r.number.is_empty() && personal(&r.number)))
        })
        .map(|f| f.path.clone())
        .collect()
}

/// Whether a call-log row (on the computer's clock) is the call of a recording named after `started`: the name lies
/// from [`FIT_SLACK_SECS`] before the call's start to its ring time after it (an incoming call is recorded from its
/// answer), and the recording's last change from the call's talk time after its start to its ring time, talk time
/// and the merge after it.
fn fits_recording(f: &RemoteFile, started: i64, row: &CallLogRow) -> bool {
    let at = row.date_ms.div_euclid(1000);
    let talk = i64::from(row.duration);
    (at - FIT_SLACK_SECS..=at + RING_ALLOWANCE_SECS + FIT_SLACK_SECS).contains(&started)
        && (at + talk - FIT_SLACK_SECS..=at + RING_ALLOWANCE_SECS + talk + MERGE_SLACK_SECS).contains(&f.mtime)
}

/// Whether a call-log row's call (from its start to the end of its ring, talk time and the merge) overlaps a
/// recording's own time (from its name to its last change), give or take [`FIT_SLACK_SECS`]. The recorder writes a
/// file only while a call is on, and the name, the last change and the rows are on the same clock, so every call whose
/// audio may be in the file overlaps it (a redial recorded into the same file, a call waiting during the
/// conversation); a call before or after it does not.
fn around_recording(f: &RemoteFile, started: i64, row: &CallLogRow) -> bool {
    let at = row.date_ms.div_euclid(1000);
    let end = at + RING_ALLOWANCE_SECS + i64::from(row.duration) + MERGE_SLACK_SECS;
    at <= started.max(f.mtime) + FIT_SLACK_SECS && end >= started.min(f.mtime) - FIT_SLACK_SECS
}

/// A file the phone's recorder wrote (`call_…`); the cleanup deletes no other file.
fn is_recorder_file(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|name| name.starts_with("call_"))
}

/// Whether an archived call keeps the recordings that fit it on the phone ([`kept_for`]): it has no audio and is not
/// done. A pending call is still looking for its recording; a call closed as having none, or given up, may have been
/// closed wrongly (a search that missed the file, a recording matched to the wrong call and taken away from it by
/// hand): its recording, if the phone still has one, is never deleted, since Muhatap cannot tell which of the two was
/// wrong and the phone holds the only copy. A done call without audio was never to be transcribed after the call
/// (only its live text is kept), so its recording goes as before.
fn keeps_its_recording(state: &ArchiveState, has_audio: bool) -> bool {
    !has_audio && *state != ArchiveState::Done
}

/// The recordings that an archived call keeping its recording ([`keeps_its_recording`]) keeps on the phone: the one
/// [`pick_recording`] would take, and every other recording begun from [`KEEP_SLACK_SECS`] before the call to that
/// long after its end (its start and ring time when the end is not known), by its name or by its last change (which
/// does not depend on the time zone the name was read in). The match is loose on purpose: the
/// phone's clock may be off the computer's, a call joined midway or a folder whose `call.json` cannot be read gives
/// only rough times, and keeping a recording too many costs only space on the phone. Recordings another folder
/// names (`named`) are that folder's.
fn kept_for<'a>(files: &'a [RemoteFile], call: CallWindow, named: &HashSet<String>) -> Vec<&'a RemoteFile> {
    let picked = pick_recording(files.to_vec(), call, named).map(|f| f.path);
    let end = call.ended.or(call.duration.map(|d| call.started + d)).unwrap_or(call.started).max(call.started);
    let near = (call.started - KEEP_SLACK_SECS)..=(end + RING_ALLOWANCE_SECS + KEEP_SLACK_SECS);
    files
        .iter()
        .filter(|f| !named.contains(&f.path))
        .filter(|f| {
            picked.as_deref() == Some(f.path.as_str())
                || near.contains(&f.started.unwrap_or(f.mtime))
                || near.contains(&f.mtime)
        })
        .collect()
}

/// How far back the phone cleanup lists archive folders: [`PHONE_CLEANUP_DAYS`], or further when the phone still
/// holds an older recording of the recorder, so that the folder naming it or fitting it is seen. A day of margin
/// covers a call that rang, or was joined, well before its recording began.
fn cleanup_since(files: &[RemoteFile], now: DateTime<Local>) -> DateTime<Local> {
    let usual = now - chrono::Duration::days(PHONE_CLEANUP_DAYS);
    files
        .iter()
        .filter(|f| is_recorder_file(&f.path))
        .map(|f| f.started.unwrap_or(f.mtime).min(f.mtime))
        .min()
        .and_then(|t| DateTime::from_timestamp(t - 86_400, 0))
        .map_or(usual, |t| t.with_timezone(&Local).min(usual))
}

/// What the archive says about the recordings on the phone, for the phone cleanup ([`phone_claims`]).
#[derive(Debug, Default)]
struct PhoneClaims {
    /// Recordings a folder names (`phone_recording`).
    named: HashSet<String>,
    /// Calls that keep the recordings that fit them ([`kept_for`]).
    keep: Vec<CallWindow>,
    /// Of `keep`, the calls closed without audio (no recording found, given up) and the folders whose `call.json`
    /// cannot be read, with the folder and why: a recording kept for one of them is reported in the log.
    report: Vec<(CallWindow, PathBuf, String)>,
    /// Folders with audio whose recording the phone still has: (folder, the recording on the phone, its size there).
    archived: Vec<(CallFolder, String, u64)>,
}

/// Reads the archive `folders` for the phone cleanup. A folder whose `call.json` cannot be read (a failed write, a
/// hand edit saved with a byte-order mark) keeps every recording begun near the time in its name, as a call of
/// unknown state. Folders that began before [`PHONE_CLEANUP_DAYS`] are read only when a recording on the phone
/// (`files`) lies within a day of them: one recording kept for good moves the listing back to it
/// ([`cleanup_since`]), and every run would read the whole archive otherwise.
fn phone_claims(folders: &[archive::Listed], files: &[RemoteFile], now: DateTime<Local>) -> PhoneClaims {
    let usual = (now - chrono::Duration::days(PHONE_CLEANUP_DAYS)).timestamp();
    let near_old: Vec<(i64, i64)> = files
        .iter()
        .filter(|f| is_recorder_file(&f.path))
        .map(|f| (f.started.unwrap_or(f.mtime).min(f.mtime) - 86_400, f.mtime + 86_400))
        .filter(|(from, _)| *from < usual)
        .collect();
    let on_phone: HashMap<&str, u64> = files.iter().map(|f| (f.path.as_str(), f.size)).collect();
    let mut claims = PhoneClaims::default();
    for listed in folders {
        let start = listed.start.timestamp();
        if start < usual && !near_old.iter().any(|(from, to)| (*from..=*to).contains(&start)) {
            continue;
        }
        let folder = &listed.folder;
        let has_audio = folder.has_audio();
        let meta = match folder.read_meta() {
            Ok(meta) => meta,
            Err(e) => {
                let window = CallWindow { started: start, answered: None, ended: None, duration: None, incoming: true };
                claims.keep.push(window);
                let audio = if has_audio { "call.wav is there" } else { "no audio" };
                let why = format!("call.json cannot be read: {e:#}, {audio}");
                claims.report.push((window, folder.path().to_path_buf(), why));
                continue;
            }
        };
        if keeps_its_recording(&meta.state, has_audio) {
            let mut window = CallWindow::of(&meta);
            if meta.started().is_none() {
                window.started = start;
            }
            claims.keep.push(window);
            if meta.state != ArchiveState::Pending {
                let why = format!("{}, no audio", String::from(meta.state.clone()));
                claims.report.push((window, folder.path().to_path_buf(), why));
            }
        }
        let Some(remote) = meta.phone_recording else { continue };
        if has_audio && let Some(&size) = on_phone.get(remote.as_str()) {
            claims.archived.push((folder.clone(), remote.clone(), size));
        }
        claims.named.insert(remote);
    }
    claims
}

/// Whether the phone's recorder is wanted: calls are transcribed live or after the call. It records every call
/// while it runs, so with transcription off the phone would fill up with recordings nothing takes.
fn records(cfg: &Config) -> bool {
    let t = &cfg.transcription;
    t.enabled && (t.live || t.after_call)
}

/// A `failed` reason that came from the speech engine, not from the recording: such a call is tried again. A
/// recording the engine refused several times ("response failed") stays failed. v0.1 also failed 48 kHz recordings,
/// which are read now.
fn engine_failure(reason: &str) -> bool {
    let r = reason.to_lowercase();
    if r.contains("speech engine response failed") {
        return false;
    }
    r.contains("whisper-server") || r.contains("speech engine") || r.contains("expected 16 khz 16-bit pcm, got 48000")
}

/// The card's text for a call that stays pending: the speech engine's turn or the phone's.
fn retry_text(lang: UiLanguage, e: &anyhow::Error) -> String {
    if TranscribeError::find(e).is_none() {
        return text(lang, Text::TranscriptPending).to_string();
    }
    match lang {
        UiLanguage::Tr => "Döküm sonra çıkarılacak: konuşma motoru hazır değil".into(),
        UiLanguage::En => "Will be transcribed later: the speech engine is not ready".into(),
    }
}

/// The card's text for a call whose transcript could not be made; the reason is in the log.
fn failed_text(lang: UiLanguage) -> String {
    let details = match lang {
        UiLanguage::Tr => "ayrıntı günlükte",
        UiLanguage::En => "details in the log",
    };
    format!("{} ({details})", text(lang, Text::TranscriptFailed))
}

/// The label of lines from a one-channel recording, where the speakers cannot be told apart.
fn neutral_label(lang: UiLanguage) -> &'static str {
    match lang {
        UiLanguage::Tr => "İki taraf",
        UiLanguage::En => "Both sides",
    }
}

/// Waits for the watcher's READY. What it says before (its own start-up messages) goes to the log and, when it never
/// gets ready, into the error. A call state it reports before READY is kept for [`Shared::run_watcher`]: the
/// watcher's first report can overtake READY, and dropping it left a call going on at connect time without a card.
fn wait_ready(
    events: &Receiver<PhoneEvent>,
    wake: &Receiver<()>,
    is_shutdown: impl Fn() -> bool,
) -> Result<Startup, PhoneError> {
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut said: VecDeque<String> = VecDeque::new();
    let mut early = None;
    let mut note = |line: String| {
        said.push_back(line);
        if said.len() > 5 {
            said.pop_front();
        }
    };
    let not_ready = |said: &VecDeque<String>| PhoneError::WatcherNotReady {
        detail: said.iter().map(String::as_str).collect::<Vec<_>>().join(" | "),
    };
    loop {
        if is_shutdown() {
            return Ok(Startup::End(SessionEnd::Stop));
        }
        if wake.try_recv().is_ok() {
            return Ok(Startup::End(SessionEnd::Reconnect));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            drop(note);
            return Err(not_ready(&said));
        }
        match events.recv_timeout(left.min(Duration::from_millis(500))) {
            Ok(PhoneEvent::Ready) => return Ok(Startup::Ready(early)),
            Ok(PhoneEvent::Info(t)) => {
                log::info!("phone: {t}");
                note(t);
            }
            Ok(PhoneEvent::Connected(s)) => log::debug!("watcher stream started for {s}"),
            Ok(PhoneEvent::Disconnected(why)) => {
                if !why.is_empty() {
                    note(why);
                }
                drop(note);
                return Err(not_ready(&said));
            }
            Ok(state @ (PhoneEvent::Ringing(_) | PhoneEvent::Offhook(_) | PhoneEvent::Idle)) => {
                log::debug!("phone state before READY kept: {state:?}");
                early = Some(state);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                drop(note);
                return Err(not_ready(&said));
            }
        }
    }
}

/// A call tracker note this old is a leftover, not the call going on now.
const JOINED_NOTE_MAX_AGE: chrono::TimeDelta = chrono::TimeDelta::hours(6);

/// What is known of a call that was going on when the phone connected: the call tracker's note when there is one,
/// otherwise only the watcher's number (usually empty), and the start is the moment of connecting.
fn joined_call_from(noted: Option<CurrentCall>, reported: String, now: DateTime<Local>) -> JoinedCall {
    match noted.filter(|c| now - c.started < JOINED_NOTE_MAX_AGE) {
        Some(c) => JoinedCall {
            number: if c.number.is_empty() { reported } else { c.number },
            direction: Some(if c.incoming { Direction::Incoming } else { Direction::Outgoing }),
            started: c.started,
            answered_at: c.answered,
        },
        None => JoinedCall { number: reported, direction: None, started: now, answered_at: None },
    }
}

/// `transcript.txt`: a small header, a blank line, then the lines.
fn transcript_text(meta: &CallMeta, body: &str) -> String {
    let started = meta.started().map(|t| t.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
    let direction = match meta.direction {
        Direction::Incoming => "incoming",
        Direction::Outgoing => "outgoing",
    };
    let mut text =
        format!("Number: {}\nName: {}\nStarted: {started}\nDirection: {direction}\n", meta.number, meta.name);
    if let Some(d) = meta.duration_sec {
        text.push_str(&format!("Duration: {d} s\n"));
    }
    text.push('\n');
    text.push_str(body);
    text
}

/// What a running demo call looks like to the effect executors.
#[derive(Clone)]
struct SimState {
    call: SimulatedCall,
    duration_sec: u32,
}

enum SessionEnd {
    /// The phone stream ended; retry with backoff.
    Disconnected(PhoneError),
    /// The user asked for an immediate reconnect.
    Reconnect,
    /// Shutting down.
    Stop,
}

pub(super) struct Shared {
    state: Arc<Mutex<AppState>>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    paths: Paths,
    config: RwLock<Config>,
    machine: Mutex<CallMachine>,
    deps: Mutex<Deps>,
    /// The connected phone, if any.
    device: Mutex<Option<Device>>,
    /// Phone address book of the current connection: number key → display name.
    phone_book: Mutex<HashMap<String, String>>,
    engine: Mutex<Option<Arc<dyn Transcriber>>>,
    engine_gen: AtomicU64,
    lives: Mutex<HashMap<u64, LiveSession>>,
    sim: Mutex<Option<SimState>>,
    /// Cards created by a demo call: their audio, duration and recording come from the demo, not the phone.
    demo_cards: Mutex<HashMap<u64, SimState>>,
    /// Live lines per card, until `live.txt` is written.
    live_logs: Mutex<HashMap<u64, LiveLog>>,
    /// The archive folder of each card.
    archives: Mutex<HashMap<u64, CallFolder>>,
    /// The sweep and pending-queue worker runs (one at a time).
    archive_worker: AtomicBool,
    /// A sweep has completed since the phone connected: the calls made while it was away have their folders, and the
    /// worker stops sweeping until the next connect or [`Self::unsweep`].
    swept: AtomicBool,
    /// Phone recordings already reported as kept for a call closed without audio ([`keeps_its_recording`]): the
    /// cleanup runs every few minutes, the warning goes to the log once while Muhatap runs.
    kept_reported: Mutex<HashSet<String>>,
    /// A call went untranscribed because a list it is judged by could not be read ([`Self::unsweep`]): the next
    /// completed sweep does not count, one after it does.
    resweep: AtomicBool,
    /// The call going on was looked up while such a list could not be read: its end unsweeps once more, so that a
    /// sweep that ran during the call (before its call-log entry existed) does not count either.
    unjudged_call: AtomicBool,
    /// The [`sweep_floor`] taken at connect, before the session's live calls add folders; the sweep reads from it
    /// until one completes ([`sweep_since`]). `None` once a sweep has completed.
    sweep_held: Mutex<Option<DateTime<Local>>>,
    /// When the current phone session's watcher started: a call that began earlier was joined midway.
    connected_at: Mutex<Option<DateTime<Local>>>,
    shutting_down: AtomicBool,
    wake: Sender<()>,
    /// Feeds `DetailView::revision`; every detail load takes the next number.
    detail_rev: AtomicU64,
    /// Feeds `RecordingsView::revision`.
    recordings_rev: AtomicU64,
    /// The id of the [`Command::List`] being handled (0: none); the notice it ends with carries it.
    list_command: AtomicU64,
    /// The contacts file's modified time the list was last built from (`None`: the file did not exist or could not
    /// be read then). Compared with the file every tick, independent of the `ContactBook` the cards use.
    list_mtimes: Mutex<ListSourceTimes>,
    /// The local date used for the current follow-up snapshot.
    list_date: Mutex<NaiveDate>,
    /// When the last list build failed: the time to read the file again even if it did not change.
    list_retry_at: Mutex<Option<Instant>>,
    /// `config.toml` as last read or written by the core, to tell a hand edit from our own save.
    disk: Mutex<DiskConfig>,
    /// The configuration the UI last sent (its copy): a field the UI did not change keeps the core's value.
    ui_base: Mutex<Config>,
    /// When `config.toml` is compared with [`Shared::disk`] next.
    config_check_at: Mutex<Instant>,
    /// When the pending queue is retried next while the phone is connected, and the wait after that.
    pending_retry: Mutex<(Instant, Duration)>,
    /// Cards whose after-call job runs.
    after_calls: Mutex<HashSet<u64>>,
    /// Transcriptions of whole calls going on (they hold the speech engine).
    transcribing: AtomicUsize,
    engine_restart: Mutex<EngineRestart>,
    /// Calls the engine answered with an error in this run, and how often.
    transcribe_failures: Mutex<HashMap<PathBuf, u32>>,
    /// The phone helpers are being checked after a call.
    helper_check: AtomicBool,
    /// The one-channel recording notice was shown.
    mono_noted: AtomicBool,
    /// Call rows waiting for `calls.csv`.
    unsaved: Mutex<UnsavedRows>,
    /// Held while the waiting rows are written, so no row is written twice.
    unsaved_flush: Mutex<()>,
}

/// What the core last read from, or wrote to, `config.toml`.
struct DiskConfig {
    mtime: Option<SystemTime>,
    /// The file's meaning then (defaults included).
    base: Config,
}

/// Three-way merge of configurations, field by field: where `theirs` differs from `base` it wins, otherwise `ours`
/// is kept. So a settings save keeps a hand edit of another field, and a hand edit keeps the address the core
/// remembered. Falls back to `theirs` when a value cannot be represented (it never happens with [`Config`]).
fn merge_config(base: &Config, ours: &Config, theirs: &Config) -> Config {
    fn merge(base: &serde_json::Value, ours: &mut serde_json::Value, theirs: &serde_json::Value) {
        use serde_json::Value;
        match (base, &mut *ours, theirs) {
            (Value::Object(b), Value::Object(o), Value::Object(t)) => {
                // A key `theirs` dropped is dropped.
                o.retain(|k, _| t.contains_key(k) || !b.contains_key(k));
                for (k, tv) in t {
                    match (b.get(k), o.get_mut(k)) {
                        (Some(bv), Some(ov)) => merge(bv, ov, tv),
                        (None, _) | (_, None) => {
                            o.insert(k.clone(), tv.clone());
                        }
                    }
                }
            }
            _ => {
                if base != theirs {
                    *ours = theirs.clone();
                }
            }
        }
    }
    let (Ok(b), Ok(mut o), Ok(t)) =
        (serde_json::to_value(base), serde_json::to_value(ours), serde_json::to_value(theirs))
    else {
        return theirs.clone();
    };
    merge(&b, &mut o, &t);
    serde_json::from_value(o).unwrap_or_else(|_| theirs.clone())
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Creates the shared core state and starts its threads.
pub(super) fn start(
    config: Config,
    paths: Paths,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> (Arc<Mutex<AppState>>, Sender<Command>, Vec<JoinHandle<()>>) {
    let (cmd_tx, cmd_rx) = unbounded::<Command>();
    let (wake_tx, wake_rx) = unbounded::<()>();
    let shared = Shared::new(config, paths, repaint, wake_tx);
    let state = shared.state.clone();

    let mut handles = Vec::new();
    let sh = shared.clone();
    handles.extend(spawn("muhatap-connection", move || sh.connection_loop(&wake_rx)));
    let sh = shared;
    handles.extend(spawn("muhatap-commands", move || sh.command_loop(&cmd_rx)));
    (state, cmd_tx, handles)
}

impl Shared {
    /// The core's state for `config` before any thread runs; `wake` wakes the connection thread.
    fn new(config: Config, paths: Paths, repaint: Arc<dyn Fn() + Send + Sync>, wake: Sender<()>) -> Arc<Self> {
        let state = Arc::new(Mutex::new(AppState::new(config.clone())));
        let machine = CallMachine::new(MachineConfig::from(&config));
        let disk = DiskConfig { mtime: file_mtime(&paths.config_file), base: config.clone() };
        Arc::new(Shared {
            state,
            repaint,
            paths,
            ui_base: Mutex::new(config.clone()),
            config: RwLock::new(config),
            machine: Mutex::new(machine),
            deps: Mutex::new(Deps::default()),
            device: Mutex::new(None),
            phone_book: Mutex::new(HashMap::new()),
            engine: Mutex::new(None),
            engine_gen: AtomicU64::new(0),
            lives: Mutex::new(HashMap::new()),
            sim: Mutex::new(None),
            demo_cards: Mutex::new(HashMap::new()),
            live_logs: Mutex::new(HashMap::new()),
            archives: Mutex::new(HashMap::new()),
            archive_worker: AtomicBool::new(false),
            swept: AtomicBool::new(false),
            kept_reported: Mutex::new(HashSet::new()),
            resweep: AtomicBool::new(false),
            unjudged_call: AtomicBool::new(false),
            sweep_held: Mutex::new(None),
            connected_at: Mutex::new(None),
            shutting_down: AtomicBool::new(false),
            wake,
            detail_rev: AtomicU64::new(0),
            recordings_rev: AtomicU64::new(0),
            list_command: AtomicU64::new(0),
            list_mtimes: Mutex::new(ListSourceTimes::default()),
            list_date: Mutex::new(Local::now().date_naive()),
            list_retry_at: Mutex::new(None),
            disk: Mutex::new(disk),
            config_check_at: Mutex::new(Instant::now() + CONFIG_CHECK_EVERY),
            pending_retry: Mutex::new((Instant::now() + PENDING_RETRY_MIN, PENDING_RETRY_MIN)),
            after_calls: Mutex::new(HashSet::new()),
            transcribing: AtomicUsize::new(0),
            engine_restart: Mutex::new(EngineRestart::default()),
            transcribe_failures: Mutex::new(HashMap::new()),
            helper_check: AtomicBool::new(false),
            mono_noted: AtomicBool::new(false),
            unsaved: Mutex::new(UnsavedRows::default()),
            unsaved_flush: Mutex::new(()),
        })
    }
}

impl Shared {
    // ---- small helpers -------------------------------------------------------------------------------------

    fn cfg(&self) -> Config {
        self.config.read().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn is_shutdown(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Sleeps `d` in short slices; returns `false` when the core is shutting down.
    fn sleep(&self, d: Duration) -> bool {
        let end = Instant::now() + d;
        loop {
            if self.is_shutdown() {
                return false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    fn repaint(&self) {
        (self.repaint)();
    }

    /// Shows the line in the activity list in the UI language and logs it in English, without the name (the logger
    /// masks the number).
    fn activity(&self, line: Activity) {
        log::info!("{}", line.render(i18n::t(UiLanguage::En, line.key), false));
        let shown = line.render(i18n::t(self.cfg().ui_language, line.key), true);
        {
            let mut s = lock(&self.state);
            s.activity.push_back(format!("{} {shown}", Local::now().format("%H:%M:%S")));
            while s.activity.len() > ACTIVITY_MAX {
                s.activity.pop_front();
            }
        }
        self.repaint();
    }

    fn set_connection(&self, c: Connection) {
        {
            let mut s = lock(&self.state);
            if s.connection == c {
                return;
            }
            s.connection = c;
        }
        self.repaint();
    }

    fn set_engine(&self, e: EngineState) {
        {
            let mut s = lock(&self.state);
            if s.engine == e {
                return;
            }
            s.engine = e;
        }
        self.repaint();
    }

    fn set_contacts_count(&self, n: usize) {
        lock(&self.state).contacts_count = n;
    }

    fn card_snapshot(&self, id: u64) -> Option<super::Card> {
        lock(&self.machine).card(id).cloned()
    }

    fn message(self: &Arc<Self>, card: u64, text: String) {
        self.dispatch(Event::Message { card, text });
    }

    fn e164(&self, number: &str, cc: &str) -> String {
        if number.is_empty() {
            return String::new();
        }
        number::to_e164(number, cc).unwrap_or_else(|| number.to_string())
    }

    fn transcribe_options(cfg: &Config) -> TranscribeOptions {
        TranscribeOptions {
            language: cfg.transcription.language.clone(),
            prompt: cfg.transcription.prompt.clone(),
            plus_room_counts: cfg.profile.plus_room_counts,
        }
    }

    // ---- state machine plumbing ----------------------------------------------------------------------------

    /// Applies an event, publishes the cards and executes the resulting effects. Called from any thread.
    fn dispatch(self: &Arc<Self>, ev: Event) {
        self.dispatch_from(ev, false);
    }

    /// Like [`Self::dispatch`]; with `demo`, cards the event creates are bound to the running demo call before its
    /// effects (live transcript, duration, recording) run.
    fn dispatch_from(self: &Arc<Self>, ev: Event, demo: bool) {
        let is_tick = matches!(ev, Event::Tick);
        let (fx, changed, new_cards) = {
            let mut m = lock(&self.machine);
            let before: Vec<u64> = m.cards().iter().map(|c| c.id).collect();
            let fx = m.handle(ev, Local::now());
            let new_cards: Vec<u64> = m.cards().iter().map(|c| c.id).filter(|id| !before.contains(id)).collect();
            if demo {
                m.mark_demo(&new_cards);
            }
            let changed = !is_tick || m.cards().len() != before.len() || !fx.is_empty();
            if changed {
                let mut st = lock(&self.state);
                st.cards = m.visible_cards();
                st.call_in_progress = m.busy();
            }
            (fx, changed, new_cards)
        };
        if demo
            && !new_cards.is_empty()
            && let Some(sim) = lock(&self.sim).clone()
        {
            let mut bound = lock(&self.demo_cards);
            for id in new_cards {
                bound.insert(id, sim.clone());
            }
        }
        if changed {
            self.repaint();
        }
        self.run_effects(fx);
    }

    fn run_effects(self: &Arc<Self>, fx: Vec<Effect>) {
        for e in fx {
            match e {
                Effect::Activity(line) => self.activity(line),
                Effect::StartLive { card } => self.start_live(card),
                Effect::StopLive { card, delay } => self.stop_live(card, delay),
                Effect::ReadDuration { card, number, since } => self.read_duration(card, number, since),
                Effect::AfterCall(job) => self.after_call(job),
                // A demo call never writes to the user's call log.
                Effect::LogUnsaved(card) if card.demo => {}
                Effect::LogUnsaved(card) => self.log_unsaved(&card),
                Effect::SaveRecord { card, note, previous } => self.save_record(&card, &note, previous.as_ref()),
                Effect::ArchiveNote { folder, note } => archive_note(&CallFolder::at(folder), &note),
            }
        }
    }

    /// Looks a number up in the user's files and the phone book. Refreshes the contacts file first.
    fn lookup(&self, number: &str) -> Lookup {
        let cfg = self.cfg();
        let cc = cfg.default_country_code.as_str();
        let mut contacts_stale = false;
        let (personal, personal_unknown, mut contact, recent_calls, count) = {
            let mut d = lock(&self.deps);
            for e in d.fill(&cfg, &self.paths) {
                log::warn!("{e}");
            }
            if let Some(b) = d.contacts.as_mut()
                && let Err(e) = b.refresh()
            {
                // The last good rows stay, but a contact added since is not among them.
                log::warn!("refreshing contacts: {e:#}");
                contacts_stale = true;
            }
            let (personal, personal_unknown) = d.personal(number);
            let contact = if number.is_empty() {
                None
            } else {
                d.contacts.as_ref().and_then(|b| b.find(number).map(|c| contact_view(b, c, &cfg.contacts)))
            };
            let recent = match (&d.calls, number.is_empty()) {
                (Some(l), false) => l.recent_for(number, cc, 3).unwrap_or_else(|e| {
                    log::warn!("reading the call log: {e:#}");
                    Vec::new()
                }),
                _ => Vec::new(),
            };
            (personal, personal_unknown, contact, recent, d.contacts.as_ref().map(ContactBook::len))
        };
        if let Some(view) = contact.as_mut() {
            self.fill_followup(view, number);
        }
        if let Some(n) = count {
            self.set_contacts_count(n);
        }
        let t = &cfg.transcription;
        let contacts_unknown = count.is_none() || contacts_stale;
        if t.enabled && t.after_call && (personal_unknown || (t.contacts_only && contacts_unknown)) {
            self.unjudged_call.store(true, Ordering::SeqCst);
            self.unsweep();
        }
        let phone_book_name = if number.is_empty() {
            None
        } else {
            let key = number::key(number, cc);
            (!key.is_empty()).then(|| lock(&self.phone_book).get(&key).cloned()).flatten()
        };
        let display_number = if number.is_empty() { String::new() } else { number::display(number, cc) };
        Lookup { personal, personal_unknown, contact, phone_book_name, recent_calls, display_number }
    }

    /// A call is going untranscribed because a list it is judged by cannot be read (the personal list, or the
    /// contacts with "contacts only"): it gets no folder now, and only the sweep archives it, once the list reads
    /// again. Until then the phone session counts as not swept, and the worker sweeps again from before the call
    /// ([`Self::hold_sweep_floor`]). Its recording stays on the phone meanwhile: the cleanup deletes only recordings
    /// the call log shows as unanswered or personal ([`expendable_recordings`]).
    fn unsweep(&self) {
        // No phone call here: this runs while a call rings, and the floor held at connect already reaches back.
        self.hold_sweep_floor(None);
        self.resweep.store(true, Ordering::SeqCst);
        self.swept.store(false, Ordering::SeqCst);
    }

    fn init_deps(&self) {
        let cfg = self.cfg();
        let (errors, count) = {
            let mut d = lock(&self.deps);
            let errors = d.fill(&cfg, &self.paths);
            (errors, d.contacts.as_ref().map(ContactBook::len))
        };
        for e in errors {
            log::warn!("opening data: {e}");
            self.activity(Activity::new("act.data_error"));
        }
        if let Some(n) = count {
            self.set_contacts_count(n);
        }
        // Call rows left waiting by an earlier run (a quit, a crash, a power cut) or in another data folder.
        self.flush_unsaved();
        self.update_data_warning();
    }

    /// Publishes the data-file problems the user must see until they are solved: an unreadable personal list (no
    /// call is transcribed meanwhile), contact columns that the settings name but the file does not have, call rows
    /// waiting for `calls.csv` and rows set aside in `calls.unsaved.csv`.
    fn update_data_warning(&self) {
        let lang = self.cfg().ui_language;
        let mut parts = Vec::new();
        {
            let d = lock(&self.deps);
            if d.personal_error.is_some() {
                parts.push(text(lang, Text::PersonalUnreadable).to_string());
            }
            if let Some(missing) = d.contacts.as_ref().map(ContactBook::missing_columns).filter(|m| !m.is_empty()) {
                parts.push(format!("{}: {}", text(lang, Text::ColumnsMissing), missing.join(", ")));
            }
        }
        {
            let u = lock(&self.unsaved);
            if u.unsaved_file {
                let why = u.set_aside.map(|r| format!(" ({})", text(lang, r))).unwrap_or_default();
                parts.push(format!("{}{why}", text(lang, Text::CallsSetAside)));
            }
            if !u.rows.is_empty() || u.waiting > 0 {
                let why = u.reason.map(|r| format!(" ({})", waiting_reason(lang, r, u.held.as_deref())));
                parts.push(format!("{}{}", text(lang, Text::CallsWaiting), why.unwrap_or_default()));
            }
        }
        let warning = (!parts.is_empty()).then(|| {
            parts.join(
                "
",
            )
        });
        let changed = {
            let mut s = lock(&self.state);
            let changed = s.data_warning != warning;
            s.data_warning = warning;
            changed
        };
        if changed {
            self.repaint();
        }
    }

    fn phone_event(self: &Arc<Self>, ev: PhoneEvent) {
        self.phone_event_from(ev, false);
    }

    /// `demo`: the event comes from a simulated call (see [`Self::dispatch_from`]).
    fn phone_event_from(self: &Arc<Self>, ev: PhoneEvent, demo: bool) {
        match ev {
            PhoneEvent::Ringing(number) => {
                let lookup = self.lookup(&number);
                self.dispatch_from(Event::Ringing { number, lookup }, demo);
            }
            PhoneEvent::Offhook(number) => {
                let lookup = self.lookup(&number);
                self.dispatch_from(Event::Offhook { number, lookup }, demo);
            }
            PhoneEvent::Idle => {
                if self.unjudged_call.swap(false, Ordering::SeqCst) {
                    self.unsweep();
                }
                self.dispatch_from(Event::Idle, demo);
            }
            PhoneEvent::Ready => self.activity(Activity::new("act.watcher_running")),
            PhoneEvent::Info(t) => log::info!("phone: {t}"),
            PhoneEvent::Connected(s) => log::debug!("watcher stream started for {s}"),
            PhoneEvent::Disconnected(r) => log::debug!("watcher stream ended: {r}"),
        }
    }

    // ---- commands ------------------------------------------------------------------------------------------

    /// The commands thread: opens the data files (off the UI thread, so the window appears at once), then applies
    /// [`Command`]s and ticks the machine twice a second (compact cards close here, `config.toml` and the pending
    /// queue are checked).
    fn command_loop(self: &Arc<Self>, rx: &Receiver<Command>) {
        // 4.18: the data files are read here, on the core thread, while the window already shows "loading".
        self.init_deps();
        self.rebuild_list();
        lock(&self.state).loading = false;
        self.repaint();
        self.count_pending();
        self.restart_engine();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(cmd) => {
                    if !self.handle_command(cmd) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.shutdown();
                    break;
                }
            }
            if self.is_shutdown() {
                break;
            }
            self.refresh_list_if_changed();
            self.reload_config_if_changed();
            self.retry_pending_when_due();
            self.retry_unsaved_when_due();
            self.dispatch(Event::Tick);
            self.prune_closed_cards();
        }
    }

    /// Returns `false` after `Shutdown`.
    fn handle_command(self: &Arc<Self>, cmd: Command) -> bool {
        match cmd {
            Command::AddContact { card, name, interest, note } => self.add_contact(card, &name, &interest, &note),
            Command::MarkPersonal { card } => self.mark_personal(card),
            Command::SaveNote { card, outcome, note, next_call } => self.save_note(card, &outcome, &note, &next_call),
            Command::SetDirty { card, dirty } => self.dispatch(Event::SetDirty { card, dirty }),
            Command::Expand { card } => self.dispatch(Event::Expand { card }),
            Command::PickNumber { card, number } => self.pick_number(card, &number),
            Command::CloseCard { card } => self.dispatch(Event::Close { card }),
            Command::Dial { number, reply } => {
                let _ = reply.send(self.dial(&number));
            }
            Command::List { id, cmd } => {
                self.list_command.store(id, Ordering::Relaxed);
                let go = self.handle_command(*cmd);
                self.list_command.store(0, Ordering::Relaxed);
                return go;
            }
            Command::LoadDetail { key } => self.load_detail(&key),
            Command::LoadRecordings => self.load_recordings(),
            Command::UpdateContact { key, patch } => self.update_contact(&key, &patch),
            Command::AddNote { key, text } => self.add_list_note(&key, &text),
            Command::LogCall { key, call } => self.log_list_call(&key, &call),
            Command::FixCall { key, old, fix } => self.fix_list_call(&key, &old, &fix),
            Command::AddListContact { number, name, interest, note } => {
                self.add_list_contact(&number, &name, &interest, &note);
            }
            Command::DialContact { key } => self.dial_contact(&key),
            Command::OpenWhatsApp { key } => self.open_whatsapp(&key),
            Command::Reconnect => {
                let _ = self.wake.send(());
            }
            Command::ApplyConfig(c) => self.apply_config(*c),
            Command::RestartEngine => self.restart_engine_command(),
            Command::Simulate(call) => self.simulate(call),
            Command::ShowWindow => {
                lock(&self.state).show_requests += 1;
                self.repaint();
            }
            Command::Shutdown => {
                self.shutdown();
                return false;
            }
        }
        true
    }

    /// Dials from the computer. Never falls back to anything else: without a connected phone the answer is a refusal.
    /// The error text is for agents (English); [`Shared::dial_contact`] shows the user's language.
    fn dial(&self, number: &str) -> Result<DialMode, DialError> {
        self.dial_why(number).map_err(|(_, e)| e)
    }

    /// [`Shared::dial`] with the user's text for a refusal (`None` for a failure reported by the phone).
    fn dial_why(&self, number: &str) -> Result<DialMode, (Option<Text>, DialError)> {
        let refused = |t: Text, why: &str| (Some(t), DialError::Refused(why.into()));
        let mode = self.cfg().phone.dial_mode;
        if mode == DialMode::Off {
            return Err(refused(
                Text::DialOff,
                "dialling from the computer is switched off (phone.dial_mode = \"off\"); dial it yourself",
            ));
        }
        // The machine, not the shown cards: a call behind a closed card is still going on.
        let busy = lock(&self.machine).busy();
        if busy {
            return Err(refused(Text::DialBusy, "a call is ringing or in progress"));
        }
        let device = lock(&self.device).clone();
        let Some(device) = device else {
            return Err(refused(Text::DialNoPhone, "no phone connected; dial it yourself"));
        };
        device.dial(number, mode).map_err(|e| (None, DialError::Failed(format!("{e:#}"))))?;
        log::info!("dialled with mode {}", mode.as_str());
        self.activity(Activity::who("act.dialled", number, ""));
        Ok(mode)
    }

    fn add_contact(self: &Arc<Self>, card: u64, name: &str, interest: &str, note: &str) {
        let Some(c) = self.card_snapshot(card) else { return };
        let cfg = self.cfg();
        let lang = cfg.ui_language;
        if c.demo {
            self.message(card, text(lang, Text::DemoNotSaved).to_string());
            return;
        }
        if c.number.is_empty() {
            self.message(card, text(lang, Text::HiddenNumber).to_string());
            return;
        }
        let name = match name.trim() {
            "" => c.phone_book_name.clone().unwrap_or_default(),
            n => n.to_string(),
        };
        let source = match c.direction {
            Direction::Incoming => "added from Muhatap (incoming call)",
            Direction::Outgoing => "added from Muhatap (outgoing call)",
        };
        let result: Result<(ContactView, usize)> = {
            let mut d = lock(&self.deps);
            match d.contacts.as_mut() {
                Some(b) => {
                    let added = b.add(&c.number, &name, interest, note, source);
                    added.map(|ct| (contact_view(b, &ct, &cfg.contacts), b.len()))
                }
                None => Err(anyhow!("the contacts file is not available")),
            }
        };
        match result {
            Ok((view, count)) => {
                self.set_contacts_count(count);
                self.rebuild_list();
                self.activity(Activity::who("act.contact_added", c.display_number.clone(), view.name.clone()));
                self.dispatch(Event::ContactAdded { card, view });
            }
            Err(e) => {
                log::warn!("adding contact: {e:#}");
                self.message(card, self.save_failed_text(&e));
            }
        }
    }

    fn mark_personal(self: &Arc<Self>, card: u64) {
        let Some(c) = self.card_snapshot(card) else { return };
        let lang = self.cfg().ui_language;
        if c.demo {
            self.message(card, text(lang, Text::DemoNotSaved).to_string());
            return;
        }
        if c.number.is_empty() {
            self.message(card, text(lang, Text::HiddenNumber).to_string());
            return;
        }
        let name = c.contact.as_ref().map(|v| v.name.clone()).or_else(|| c.phone_book_name.clone()).unwrap_or_default();
        let result = {
            let mut d = lock(&self.deps);
            match d.personal.as_mut() {
                Some(p) => p.add(&c.number, &name),
                None => Err(anyhow!("the personal list is not available")),
            }
        };
        match result {
            Ok(()) => {
                self.dispatch(Event::MarkedPersonal { card });
                self.forget_personal_call(card, c.archive.clone());
            }
            Err(e) => {
                log::warn!("marking personal: {e:#}");
                self.message(card, self.save_failed_text(&e));
            }
        }
    }

    /// The number of `card` was just marked personal, often after its call ended: the texts already made of the call
    /// go (whole-call transcript, live text, summary), so does `call.wav` while the phone still has its copy
    /// ([`discard_audio`]), and its live lines are dropped. A running after-call job sees the mark at its next step
    /// and stops ([`Self::check_personal`]).
    fn forget_personal_call(&self, card: u64, archive: Option<PathBuf>) {
        lock(&self.live_logs).remove(&card);
        let folder = lock(&self.archives).get(&card).cloned().or_else(|| archive.map(CallFolder::at));
        if let Some(folder) = folder {
            discard_texts(&folder);
            discard_audio(&folder);
        }
    }

    /// The user picked the contact (or typed the number) of a card whose number is unknown.
    fn pick_number(self: &Arc<Self>, card: u64, number: &str) {
        let number = number.trim();
        if number.is_empty() {
            return;
        }
        let lookup = self.lookup(number);
        self.dispatch(Event::NumberPicked { card, number: number.to_string(), lookup });
    }

    /// The note form was saved. The machine keeps it until the call has ended and its duration is known, then asks
    /// for the row ([`Effect::SaveRecord`]), so the row carries duration, reached and the archive link.
    fn save_note(self: &Arc<Self>, card: u64, outcome: &str, note: &str, next_call: &str) {
        let lang = self.cfg().ui_language;
        let next = next_call.trim();
        if !next.is_empty() && NaiveDate::parse_from_str(next, "%Y-%m-%d").is_err() {
            self.message(card, text(lang, Text::BadDate).to_string());
            return;
        }
        let note = StagedNote {
            outcome: outcome.trim().to_string(),
            note: note.trim().to_string(),
            next_call: next.to_string(),
        };
        self.dispatch(Event::NoteStaged { card, note });
    }

    /// Writes a card's row with its note: replaces the row the card wrote before (a second save, or the archive link
    /// that appeared later), otherwise appends one. A demo card writes nothing.
    fn save_record(self: &Arc<Self>, card: &super::Card, note: &StagedNote, previous: Option<&CallRecord>) {
        let cfg = self.cfg();
        let mut rec = record_for(
            card,
            self.e164(&card.number, &cfg.default_country_code),
            &note.outcome,
            &note.note,
            &note.next_call,
        );
        if card.demo {
            self.dispatch(Event::NoteSaved { card: card.id, record: rec });
            return;
        }
        rec.archive = self.archive_link(card);
        let written = {
            let d = lock(&self.deps);
            d.calls.as_ref().context("the call log is not available").and_then(|log| {
                let replaced = match previous {
                    Some(old) => log.replace(old, Some(&rec))?,
                    None => false,
                };
                if !replaced {
                    log.append(&rec)?;
                }
                Ok(())
            })
        };
        match written {
            Ok(()) => {
                self.effect_from_card(&rec.number, &rec.outcome);
                // The same date again changes nothing, so a repeated save only rewrites the row.
                if previous.is_none_or(|p| p.next_call != rec.next_call) {
                    self.schedule_from_card(&rec.number, &rec.next_call);
                }
                if let Some(folder) = card.archive.clone() {
                    archive_note(&CallFolder::at(folder), note);
                }
                let mut line = Activity::who("act.note_saved", card.display_number.clone(), card_name(card));
                line.detail.clone_from(&rec.outcome);
                self.activity(line);
                self.dispatch(Event::NoteSaved { card: card.id, record: rec });
            }
            Err(e) => {
                log::warn!("saving the note of card {}: {e:#}", card.id);
                self.dispatch(Event::NoteSaveFailed { card: card.id, text: self.save_failed_text(&e) });
            }
        }
    }

    /// "Could not save" in the user's language, with a plain reason when one is known; the technical detail goes to
    /// the log.
    fn save_failed_text(&self, e: &anyhow::Error) -> String {
        save_failed_text(self.cfg().ui_language, e)
    }

    // ---- list tab ------------------------------------------------------------------------------------------

    /// Opens the data files for one list command (a second in-memory copy of the contacts is fine).
    fn open_leads(&self) -> Result<Leads, LeadsError> {
        let cfg = self.cfg();
        Leads::open_in(&cfg, &cfg.data_dir(&self.paths))
    }

    fn list_source_times(&self, cfg: &Config) -> ListSourceTimes {
        let dir = cfg.data_dir(&self.paths);
        let modified = |path: &Path| std::fs::metadata(path).and_then(|m| m.modified()).ok();
        ListSourceTimes {
            contacts: modified(&dir.join(&cfg.contacts.file)),
            calls: modified(CallLog::open(&dir).path()),
            history: history_path(&dir, &cfg.history).as_deref().and_then(modified),
        }
    }

    /// Rebuilds the list snapshot from the files and bumps its revision. The open detail is reloaded too, so it
    /// follows external edits, CLI writes and notes saved on a call card.
    fn rebuild_list(&self) {
        // Read times before the files: a write during the build shows up on the next tick.
        let cfg = self.cfg();
        let mtimes = self.list_source_times(&cfg);
        let today = Local::now().date_naive();
        let cols = cfg.contacts;
        let read = match self.open_leads() {
            Ok(l) => Ok((l.rows_on(today), l.statuses(), l.history_info(), file_names(&l.conflict_copies()))),
            Err(e) => {
                log::warn!("list: reading the contacts failed: {e}");
                Err(e.to_string())
            }
        };
        // A history file that exists but could not be read (being written) is retried like the contacts; a missing
        // one waits until it appears, and one that does not parse (a missing column) until it or the config changes.
        let history_failed = mtimes.history.is_some()
            && read.as_ref().is_ok_and(|(_, _, history, _)| history.as_ref().is_some_and(|i| i.read_failed));
        let failed = read.is_err() || history_failed;
        let open = {
            let mut s = lock(&self.state);
            let revision = s.list.revision + 1;
            let has_status = !cols.status.trim().is_empty();
            let has_date = !cols.next_step_date.trim().is_empty();
            let (rows, statuses, history, conflict_copies, error) = match read {
                Ok((rows, statuses, history, copies)) => (rows, statuses, history, copies, None),
                // A failed read (the file held by Excel for a moment) keeps the last good rows on screen; the tab
                // says the file could not be read and shows this text only in a tooltip.
                Err(e) => {
                    let old = &s.list;
                    (old.rows.clone(), old.statuses.clone(), old.history.clone(), old.conflict_copies.clone(), Some(e))
                }
            };
            let ok = error.is_none();
            s.list = Arc::new(ListSnapshot {
                revision,
                rows,
                statuses,
                error,
                has_status,
                has_date,
                history,
                conflict_copies,
            });
            // The open contact is reloaded only from a good read: a failed one would only replace it with an error.
            s.detail.as_ref().filter(|_| ok).map(|d| d.key.clone())
        };
        *lock(&self.list_mtimes) = mtimes;
        *lock(&self.list_date) = today;
        // A failed read (the file held open by another program, half written) is retried every few seconds rather
        // than waiting for the file to change again; a file that stays broken is not re-read on every tick.
        *lock(&self.list_retry_at) = failed.then(|| Instant::now() + LIST_RETRY);
        if let Some(key) = open {
            self.load_detail(&key);
        }
        self.repaint();
    }

    /// Any list input changed (the contacts file, `calls.csv` or the history file; modified times are compared
    /// twice a second), or the local date rolled over at midnight: rebuild the list, so "due today" stays right. This
    /// keeps its own times and does not use `ContactBook::refresh`, which other paths consume.
    fn refresh_list_if_changed(&self) {
        {
            let mut d = lock(&self.deps);
            if d.contacts.is_none() {
                d.fill(&self.cfg(), &self.paths);
            }
        }
        let retry = lock(&self.list_retry_at).is_some_and(|at| Instant::now() >= at);
        let cfg = self.cfg();
        let now = self.list_source_times(&cfg);
        let date_changed = *lock(&self.list_date) != Local::now().date_naive();
        if retry || *lock(&self.list_mtimes) != now || date_changed {
            self.rebuild_list();
        }
    }

    fn set_list_notice(&self, ok: bool, text: String, done: Option<ListOp>) {
        self.notice_selecting(ok, text, done, None);
    }

    /// [`Shared::set_list_notice`] that also asks the tab to select the contact with list key `select`. The notice
    /// answers the [`Command::List`] being handled.
    fn notice_selecting(&self, ok: bool, text: String, done: Option<ListOp>, select: Option<String>) {
        let id = self.list_command.load(Ordering::Relaxed);
        {
            let mut s = lock(&self.state);
            let seq = s.list_notice.as_ref().map_or(1, |n| n.seq + 1);
            s.list_notice = Some(Notice { seq, id, ok, text, done, select });
        }
        self.repaint();
    }

    /// The list key of the row showing `c` in the current list snapshot.
    fn row_key_of(&self, c: &ContactSummary) -> Option<String> {
        let s = lock(&self.state);
        s.list.rows.iter().find(|r| r.summary.phone == c.phone && r.summary.id == c.id).map(|r| r.key.clone())
    }

    /// An error of a list command as the user reads it, in plain words (see [`list_error_text`]).
    fn error_text(&self, e: &LeadsError) -> String {
        list_error_text(self.cfg().ui_language, e)
    }

    /// A list write failed. A file held by another program or a lock that could not be taken reads as one plain
    /// sentence ("Kaydedilemedi: dosya başka bir programda açık"); the technical text goes to the log only.
    fn fail_notice(&self, e: &LeadsError) {
        let lang = self.cfg().ui_language;
        log::warn!("list tab: {e}");
        self.set_list_notice(false, format!("{}: {}", text(lang, Text::SaveFailed), self.error_text(e)), None);
    }

    /// Runs `f` on the contact the list key `key` names (exactly; see [`Leads::resolve_key`]).
    fn with_contact<T>(
        &self,
        key: &str,
        f: impl FnOnce(&mut Leads, &Contact) -> Result<T, LeadsError>,
    ) -> Result<T, LeadsError> {
        let mut leads = self.open_leads()?;
        let c = leads.resolve_key(key)?.clone();
        f(&mut leads, &c)
    }

    fn load_detail(&self, key: &str) {
        let revision = self.detail_rev.fetch_add(1, Ordering::Relaxed) + 1;
        let view = match self.with_contact(key, |l, c| l.detail(c)) {
            Ok(d) => DetailView { revision, key: key.to_string(), detail: Some(d), error: None },
            Err(e) => DetailView { revision, key: key.to_string(), detail: None, error: Some(self.error_text(&e)) },
        };
        lock(&self.state).detail = Some(Arc::new(view));
        self.repaint();
    }

    /// Reads every archive folder for the recordings tab.
    fn load_recordings(&self) {
        let revision = self.recordings_rev.fetch_add(1, Ordering::Relaxed) + 1;
        let cc = self.cfg().default_country_code.clone();
        let rows = archive::list_all(&self.data_dir())
            .into_iter()
            .rev()
            .map(|l| {
                let meta = l.folder.read_meta().ok();
                let raw = meta.as_ref().map_or_else(|| l.digits.clone(), |m| m.number.clone());
                let name = match meta.as_ref().map(|m| m.name.trim()) {
                    Some(n) if !n.is_empty() => n.to_string(),
                    _ => self.display_name(&raw, &cc),
                };
                let text = [TRANSCRIPT_FILE, LIVE_FILE].into_iter().find(|f| l.folder.has(f));
                RecordingRow {
                    start: l.start,
                    name,
                    number: if raw.is_empty() { String::new() } else { number::display(&raw, &cc) },
                    direction: meta.as_ref().map_or(Direction::Incoming, |m| m.direction),
                    duration_sec: meta.as_ref().and_then(|m| m.duration_sec),
                    state: meta.map(|m| m.state),
                    audio: l.folder.has_audio().then(|| l.folder.audio()),
                    transcript: text.map(|f| l.folder.file(f)),
                    folder: l.folder.path().to_path_buf(),
                }
            })
            .collect();
        lock(&self.state).recordings = Some(Arc::new(RecordingsView { revision, rows }));
        self.repaint();
    }

    /// Reloads the recordings tab after an archive change, once the tab has been opened.
    fn refresh_recordings(&self) {
        if lock(&self.state).recordings.is_some() {
            self.load_recordings();
        }
    }

    /// After a write: refresh the list (and the open detail), show the notice, log the activity.
    fn list_written(&self, ok: bool, notice: String, done: ListOp, activity: Activity) {
        self.rebuild_list();
        self.set_list_notice(ok, notice, Some(done));
        self.activity(activity);
    }

    fn update_contact(&self, key: &str, patch: &Patch) {
        let lang = self.cfg().ui_language;
        match self.with_contact(key, |l, c| l.update(c, patch)) {
            Ok(s) => {
                let line = Activity::who("act.contact_updated", "", s.name);
                self.list_written(true, text(lang, Text::Saved).to_string(), ListOp::Update, line);
            }
            Err(e) => self.fail_notice(&e),
        }
    }

    fn add_list_note(&self, key: &str, note: &str) {
        let lang = self.cfg().ui_language;
        match self.with_contact(key, |l, c| l.add_note(c, note)) {
            Ok(n) => {
                let line = Activity::who("act.list_note_added", "", n.name);
                self.list_written(true, text(lang, Text::NoteSaved).to_string(), ListOp::Note, line);
            }
            Err(e) => self.fail_notice(&e),
        }
    }

    fn log_list_call(&self, key: &str, call: &ManualCall) {
        let lang = self.cfg().ui_language;
        match self.with_contact(key, |l, c| l.log_call(c, call)) {
            Ok(logged) => {
                let r = logged.record;
                let mut line = Activity::who("act.call_logged", "", r.name);
                line.detail = r.outcome;
                match logged.contact_error {
                    None => self.list_written(true, text(lang, Text::CallLogged).to_string(), ListOp::Call, line),
                    Some(reason) => {
                        let why = contact_reason_text(lang, &reason);
                        let notice = format!("{}: {why}", text(lang, Text::CallLoggedNoContact));
                        log::warn!("list tab: call logged, contact not updated: {reason}");
                        line.key = "act.call_logged_no_contact";
                        self.list_written(false, notice, ListOp::Call, line);
                    }
                }
            }
            Err(e) => self.fail_notice(&e),
        }
    }

    fn fix_list_call(&self, key: &str, old: &CallRecord, fix: &CallFix) {
        let lang = self.cfg().ui_language;
        match self.with_contact(key, |l, c| l.fix_call(c, old, fix)) {
            Ok(fixed) => {
                let (said, mut line) = match &fixed.record {
                    Some(r) => (Text::CallFixed, Activity::who("act.call_fixed", "", r.name.clone())),
                    None => (Text::CallRemoved, Activity::who("act.call_removed", "", old.name.clone())),
                };
                line.detail = fixed.record.as_ref().map_or_else(|| old.time.clone(), |r| r.time.clone());
                match fixed.contact_error {
                    None => self.list_written(true, text(lang, said).to_string(), ListOp::Fix, line),
                    Some(reason) => {
                        log::warn!("list tab: call corrected, contact not updated: {reason}");
                        let notice =
                            format!("{}: {}", text(lang, Text::CallFixedNoContact), contact_reason_text(lang, &reason));
                        self.list_written(false, notice, ListOp::Fix, line);
                    }
                }
            }
            Err(e) => self.fail_notice(&e),
        }
    }

    fn add_list_contact(&self, number: &str, name: &str, interest: &str, note: &str) {
        let lang = self.cfg().ui_language;
        let added =
            self.open_leads().and_then(|mut l| l.add_from(number, name, interest, note, "added from Muhatap (list)"));
        match added {
            Ok(a) => {
                // The tab selects the new (or already present) contact, so the user sees where it went.
                self.rebuild_list();
                let key = self.row_key_of(&a.contact);
                if a.created {
                    let added = text(lang, Text::ContactAdded).to_string();
                    self.notice_selecting(true, added, Some(ListOp::Add), key);
                    self.activity(Activity::who("act.list_contact_added", "", a.contact.name.clone()));
                } else {
                    // Nothing was written, so the form stays.
                    self.notice_selecting(true, text(lang, Text::AlreadyInContacts).to_string(), None, key);
                }
            }
            Err(e) => self.fail_notice(&e),
        }
    }

    fn dial_contact(&self, key: &str) {
        let lang = self.cfg().ui_language;
        let phone = self.with_contact(key, |l, c| Ok(l.summary_of(c).phone));
        match phone.map(|p| self.dial_why(&p)) {
            Ok(Ok(DialMode::Call)) => self.set_list_notice(true, text(lang, Text::Dialling).to_string(), None),
            Ok(Ok(_)) => self.set_list_notice(true, text(lang, Text::DialFilled).to_string(), None),
            Ok(Err((Some(t), _))) => self.set_list_notice(false, text(lang, t).to_string(), None),
            Ok(Err((None, DialError::Refused(m) | DialError::Failed(m)))) => {
                self.set_list_notice(false, format!("{}: {m}", text(lang, Text::DialFailed)), None)
            }
            Err(e) => self.set_list_notice(false, self.error_text(&e), None),
        }
    }

    fn open_whatsapp(&self, key: &str) {
        let lang = self.cfg().ui_language;
        if !crate::cli::has_url_handler("whatsapp") && self.open_whatsapp_on_phone(key, lang) {
            return;
        }
        let opened = self.with_contact(key, |l, c| {
            let url = l.whatsapp_url(c, None)?;
            crate::cli::open_url(&url)?;
            Ok(l.summary_of(c).name)
        });
        match opened {
            Ok(name) => {
                self.set_list_notice(true, text(lang, Text::WhatsAppOpened).to_string(), None);
                self.activity(Activity::who("act.whatsapp", "", name));
            }
            Err(e) => self.set_list_notice(false, self.error_text(&e), None),
        }
    }

    /// Without WhatsApp on this computer, the chat of a contact WhatsApp knows only by an ID opens in WhatsApp on the
    /// phone ([`Device::open_whatsapp_chat`]). `false` when it did not (no phone, a number to open the usual way, or
    /// the phone refused).
    fn open_whatsapp_on_phone(&self, key: &str, lang: UiLanguage) -> bool {
        let Some(device) = lock(&self.device).clone() else { return false };
        let hidden = self.with_contact(key, |l, c| {
            Ok(l.whatsapp_hides_number(c).then(|| l.whatsapp_id(c)).flatten().map(|id| (id, l.summary_of(c).name)))
        });
        let Ok(Some((jid, name))) = hidden else { return false };
        match device.open_whatsapp_chat(&jid) {
            Ok(package) => {
                log::info!("WhatsApp chat of {name} opened on the phone ({package})");
                self.set_list_notice(true, text(lang, Text::WhatsAppOpenedOnPhone).to_string(), None);
                self.activity(Activity::who("act.whatsapp", "", name));
                true
            }
            Err(e) => {
                log::warn!("opening the WhatsApp chat of {name} on the phone: {e:#}");
                false
            }
        }
    }

    /// The caller card's "last contact" line and follow-up reason, from the same rules as the list. Missing data
    /// only leaves the line out.
    fn fill_followup(&self, view: &mut ContactView, number: &str) {
        let found = self.open_leads().and_then(|l| {
            let c = l.resolve_one(number)?.clone();
            Ok(l.followup_for(&c, Local::now().date_naive()))
        });
        match found {
            Ok(f) => {
                view.last_contact = f.last_contact;
                view.reason = Some(f.reason);
            }
            Err(e) => log::warn!("follow-up facts for the caller card: {e}"),
        }
    }

    /// The outcome picked on a call card applies its profile effect to the contact (status, close reason, opt-out),
    /// as `log_call` does for the list. The record itself stays a phone call: the effect's channel is for contacts
    /// logged by hand. A number that is not a contact is left alone; a failed write is logged.
    fn effect_from_card(&self, number: &str, outcome: &str) {
        if number.is_empty() || self.cfg().profile.effect(outcome).is_none() {
            return;
        }
        let problem = self.open_leads().and_then(|mut l| {
            let c = l.resolve_one(number)?.clone();
            Ok(l.apply_outcome_effect(&c, outcome))
        });
        match problem {
            Ok(None) => self.rebuild_list(),
            Ok(Some(e)) => log::warn!("applying the effect of outcome {outcome:?} from the card: {e}"),
            Err(LeadsError::NotFound(_)) => {}
            Err(e) => log::warn!("applying the effect of outcome {outcome:?} from the card: {e}"),
        }
    }

    /// A card note with a next-call date also sets the contact's next-step date, so the list's "due" filter sees it.
    /// When that fails (the column is not mapped, the row could not be updated) the activity list says so.
    fn schedule_from_card(&self, number: &str, next_call: &str) {
        if next_call.trim().is_empty() || number.is_empty() {
            return;
        }
        let done = self.open_leads().and_then(|mut l| {
            let c = l.resolve_one(number)?.clone();
            l.schedule(&c, next_call)
        });
        match done {
            Ok(()) => self.rebuild_list(),
            Err(LeadsError::NotFound(_)) => {}
            Err(e) => {
                log::warn!("setting the next-step date from the card: {e}");
                self.activity(Activity::who("act.date_not_set", number, ""));
            }
        }
    }

    /// A card closed without a saved note: the call is still logged, with an empty outcome. When `calls.csv` does not
    /// take the row yet (held open by Excel, its lock busy) the row waits in `calls.pending.csv` and is tried again on
    /// the tick, so the follow-up rules do not lose the call; the activity list says so.
    fn log_unsaved(&self, card: &super::Card) {
        let cc = self.cfg().default_country_code;
        let mut rec = record_for(card, self.e164(&card.number, &cc), "", "", "");
        rec.archive = self.archive_link(card);
        lock(&self.unsaved).rows.push_back(rec);
        self.flush_unsaved();
    }

    /// Writes the rows waiting in `calls.pending.csv`, then the new ones, oldest first ([`CallLog::write_rows`]). A
    /// reason that can clear (the file held open, its lock busy) keeps the rest waiting for the next try; a row
    /// `calls.csv` can never take as it is (a broken header, anything else) goes to `calls.unsaved.csv` and the others
    /// go on. The activity list and the data warning say which, with the plain reason and the name of a file held
    /// open ([`waiting_reason`]); the log has the chain.
    fn flush_unsaved(&self) {
        // One writer at a time, or a row would be written twice. A flush already running leaves a new row for the
        // tick.
        let Ok(_flushing) = self.unsaved_flush.try_lock() else { return };
        let new: Vec<CallRecord> = lock(&self.unsaved).rows.drain(..).collect();
        let lang = self.cfg().ui_language;
        let reason_of = |e: &anyhow::Error| failure_reason(e).unwrap_or(Text::SomethingWrong);
        let calls = CallLog::open(&self.data_dir());
        let flush = calls.write_rows(&new, &|e| text(lang, reason_of(e)).to_string());
        for e in &flush.set_aside {
            log::warn!("a call row calls.csv cannot take was kept in calls.unsaved.csv: {e:#}");
            self.activity(Activity::detail("act.call_set_aside", text(lang, reason_of(e))));
        }
        if let Some(e) = &flush.error {
            log::warn!("logging a call in calls.csv (tried again later): {e:#}");
        }
        let unsaved_file = calls.unsaved_path().exists();
        let (waits_first, cleared) = {
            let mut u = lock(&self.unsaved);
            // Rows that came in during the flush stay behind the ones it gives back.
            for rec in flush.kept.into_iter().rev() {
                u.rows.push_front(rec);
            }
            u.waiting = flush.waiting;
            if let Some(e) = flush.set_aside.last() {
                u.set_aside = Some(reason_of(e));
            }
            u.unsaved_file = unsaved_file;
            let waits = !u.rows.is_empty() || u.waiting > 0;
            // While calls.unsaved.csv exists it is looked for now and then, so the warning goes once it is deleted.
            u.retry_at = (waits || unsaved_file).then(|| Instant::now() + UNSAVED_RETRY);
            if waits {
                let reason = flush.error.as_ref().map_or(Text::SomethingWrong, reason_of);
                u.held = flush.error.as_ref().and_then(FileBusy::find).map(FileBusy::name);
                let first = u.reason.replace(reason).is_none();
                (first.then(|| waiting_reason(lang, reason, u.held.as_deref())), false)
            } else {
                u.held = None;
                (None, u.reason.take().is_some())
            }
        };
        if let Some(reason) = waits_first {
            self.activity(Activity::detail("act.calls_waiting", reason));
        }
        if cleared {
            self.activity(Activity::detail("act.calls_written", flush.written.to_string()));
        }
        self.update_data_warning();
    }

    /// Tick: writes the waiting call rows when their next try is due (or a row came in during a flush), and looks
    /// again whether `calls.unsaved.csv` is still there.
    fn retry_unsaved_when_due(&self) {
        let due = {
            let u = lock(&self.unsaved);
            let waits = !u.rows.is_empty() || u.waiting > 0 || u.unsaved_file;
            waits && u.retry_at.is_none_or(|at| at <= Instant::now())
        };
        if due {
            self.flush_unsaved();
        }
    }

    /// New settings from the settings screen or the setup wizard. They are merged with what the core holds: a field
    /// the UI did not change keeps the core's value, so the remembered phone address and hand edits of
    /// `config.toml` survive a settings save made from an older copy. `config.toml` is re-read first when it
    /// changed on disk, so the in-place save never writes old values over a hand edit.
    fn apply_config(self: &Arc<Self>, new: Config) {
        self.reload_config_if_changed_now();
        let merged = {
            let mut ui_base = lock(&self.ui_base);
            let merged = merge_config(&ui_base, &self.cfg(), &new);
            *ui_base = new;
            merged
        };
        self.save_config(&merged);
        self.use_config(merged);
    }

    /// Writes `cfg` to `config.toml` (in place, keeping comments) and remembers it as the file's content.
    fn save_config(&self, cfg: &Config) {
        let path = &self.paths.config_file;
        match cfg.save(path) {
            Ok(()) => *lock(&self.disk) = DiskConfig { mtime: file_mtime(path), base: cfg.clone() },
            Err(e) => {
                log::warn!("saving the settings: {e:#}");
                self.activity(Activity::new("act.settings_not_saved"));
            }
        }
    }

    /// Makes `new` the configuration in use: reopens the data files, rebuilds the list and restarts what depends on
    /// a changed setting.
    fn use_config(self: &Arc<Self>, new: Config) {
        let old = std::mem::replace(&mut *self.config.write().unwrap_or_else(PoisonError::into_inner), new.clone());
        self.publish_config(&new);
        *lock(&self.deps) = Deps::default();
        self.init_deps();
        self.rebuild_list();
        lock(&self.machine).set_config(MachineConfig::from(&new));
        let t = (&old.transcription, &new.transcription);
        if old.transcribes() != new.transcribes() || t.0.engine != t.1.engine || t.0.model != t.1.model {
            lock(&self.engine_restart).by_config = Some(Instant::now());
            self.restart_engine();
        }
        if old.phone.adb_path != new.phone.adb_path || old.phone.enabled != new.phone.enabled {
            let _ = self.wake.send(());
        } else if records(&old) != records(&new) {
            // The recorder starts or stops now, not after the next call (see `records`).
            let device = lock(&self.device).clone();
            if let Some(device) = device {
                self.check_helpers(&device);
            }
        }
        self.repaint();
    }

    fn publish_config(&self, cfg: &Config) {
        let mut s = lock(&self.state);
        let revision = s.config.revision + 1;
        s.config = ConfigSnapshot { revision, config: Arc::new(cfg.clone()) };
    }

    /// Every few seconds: applies a hand edit of `config.toml` like a settings save.
    fn reload_config_if_changed(self: &Arc<Self>) {
        {
            let mut at = lock(&self.config_check_at);
            if Instant::now() < *at {
                return;
            }
            *at = Instant::now() + CONFIG_CHECK_EVERY;
        }
        self.reload_config_if_changed_now();
    }

    /// Re-reads `config.toml` when its modified time is not the one the core last read or wrote. A file that does
    /// not parse is reported once and left alone (the settings in use stay); it is read again when it changes.
    fn reload_config_if_changed_now(self: &Arc<Self>) {
        let path = self.paths.config_file.clone();
        let mtime = file_mtime(&path);
        let base = {
            let mut disk = lock(&self.disk);
            if disk.mtime == mtime || mtime.is_none() {
                return;
            }
            disk.mtime = mtime;
            disk.base.clone()
        };
        match Config::load(&path) {
            Ok(on_disk) => {
                let merged = merge_config(&base, &self.cfg(), &on_disk);
                lock(&self.disk).base = on_disk;
                log::info!("config.toml changed on disk; applying it");
                self.activity(Activity::new("act.settings_reloaded"));
                self.use_config(merged);
            }
            Err(e) => {
                log::warn!("config.toml changed but cannot be read; keeping the settings in use: {e:#}");
                self.activity(Activity::new("act.settings_unreadable"));
            }
        }
    }

    // ---- speech engine -------------------------------------------------------------------------------------

    /// (Re)starts the whisper server according to the settings and what is installed. While a call's transcript is
    /// being made (a whole-call transcription, or a live transcript), the restart waits until that is over: stopping
    /// the engine halfway would lose the work, and starting a second server beside the busy one loads the model
    /// twice, which a small graphics card cannot hold. [`Self::run_pending_restart`] does it then.
    fn restart_engine(self: &Arc<Self>) {
        if self.engine_in_use() && lock(&self.engine).is_some() {
            lock(&self.engine_restart).pending = true;
            log::info!("the speech engine restarts once the transcription going on is over");
            return;
        }
        lock(&self.engine_restart).pending = false;
        self.start_engine();
    }

    /// Whether a transcription uses the speech engine now.
    fn engine_in_use(&self) -> bool {
        self.transcribing.load(Ordering::SeqCst) > 0 || self.live_running()
    }

    /// Whether a live transcript is still being made.
    fn live_running(&self) -> bool {
        lock(&self.lives).values().any(|s| !s.is_finished())
    }

    /// Runs a restart that waited for the engine to be free.
    fn run_pending_restart(self: &Arc<Self>) {
        if lock(&self.engine_restart).pending && !self.engine_in_use() && !self.is_shutdown() {
            self.restart_engine();
        }
    }

    /// The restart command, which the setup wizard sends after applying settings: skipped when the settings change
    /// restarted the engine a moment ago, so the model is not loaded twice in a row.
    fn restart_engine_command(self: &Arc<Self>) {
        let recent = lock(&self.engine_restart).by_config.take().is_some_and(|t| t.elapsed() < RESTART_DEDUP);
        if recent {
            log::debug!("restart command skipped: the settings change restarted the engine already");
            return;
        }
        self.restart_engine();
    }

    /// A request found the speech engine gone. Restarts it when it really stopped working (its process ended or it
    /// does not answer; not after a one-off network error), at most [`ENGINE_CRASH_RESTARTS`] times in
    /// [`ENGINE_CRASH_WINDOW`]; after that it is shown as failed. The check takes a few seconds, so it runs without
    /// holding the engine lock.
    fn engine_gone(self: &Arc<Self>) {
        let Some(current) = lock(&self.engine).clone() else { return };
        if current.is_alive() {
            return;
        }
        let dead = {
            let mut engine = lock(&self.engine);
            if engine.as_ref().is_some_and(|e| Arc::ptr_eq(e, &current)) { engine.take() } else { None }
        };
        drop(current);
        let Some(dead) = dead else { return };
        dead.stop();
        if self.is_shutdown() {
            return;
        }
        let allowed = {
            let mut r = lock(&self.engine_restart);
            r.after_crash.retain(|t| t.elapsed() < ENGINE_CRASH_WINDOW);
            let allowed = r.after_crash.len() < ENGINE_CRASH_RESTARTS;
            if allowed {
                r.after_crash.push_back(Instant::now());
                r.pending = false;
            }
            allowed
        };
        if allowed {
            log::warn!("the speech engine stopped ({}); restarting it", dead.describe());
            self.activity(Activity::new("act.engine_restarting"));
            self.start_engine();
        } else {
            self.engine_gen.fetch_add(1, Ordering::SeqCst);
            self.activity(Activity::new("act.engine_keeps_stopping"));
            self.set_engine(EngineState::Failed(match self.cfg().ui_language {
                UiLanguage::Tr => "art arda durdu; Ayarlar'dan yeniden başlatın".into(),
                UiLanguage::En => "it stopped repeatedly; restart it from Settings".into(),
            }));
        }
    }

    /// Starts the whisper server now. The old one is stopped first, even while a live session still holds it.
    fn start_engine(self: &Arc<Self>) {
        let generation = self.engine_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(old) = lock(&self.engine).take() {
            old.stop();
        }
        let cfg = self.cfg();
        let lang = cfg.ui_language;
        let t = &cfg.transcription;
        if !cfg.transcribes() {
            self.set_engine(EngineState::Disabled);
            return;
        }
        let Some((_exe, variant)) = install::engine_installed(&self.paths) else {
            self.set_engine(EngineState::NotInstalled);
            return;
        };
        let Some(model) = catalog::model(&t.model) else {
            log::warn!("unknown speech model '{}'", t.model);
            self.set_engine(EngineState::Failed(match lang {
                UiLanguage::Tr => format!("bilinmeyen model '{}'", t.model),
                UiLanguage::En => format!("unknown model '{}'", t.model),
            }));
            return;
        };
        if !install::model_installed(&self.paths, &model) {
            self.set_engine(EngineState::NotInstalled);
            return;
        }
        self.set_engine(EngineState::Starting);
        let model_path = install::model_path(&self.paths, &model);
        let gpu = variant == EngineVariant::Cuda12 && t.engine != EngineChoice::Cpu;
        let engine_dir = self.paths.engine_dir.clone();
        let sh = self.clone();
        let started = spawn("muhatap-engine", move || {
            let stale = || sh.engine_gen.load(Ordering::SeqCst) != generation || sh.is_shutdown();
            let mut result = WhisperServer::start(&engine_dir, &model_path, gpu);
            // A graphics card that fails (driver, memory) should not leave the user without transcripts: the same
            // engine runs on the processor, slower.
            let files_missing = |e: &anyhow::Error| {
                matches!(e.downcast_ref(), Some(StartError::ExeMissing(_) | StartError::ModelMissing(_)))
            };
            if gpu
                && !stale()
                && let Err(e) = &result
                && !files_missing(e)
            {
                log::warn!("starting the speech engine on the graphics card: {e:#}; trying the processor");
                sh.activity(Activity::new("act.engine_cpu_fallback"));
                result = WhisperServer::start(&engine_dir, &model_path, false);
            }
            match result {
                // A stale server is dropped here, which stops it.
                Ok(_) if stale() => {}
                Ok(server) => {
                    let engine: Arc<dyn Transcriber> = Arc::new(server);
                    let description = engine.describe();
                    *lock(&sh.engine) = Some(engine);
                    sh.activity(Activity::detail("act.engine_ready", description.clone()));
                    sh.set_engine(EngineState::Ready(description));
                }
                Err(e) if stale() => log::debug!("stale engine start failed: {e:#}"),
                Err(e) => {
                    let lang = sh.cfg().ui_language;
                    let why = e.downcast_ref::<StartError>().map_or_else(
                        || match lang {
                            UiLanguage::Tr => "başlamadı (ayrıntı günlükte)".to_string(),
                            UiLanguage::En => "it did not start (details in the log)".to_string(),
                        },
                        |s| s.text(lang),
                    );
                    log::warn!("starting the speech engine: {e:#}");
                    sh.activity(Activity::detail("act.engine_failed", why.clone()));
                    sh.set_engine(EngineState::Failed(why));
                }
            }
        });
        if started.is_none() {
            self.set_engine(EngineState::Failed(match lang {
                UiLanguage::Tr => "başlatılamadı".into(),
                UiLanguage::En => "it could not be started".into(),
            }));
        }
    }

    // ---- live transcription --------------------------------------------------------------------------------

    fn start_live(self: &Arc<Self>, card: u64) {
        let cfg = self.cfg();
        let lang = cfg.ui_language;
        let fail = |why: String| {
            self.dispatch(Event::Live { card, event: LiveEvent::Status(why) });
            self.dispatch(Event::Live { card, event: LiveEvent::Finished });
        };
        let Some(engine) = lock(&self.engine).clone() else {
            fail(text(lang, Text::EngineNotReady).to_string());
            return;
        };
        let source = self.audio_source(card, lang);
        let source = match source {
            Ok(s) => s,
            Err(e) => {
                fail(format!("{e:#}"));
                return;
            }
        };
        drop(engine);
        let weak: Weak<Shared> = Arc::downgrade(self);
        let engine: Arc<dyn Transcriber> = Arc::new(CurrentEngine(weak.clone()));
        let on_event: Box<dyn Fn(LiveEvent) + Send + Sync> = Box::new(move |event| {
            if let Some(sh) = weak.upgrade() {
                let event = match event {
                    LiveEvent::Status(s) if s == STATUS_ENGINE_STOPPED => {
                        sh.engine_gone();
                        LiveEvent::Status(text(sh.cfg().ui_language, Text::EngineNotReady).to_string())
                    }
                    other => other,
                };
                sh.note_live_event(card, &event);
                sh.dispatch(Event::Live { card, event });
            }
        });
        let session = LiveSession::start(source, engine, Self::transcribe_options(&cfg), on_event);
        lock(&self.lives).insert(card, session);
    }

    /// Audio of the demo WAV in demo mode, otherwise the phone's recording.
    fn audio_source(&self, card: u64, lang: UiLanguage) -> Result<Box<dyn AudioSource>> {
        if let Some(sim) = lock(&self.demo_cards).get(&card) {
            let path = sim.call.audio.as_ref().ok_or_else(|| anyhow!("demo call without audio"))?;
            let wav = WavAudioSource::open(path, 1.0).with_context(|| format!("opening {}", path.display()))?;
            return Ok(Box::new(wav));
        }
        let device = lock(&self.device).clone().ok_or_else(|| anyhow!(text(lang, Text::PhoneNotConnected)))?;
        let card = self.card_snapshot(card);
        let connected_at = *lock(&self.connected_at);
        let joined = card.as_ref().is_some_and(|c| joined_midway(c.direction_unknown, c.started, connected_at));
        // A call joined midway without the tracker's note has no trustworthy start: its recording began before the
        // connection.
        let call_start = card.filter(|c| !c.direction_unknown).map(|c| c.started);
        Ok(Box::new(PhoneAudioSource::new(device, call_start, joined)))
    }

    fn stop_live(self: &Arc<Self>, card: u64, delay: Duration) {
        if delay.is_zero() {
            self.stop_live_now(card);
            return;
        }
        let sh = self.clone();
        spawn("muhatap-live-stop", move || {
            sh.sleep(delay);
            sh.stop_live_now(card);
        });
    }

    fn stop_live_now(self: &Arc<Self>, card: u64) {
        let session = lock(&self.lives).remove(&card);
        if let Some(s) = session {
            s.stop();
        }
        self.run_pending_restart();
    }

    // ---- call duration and after-call transcription ----------------------------------------------------------

    fn read_duration(self: &Arc<Self>, card: u64, number: String, since: DateTime<Local>) {
        let sh = self.clone();
        spawn("muhatap-duration", move || {
            let duration = sh.lookup_duration(card, &number, since);
            sh.dispatch(Event::DurationRead { card, duration });
        });
    }

    /// The phone writes the call-log entry a moment after the call ends: retry a few times.
    fn lookup_duration(&self, card: u64, number: &str, since: DateTime<Local>) -> Option<u32> {
        if let Some(sim) = lock(&self.demo_cards).get(&card) {
            return Some(sim.duration_sec);
        }
        for _ in 0..DURATION_ATTEMPTS {
            if !self.sleep(DURATION_RETRY_EVERY) {
                return None;
            }
            let device = lock(&self.device).clone()?;
            match device.call_duration(number, since) {
                Ok(Some(d)) => return Some(d),
                Ok(None) => {}
                Err(e) => log::warn!("reading the call log: {e:#}"),
            }
        }
        None
    }

    /// Creates the call's archive folder (claimed, so the pending worker cannot take it over), then fetches the
    /// recording, transcribes it and writes the text files.
    fn after_call(self: &Arc<Self>, job: AfterCallJob) {
        let demo_audio = lock(&self.demo_cards).get(&job.card).map(|s| s.call.audio.is_some());
        if demo_audio == Some(false) {
            // A demo call without audio has no recording; the real phone must not be searched for one.
            let status = text(self.cfg().ui_language, Text::NoRecording).to_string();
            self.dispatch(Event::Transcript { card: job.card, status, path: None, summary: None });
            return;
        }
        let card = job.card;
        lock(&self.after_calls).insert(card);
        let sh = self.clone();
        let started = spawn("muhatap-aftercall", move || {
            let lang = sh.cfg().ui_language;
            let (status, path, summary) = match sh.run_after_call(&job) {
                Ok(Processed::Done { transcript, summary, no_speech }) => {
                    if no_speech {
                        (text(lang, Text::NoSpeech).to_string(), None, None)
                    } else {
                        sh.activity(Activity::detail("act.transcript_saved", transcript.display().to_string()));
                        (text(lang, Text::TranscriptSaved).to_string(), Some(transcript), summary)
                    }
                }
                Ok(Processed::AlreadyDone { transcript }) => {
                    (text(lang, Text::TranscriptSaved).to_string(), transcript, None)
                }
                Ok(Processed::Busy) => (text(lang, Text::ArchiveBusy).to_string(), None, None),
                Err(Failure::Retry(e)) => {
                    log::warn!("after-call processing of card {card} postponed: {e:#}");
                    (retry_text(lang, &e), None, None)
                }
                Err(Failure::Fatal(e)) => {
                    log::warn!("after-call processing of card {card}: {e:#}");
                    (failed_text(lang), None, None)
                }
                Err(Failure::NoRecording) => {
                    log::info!("after-call processing of card {card}: the phone has no recording of the call");
                    (text(lang, Text::NoRecording).to_string(), None, None)
                }
                Err(Failure::Personal) => {
                    log::info!("after-call processing of card {card}: the number is personal; nothing transcribed");
                    (String::new(), None, None)
                }
            };
            sh.dispatch(Event::Transcript { card, status, path, summary });
            sh.refresh_recordings();
            lock(&sh.after_calls).remove(&card);
            sh.count_pending();
        });
        if started.is_none() {
            lock(&self.after_calls).remove(&card);
        }
    }

    fn set_transcript_status(self: &Arc<Self>, card: u64, status: &str) {
        self.dispatch(Event::Transcript { card, status: status.to_string(), path: None, summary: None });
    }

    fn data_dir(&self) -> PathBuf {
        self.cfg().data_dir(&self.paths)
    }

    /// Labels of the two speakers in the text files.
    fn speaker_labels(lang: UiLanguage, name: &str) -> (String, String) {
        match lang {
            UiLanguage::Tr => ("Ben".into(), if name.is_empty() { "Karşı taraf".into() } else { name.into() }),
            UiLanguage::En => ("Me".into(), if name.is_empty() { "Them".into() } else { name.into() }),
        }
    }

    /// The archive link for a `calls.csv` record of this card (empty when the call has no archive).
    fn archive_link(&self, card: &super::Card) -> String {
        card.archive.as_ref().map(|p| archive::relative_path(&self.data_dir(), p)).unwrap_or_default()
    }

    /// Where a card's archive folder goes: the data folder, or a throw-away folder in the system's temp folder for a
    /// demo call, so a demo never adds a call to the user's archive.
    fn archive_root(&self, card: u64) -> PathBuf {
        if lock(&self.demo_cards).contains_key(&card) {
            std::env::temp_dir().join("muhatap-demo")
        } else {
            self.data_dir()
        }
    }

    // ---- the call archive ----------------------------------------------------------------------------------

    /// The live path: folder + `call.json` (pending) + claim, link it to the card, write `live.txt` if the live
    /// session is over, then process the folder.
    fn run_after_call(self: &Arc<Self>, job: &AfterCallJob) -> Result<Processed, Failure> {
        let cfg = self.cfg();
        let dir = self.archive_root(job.card);
        let number = self.e164(&job.number, &cfg.default_country_code);
        let folder = CallFolder::locate(&dir, job.started, &number);
        folder.ensure_dir().map_err(Failure::Fatal)?;
        // Claim before the folder becomes visible as pending, so the pending worker cannot take it first.
        let Some(claim) = folder.claim().map_err(Failure::Retry)? else {
            return Ok(Processed::Busy);
        };
        let mut meta = CallMeta::new(&number, &job.name, job.direction, job.started);
        meta.answer = job.answered_at.map(|t| t.to_rfc3339());
        meta.end = job.ended_at.map(|t| t.to_rfc3339());
        meta.duration_sec = job.duration_sec;
        meta.reached = job.reached;
        folder.create(&meta).map_err(Failure::Fatal)?;
        lock(&self.archives).insert(job.card, folder.clone());
        self.dispatch(Event::Archive { card: job.card, folder: folder.path().to_path_buf() });
        self.write_live(job.card);
        self.process_claimed(&folder, &claim, Some(job.card), true)
    }

    /// Processes a pending folder found by the queue. `Busy` when another worker holds it.
    fn process_folder(self: &Arc<Self>, folder: &CallFolder) -> Result<Processed, Failure> {
        let Some(claim) = folder.claim().map_err(Failure::Retry)? else {
            return Ok(Processed::Busy);
        };
        self.process_claimed(folder, &claim, None, false)
    }

    /// Fetches the audio (skipped when `call.wav` exists), transcribes it (skipped when `transcript.txt` exists),
    /// writes the summary and marks the call done. `fresh`: the call just ended, so wait for the recorder.
    ///
    /// The phone keeps its recording until the call is known not to be personal: the copy pulled now is deleted from
    /// the phone only after the job's last [`Self::check_personal`], when the call is done. A recording pulled in an
    /// earlier run goes with the phone cleanup ([`Self::remove_archived_from_phone`]).
    fn process_claimed(
        self: &Arc<Self>,
        folder: &CallFolder,
        claim: &Claim,
        card: Option<u64>,
        fresh: bool,
    ) -> Result<Processed, Failure> {
        let mut meta = folder.read_meta().map_err(Failure::Fatal)?;
        match &meta.state {
            ArchiveState::Done => {
                if folder.has_audio() {
                    self.recording_ready(folder, card);
                }
                let t = folder.has(TRANSCRIPT_FILE).then(|| folder.file(TRANSCRIPT_FILE));
                return Ok(Processed::AlreadyDone { transcript: t });
            }
            ArchiveState::Failed(why) => return Err(Failure::Fatal(anyhow!("{why}"))),
            ArchiveState::NoRecording => return Err(Failure::NoRecording),
            ArchiveState::Pending => {}
        }
        self.check_personal(folder, &meta.number)?;
        let pulled = self.ensure_audio(folder, &mut meta, card, fresh)?;
        self.recording_ready(folder, card);
        claim.refresh();
        self.finish_claimed(folder, &mut meta, claim, card, pulled)
    }

    /// `call.wav` is complete in the folder: the card of the call can play it now, while the transcript is still
    /// being made. A job the pending worker took up later (the phone was away) has no card of its own; the card still
    /// linked to the folder gets the recording then, since it may stay on screen until its note is written.
    fn recording_ready(self: &Arc<Self>, folder: &CallFolder, card: Option<u64>) {
        let linked = || lock(&self.archives).iter().find(|(_, f)| f.path() == folder.path()).map(|(id, _)| *id);
        if let Some(card) = card.or_else(linked) {
            self.dispatch(Event::Recording { card, path: folder.audio() });
        }
    }

    /// The rest of [`Self::process_claimed`] once `call.wav` is in the folder: the texts ([`Self::ensure_text`],
    /// which marks the call done), then the phone's copy of a recording pulled in this run (`pulled`: its phone file
    /// and size) goes. A call found personal on the way stops before that, so the phone keeps its recording.
    fn finish_claimed(
        self: &Arc<Self>,
        folder: &CallFolder,
        meta: &mut CallMeta,
        claim: &Claim,
        card: Option<u64>,
        pulled: Option<(String, u64)>,
    ) -> Result<Processed, Failure> {
        self.check_personal(folder, &meta.number)?;
        let done = self.ensure_text(folder, meta, claim, card)?;
        let device = lock(&self.device).clone();
        if let (Some((remote, size)), Some(device)) = (pulled, device) {
            self.remove_from_phone(&device, folder, &remote, size);
        }
        Ok(done)
    }

    /// The call may still be archived and transcribed: its number is not personal. A number marked personal after
    /// the call ended (the card offers it, and the mark arrives after its undo time, while this job already runs), or
    /// before a pending folder was processed, stops the job: the texts made so far go, so does `call.wav` while the
    /// phone still has its copy ([`discard_audio`]), and the folder is closed as done ([`Failure::Personal`]). While
    /// the personal list cannot be read nothing goes ahead (fail closed): the folder stays pending.
    fn check_personal(&self, folder: &CallFolder, number: &str) -> Result<(), Failure> {
        let cfg = self.cfg();
        let (personal, unknown) = {
            let mut d = lock(&self.deps);
            for e in d.fill(&cfg, &self.paths) {
                log::warn!("{e}");
            }
            d.personal(number)
        };
        if personal {
            discard_texts(folder);
            discard_audio(folder);
            if let Err(e) = folder.update_meta(|m| m.state = ArchiveState::Done) {
                log::warn!("updating {}: {e:#}", folder.path().display());
            }
            log::info!("{}: the number is personal; closed without a transcript", folder.path().display());
            return Err(Failure::Personal);
        }
        if unknown {
            return Err(Failure::Retry(anyhow!(
                "the personal list cannot be read; nothing is transcribed until it can"
            )));
        }
        Ok(())
    }

    /// `call.wav` in the folder: copied from the demo file, or pulled from the phone through `call.wav.part`. Returns
    /// the phone file and its size when it was pulled now; the phone keeps it until the caller knows the call is not
    /// personal ([`Self::process_claimed`]).
    fn ensure_audio(
        self: &Arc<Self>,
        folder: &CallFolder,
        meta: &mut CallMeta,
        card: Option<u64>,
        fresh: bool,
    ) -> Result<Option<(String, u64)>, Failure> {
        if folder.has_audio() {
            return Ok(None);
        }
        let lang = self.cfg().ui_language;
        let part = folder.file(&format!("{AUDIO_FILE}.part"));
        let demo = card.and_then(|c| lock(&self.demo_cards).get(&c).and_then(|s| s.call.audio.clone()));
        if let Some(src) = demo {
            std::fs::copy(&src, &part)
                .and_then(|_| std::fs::rename(&part, folder.audio()))
                .with_context(|| format!("copying the demo recording {}", src.display()))
                .map_err(Failure::Fatal)?;
            return Ok(None);
        }
        if fresh && !self.sleep(RECORDER_MERGE_WAIT) {
            return Err(Failure::Retry(anyhow!("shutting down")));
        }
        // The number may have been marked personal while the recorder finished: then nothing is pulled.
        self.check_personal(folder, &meta.number)?;
        let device =
            lock(&self.device).clone().ok_or_else(|| Failure::Retry(anyhow!(text(lang, Text::PhoneNotConnected))))?;
        let call = CallWindow::of(meta);
        let taken = self.recordings_taken(folder);
        let tries = if fresh { RECORDING_SEARCH_TRIES } else { 1 };
        let remote = match self.find_recording(&device, call, &taken, tries) {
            Ok(Some(f)) => f,
            Ok(None) => return Err(self.recording_missing(folder, meta)),
            Err(e) => return Err(Failure::Retry(e)),
        };
        // A WAV the recorder is still writing (a long call's merge, or the one-channel fallback) would arrive cut off.
        let size = match self.wait_settled(&device, &remote, if fresh { SETTLE_TRIES } else { 1 }) {
            Ok(Some(size)) => size,
            Ok(None) => return Err(Failure::Retry(anyhow!("{} is still being written on the phone", remote.path))),
            Err(e) => return Err(Failure::Retry(e.context("checking the recording on the phone"))),
        };
        if let Some(c) = card {
            self.set_transcript_status(c, text(lang, Text::Fetching));
        }
        let pulled = device.pull(&remote.path, &part, size).context("pulling the recording").and_then(|()| {
            let got = std::fs::metadata(&part).map(|m| m.len()).context("reading the pulled recording")?;
            if got != size {
                bail!("the pulled recording has {got} bytes, the phone's {size}");
            }
            std::fs::rename(&part, folder.audio()).context("storing the recording")
        });
        if let Err(e) = pulled {
            let _ = std::fs::remove_file(&part);
            return Err(Failure::Retry(e));
        }
        if let Err(stop) = self.check_personal(folder, &meta.number) {
            // Marked personal (or the list became unreadable) during the pull: the phone keeps its recording and the
            // archive gets none.
            let _ = std::fs::remove_file(folder.audio());
            return Err(stop);
        }
        meta.phone_recording = Some(remote.path.clone());
        meta.on_phone = true;
        folder
            .update_meta(|m| {
                m.phone_recording = Some(remote.path.clone());
                m.on_phone = true;
            })
            .map_err(Failure::Fatal)?;
        Ok(Some((remote.path, size)))
    }

    /// The size of `file` once the recorder finished it; `None` while it is still written after `tries` looks.
    fn wait_settled(&self, device: &Device, file: &RemoteFile, tries: usize) -> Result<Option<u64>> {
        for i in 0..tries {
            if let Some(size) = device.settled_size(file)? {
                return Ok(Some(size));
            }
            if i + 1 < tries && !self.sleep(Duration::from_secs(5)) {
                bail!("shutting down");
            }
        }
        Ok(None)
    }

    /// Phone recordings that other calls already have (their `call.json` names them), so none goes to two calls.
    fn recordings_taken(&self, except: &CallFolder) -> HashSet<String> {
        let since = Local::now() - chrono::Duration::days(TAKEN_LOOKBACK_DAYS);
        archive::list_folders(&self.data_dir(), since)
            .into_iter()
            .filter(|l| l.folder.path() != except.path())
            .filter_map(|l| l.folder.read_meta().ok()?.phone_recording)
            .collect()
    }

    /// Deletes the phone's copy of a recording once it is archived and the call is known not to be personal:
    /// `call.wav` is in the folder with the phone file's size, `call.json` names the phone file, the job is past its
    /// last personal check (the folder is no longer pending) and the number is not on the personal list. The archive
    /// keeps the audio; only the phone copy goes.
    ///
    /// `on_phone` is cleared before the personal list and `call.wav` are looked at, so a personal mark that comes in
    /// meanwhile either finds it cleared and keeps `call.wav` ([`discard_audio`]) or is seen here: the recording is
    /// never deleted in both places. Whenever the phone keeps its copy `on_phone` is set again: the number is
    /// personal (then `call.wav` goes, as for any personal call while the phone has its copy), the personal list
    /// cannot be read, `call.wav` is gone or not the phone file's size, or the phone delete fails.
    fn remove_from_phone(&self, device: &Device, folder: &CallFolder, remote: &str, size: u64) {
        let meta = match folder.read_meta() {
            Ok(meta) => meta,
            Err(e) => {
                log::warn!("{remote} stays on the phone: {e:#}");
                return;
            }
        };
        if meta.state == ArchiveState::Pending {
            return;
        }
        if meta.phone_recording.as_deref() != Some(remote) {
            log::warn!("{remote} stays on the phone: {} names another recording", folder.path().display());
            return;
        }
        if let Err(e) = folder.update_meta(|m| m.on_phone = false) {
            log::warn!("{remote} stays on the phone: {e:#}");
            return;
        }
        let (personal, unknown) = lock(&self.deps).personal(&meta.number);
        let stays = if personal || unknown {
            log::info!("{remote} stays on the phone: the number is personal, or the personal list cannot be read");
            true
        } else if !std::fs::metadata(folder.audio()).is_ok_and(|m| m.len() == size) {
            log::warn!("{remote} stays on the phone: {} does not hold it", folder.path().display());
            true
        } else {
            let removed = device.remove_recording(remote);
            match &removed {
                Ok(()) => log::info!("{remote} removed from the phone (archived in {})", folder.path().display()),
                Err(e) => log::warn!("removing {remote} from the phone: {e:#}"),
            }
            removed.is_err()
        };
        if !stays {
            return;
        }
        match folder.update_meta(|m| m.on_phone = true) {
            Ok(_) if personal => discard_audio(folder),
            Ok(_) => {}
            Err(e) => {
                log::warn!("{remote} is still on the phone, {} could not record that: {e:#}", folder.path().display())
            }
        }
    }

    /// Deletes the phone copies of recordings archived before (by an earlier version, or when a removal failed), and
    /// the recordings the call log shows as unanswered or personal calls ([`expendable_recordings`]). Every other
    /// recording stays on the phone and is reported in the log once a run: one that may belong to a call archived
    /// without audio ([`keeps_its_recording`]; it is never attached to the call by itself), and one no archived call
    /// takes. Nothing is deleted while the archive cannot be read, and no recording that no archived call takes while
    /// the call log cannot be read. Personal calls count only while no other computer transcribes from the phone
    /// ([`Self::alone_on_phone`]).
    fn remove_archived_from_phone(&self) {
        let Some(device) = lock(&self.device).clone() else { return };
        let files = match device.list_recordings() {
            Ok(files) => files,
            Err(e) => {
                log::warn!("listing the recordings on the phone: {e:#}");
                return;
            }
        };
        if files.is_empty() {
            return;
        }
        let now = Local::now();
        let folders = match archive::list_folders_strict(&self.data_dir(), cleanup_since(&files, now)) {
            Ok(folders) => folders,
            Err(e) => {
                // A folder left out would leave its recording unclaimed: nothing is deleted until every one is read.
                log::warn!("phone cleanup skipped, the archive cannot be read: {e}");
                return;
            }
        };
        let claims = phone_claims(&folders, &files, now);
        for (folder, remote, size) in &claims.archived {
            if self.is_shutdown() {
                return;
            }
            self.remove_from_phone(&device, folder, remote, *size);
        }
        for (window, path, why) in &claims.report {
            for f in kept_for(&files, *window, &claims.named) {
                if lock(&self.kept_reported).insert(f.path.clone()) {
                    log::warn!(
                        "{} stays on the phone: it may be the recording of {} ({why}). Muhatap does not \
                         attach it by itself; listen to it and attach or delete it by hand",
                        f.path,
                        path.display()
                    );
                }
            }
        }
        let now_ts = now.timestamp();
        let candidates = cleanup_candidates(&files, &claims.named, &claims.keep, now_ts);
        let placed = candidates.iter().filter(|f| call_log_places(f, now_ts));
        let (rows, personal) = match placed.map(|f| f.started.unwrap_or(f.mtime).min(f.mtime)).min() {
            None => (Vec::new(), HashSet::new()),
            Some(oldest) => {
                let since = DateTime::from_timestamp(oldest - 86_400, 0).map_or(now, |t| t.with_timezone(&Local));
                let rows = match device.call_log_since(since) {
                    Ok(rows) => rows,
                    Err(e) => {
                        log::warn!("phone cleanup: reading the call log: {e:#}; no recording is deleted");
                        return;
                    }
                };
                let personal: HashSet<String> = if self.alone_on_phone(&device) {
                    let cfg = self.cfg();
                    let mut d = lock(&self.deps);
                    for e in d.fill(&cfg, &self.paths) {
                        log::warn!("{e}");
                    }
                    rows.iter().filter(|r| d.personal(&r.number) == (true, false)).map(|r| r.number.clone()).collect()
                } else {
                    HashSet::new()
                };
                (rows, personal)
            }
        };
        let gone: HashSet<String> =
            expendable_recordings(&candidates, &rows, |n| personal.contains(n), now_ts).into_iter().collect();
        for f in candidates {
            if self.is_shutdown() {
                return;
            }
            if gone.contains(&f.path) {
                match device.remove_recording(&f.path) {
                    Ok(()) => log::info!(
                        "{} removed from the phone: the call log shows an unanswered or personal call",
                        f.path
                    ),
                    Err(e) => log::warn!("removing {} from the phone: {e:#}", f.path),
                }
            } else if lock(&self.kept_reported).insert(f.path.clone()) {
                let why = if call_log_places(f, now_ts) {
                    "the call log does not show it as an unanswered or personal call"
                } else {
                    "it is over four days old, and by then the call log may have lost calls of its time"
                };
                log::warn!(
                    "{} stays on the phone: no archived call has its audio, and {why}; check it by hand",
                    f.path
                );
            }
        }
    }

    /// Whether no other computer transcribes from the phone ([`Device::other_recording_hosts`]): only then does this
    /// computer's personal list decide about a recording, as another one may keep a list this one does not, or still
    /// need the recording. Not known (the phone did not list the markers) counts as another computer. The other
    /// computers, and markers too old to count, are named in the log once a run.
    fn alone_on_phone(&self, device: &Device) -> bool {
        match device.other_recording_hosts() {
            Ok(hosts) => {
                for host in &hosts.stale {
                    if lock(&self.kept_reported).insert(format!("stale host {host}")) {
                        log::info!(
                            "phone cleanup: computer {host} has not touched its marker on the phone for two weeks; \
                             it is no longer waited for"
                        );
                    }
                }
                if !hosts.recent.is_empty() && lock(&self.kept_reported).insert(format!("hosts {:?}", hosts.recent)) {
                    log::warn!(
                        "phone cleanup: recordings of personal calls stay on the phone, as computer(s) {} also \
                         transcribe from it and may need them",
                        hosts.recent.join(", ")
                    );
                }
                hosts.recent.is_empty()
            }
            Err(e) => {
                log::warn!("phone cleanup: listing the other computers' markers: {e:#}; personal calls stay");
                false
            }
        }
    }

    /// Calls marked failed because of the speech engine (v0.1 gave up at the first engine error) go back to the
    /// queue; see [`engine_failure`].
    fn requeue_engine_failures(&self) {
        let since = Local::now() - chrono::Duration::days(REQUEUE_DAYS);
        for listed in archive::list_folders(&self.data_dir(), since) {
            let folder = listed.folder;
            let Ok(meta) = folder.read_meta() else { continue };
            if let ArchiveState::Failed(why) = &meta.state
                && engine_failure(why)
                && folder.has_audio()
            {
                match folder.update_meta(|m| m.state = ArchiveState::Pending) {
                    Ok(_) => log::info!("{} back in the queue (it failed with: {why})", folder.path().display()),
                    Err(e) => log::warn!("updating {}: {e:#}", folder.path().display()),
                }
            }
        }
    }

    /// No matching recording on the phone: count the search. After [`MAX_ATTEMPTS`] searches, or when the call is a
    /// day old, it is closed as `no-recording` and never searched for again (see [`CallMeta::recording_missing`]).
    fn recording_missing(&self, folder: &CallFolder, meta: &mut CallMeta) -> Failure {
        let closed = meta.recording_missing(Local::now());
        if let Err(e) = folder.write_progress(meta) {
            log::warn!("updating {}: {e:#}", folder.path().display());
        }
        if closed {
            Failure::NoRecording
        } else {
            Failure::Retry(anyhow!("no recording found on the phone (search {} of {MAX_ATTEMPTS})", meta.attempts))
        }
    }

    /// `transcript.txt` and `summary.txt` from `call.wav`, then `state: done`.
    fn ensure_text(
        self: &Arc<Self>,
        folder: &CallFolder,
        meta: &mut CallMeta,
        claim: &Claim,
        card: Option<u64>,
    ) -> Result<Processed, Failure> {
        let cfg = self.cfg();
        let lang = cfg.ui_language;
        let mut no_speech = false;
        let body = if folder.has(TRANSCRIPT_FILE) {
            let all = std::fs::read_to_string(folder.file(TRANSCRIPT_FILE)).unwrap_or_default();
            all.split_once("\n\n").map_or_else(|| all.clone(), |(_, b)| b.to_string())
        } else {
            // A request cannot be interrupted once sent, and live lines wait for each window: start between calls.
            if !self.wait_for_live_calls_holding(claim) {
                return Err(Failure::Retry(anyhow!("shutting down")));
            }
            self.check_personal(folder, &meta.number)?;
            let not_running =
                || Failure::Retry(TranscribeError::Gone("the speech engine is not running".into()).into());
            let engine = lock(&self.engine).clone().ok_or_else(not_running)?;
            if let Some(c) = card {
                self.set_transcript_status(c, text(lang, Text::Transcribing));
            }
            self.note_mono(&folder.audio());
            let lines = {
                let _in_use = InUse::new(&self.transcribing);
                let opts = Self::transcribe_options(&cfg);
                // A call that starts meanwhile is transcribed live first, between two windows of this one.
                let between = &mut || self.wait_for_live_calls_holding(claim);
                postcall::transcribe_wav(&folder.audio(), engine.as_ref(), &opts, between)
            };
            let description = engine.describe();
            drop(engine);
            self.run_pending_restart();
            let lines = match lines {
                Ok(l) => {
                    lock(&self.transcribe_failures).remove(folder.path());
                    l
                }
                // Stopped between two windows: the call stays in the queue.
                Err(_) if self.is_shutdown() => return Err(Failure::Retry(anyhow!("shutting down"))),
                Err(e) => return Err(self.transcription_failed(folder, meta, e)),
            };
            claim.refresh();
            // Marked personal while the engine worked: the transcript is not written.
            self.check_personal(folder, &meta.number)?;
            meta.engine = description;
            let (me, them) = Self::speaker_labels(lang, &meta.name);
            let body = postcall::format_transcript_with_neutral(&lines, &me, &them, neutral_label(lang));
            no_speech = lines.is_empty();
            folder
                .write_text(TRANSCRIPT_FILE, &transcript_text(meta, &body))
                .context("saving the transcript")
                .map_err(Failure::Fatal)?;
            body
        };

        // Checked again before the summary command sees the text, and before the call is marked done.
        self.check_personal(folder, &meta.number)?;
        let mut summary = None;
        if folder.has(SUMMARY_FILE) {
            summary = std::fs::read_to_string(folder.file(SUMMARY_FILE)).ok().map(|s| s.trim().to_string());
        } else if let Some(cmd) = cfg.summary.command.as_deref().map(str::trim).filter(|c| !c.is_empty())
            && !body.trim().is_empty()
        {
            match postcall::summarize(cmd, &body) {
                Ok(s) => {
                    let s = s.trim().to_string();
                    if !s.is_empty() {
                        if let Err(e) = folder.write_text(SUMMARY_FILE, &s) {
                            log::warn!("saving the summary: {e:#}");
                        }
                        summary = Some(s);
                    }
                }
                Err(e) => log::warn!("summary command failed: {e:#}"),
            }
        }
        self.check_personal(folder, &meta.number)?;
        meta.state = ArchiveState::Done;
        folder.write_progress(meta).map_err(Failure::Fatal)?;
        Ok(Processed::Done { transcript: folder.file(TRANSCRIPT_FILE), summary, no_speech })
    }

    /// A failed transcription. An engine or transport failure leaves the call pending (and restarts an engine whose
    /// process ended); an unreadable recording, or one the engine answered with an error several times, marks it
    /// failed.
    fn transcription_failed(self: &Arc<Self>, folder: &CallFolder, meta: &mut CallMeta, e: anyhow::Error) -> Failure {
        let Some(why) = TranscribeError::find(&e).cloned() else {
            return self.give_up(folder, meta, e.context("reading the recording"));
        };
        if why.is_gone() {
            self.engine_gone();
        }
        if matches!(why, TranscribeError::Response(_)) {
            let count = {
                let mut failures = lock(&self.transcribe_failures);
                let count = failures.entry(folder.path().to_path_buf()).or_insert(0);
                *count += 1;
                *count
            };
            if count >= RESPONSE_FAILURES_MAX {
                lock(&self.transcribe_failures).remove(folder.path());
                return self.give_up(folder, meta, e.context("transcribing the recording"));
            }
        }
        Failure::Retry(e.context("transcribing the recording"))
    }

    /// Waits while a live transcript runs (at most [`LIVE_WAIT_MAX`]); `false` when the core shuts down.
    fn wait_for_live_calls(&self) -> bool {
        let end = Instant::now() + LIVE_WAIT_MAX;
        while self.live_running() && Instant::now() < end {
            if !self.sleep(Duration::from_secs(1)) {
                return false;
            }
        }
        !self.is_shutdown()
    }

    /// [`Self::wait_for_live_calls`] for a job that holds `claim`, refreshed before and after the wait. A long call
    /// transcribed between back-to-back live calls waits before every window and can sit in the engine for an hour;
    /// a claim older than the stale age would let the next worker take the folder and transcribe it a second time.
    /// Each wait is at most [`LIVE_WAIT_MAX`] and each window far shorter, so the claim never gets that old.
    fn wait_for_live_calls_holding(&self, claim: &Claim) -> bool {
        claim.refresh();
        let go = self.wait_for_live_calls();
        claim.refresh();
        go
    }

    /// Says once that the phone records both sides in one channel (its fallback when the two-channel recording
    /// does not work): the transcript cannot tell who spoke.
    fn note_mono(&self, wav: &Path) {
        let mono = hound::WavReader::open(wav).is_ok_and(|r| r.spec().channels == 1);
        if mono && !self.mono_noted.swap(true, Ordering::SeqCst) {
            self.activity(Activity::new("act.mono_recording"));
        }
    }

    /// Marks the call failed with the reason (the audio stays) and returns the error for the caller.
    fn give_up(&self, folder: &CallFolder, meta: &mut CallMeta, e: anyhow::Error) -> Failure {
        meta.state = ArchiveState::Failed(format!("{e:#}"));
        if let Err(w) = folder.write_progress(meta) {
            log::warn!("updating {}: {w:#}", folder.path().display());
        }
        Failure::Fatal(e)
    }

    /// Remembers a live line; when the session ends, tries to write `live.txt`.
    fn note_live_event(&self, card: u64, ev: &LiveEvent) {
        match ev {
            LiveEvent::Line { speaker, start_sec, text } => {
                let snapshot = self.card_snapshot(card);
                let mut logs = lock(&self.live_logs);
                let log = logs.entry(card).or_default();
                if snapshot.is_some() {
                    log.card = snapshot;
                }
                log.lines.push(postcall::TranscriptLine {
                    speaker: (*speaker).into(),
                    start_sec: *start_sec,
                    text: text.clone(),
                });
            }
            LiveEvent::Finished => {
                lock(&self.live_logs).entry(card).or_default().finished = true;
                self.write_live(card);
            }
            LiveEvent::Status(_) => {}
        }
    }

    /// Writes `live.txt` once the live session is over and the call's folder exists (whichever comes last).
    fn write_live(&self, card: u64) {
        let Some(folder) = lock(&self.archives).get(&card).cloned() else { return };
        let lines = {
            let mut logs = lock(&self.live_logs);
            if !logs.get(&card).is_some_and(|l| l.finished) {
                return;
            }
            logs.remove(&card).map(|l| l.lines).unwrap_or_default()
        };
        if lines.is_empty() {
            return;
        }
        let meta = folder.read_meta().ok();
        let (personal, unknown) = lock(&self.deps).personal(meta.as_ref().map_or("", |m| m.number.as_str()));
        if personal || unknown {
            // Marked personal after the call (or the list cannot be read): no text of the call is kept.
            return;
        }
        let name = meta.map(|m| m.name).unwrap_or_default();
        let (me, them) = Self::speaker_labels(self.cfg().ui_language, &name);
        if let Err(e) = folder.write_text(LIVE_FILE, &postcall::format_transcript(&lines, &me, &them)) {
            log::warn!("saving the live text in {}: {e:#}", folder.path().display());
        }
    }

    /// Forgets the per-card state of closed cards once nothing needs it any more: their live text is kept (in the
    /// call's folder, or a folder of its own) and the entries go, so a tray app that runs for weeks does not grow.
    fn prune_closed_cards(self: &Arc<Self>) {
        let open: HashSet<u64> = lock(&self.machine).cards().iter().map(|c| c.id).collect();
        let busy: HashSet<u64> = lock(&self.after_calls).iter().copied().collect();
        let running: HashSet<u64> = lock(&self.lives).keys().copied().collect();
        let gone = |id: &u64| !open.contains(id) && !busy.contains(id) && !running.contains(id);
        let finished: Vec<u64> =
            lock(&self.live_logs).iter().filter(|(id, l)| l.finished && gone(id)).map(|(id, _)| *id).collect();
        for id in finished {
            self.keep_live_text(id);
        }
        let live_pending: HashSet<u64> = lock(&self.live_logs).keys().copied().collect();
        lock(&self.archives).retain(|id, _| !gone(id) || live_pending.contains(id));
        lock(&self.demo_cards).retain(|id, _| !gone(id) || live_pending.contains(id));
        self.run_pending_restart();
    }

    /// Saves the live text of a closed card: into its call's folder, or, when it has none (after-call transcription
    /// off, the card closed early, another computer holds the folder), into a folder of its own. That folder waits for
    /// the after-call transcript when the after-call rule takes the call (as the sweep would), and is done otherwise.
    /// Nothing is kept for a number marked personal.
    fn keep_live_text(&self, card: u64) {
        let Some(log) = lock(&self.live_logs).remove(&card) else { return };
        let Some(c) = log.card.filter(|_| !log.lines.is_empty()) else { return };
        let cfg = self.cfg();
        let number = self.e164(&c.number, &cfg.default_country_code);
        if !number.is_empty() && lock(&self.deps).personal.as_ref().is_some_and(|p| p.contains(&number)) {
            return;
        }
        let folder = lock(&self.archives)
            .get(&card)
            .cloned()
            .or_else(|| c.archive.clone().map(CallFolder::at))
            .unwrap_or_else(|| CallFolder::locate(&cfg.data_dir(&self.paths), c.started, &number));
        if folder.has(LIVE_FILE) {
            return;
        }
        let name = c.contact.as_ref().map(|v| v.name.clone()).or_else(|| c.phone_book_name.clone()).unwrap_or_default();
        if folder.read_meta().is_err() {
            let mut meta = CallMeta::new(&number, &name, c.direction, c.started);
            meta.answer = c.answered_at.map(|t| t.to_rfc3339());
            meta.end = c.ended_at.map(|t| t.to_rfc3339());
            meta.duration_sec = c.duration_sec;
            meta.reached = c.reached;
            let t = &cfg.transcription;
            let after_call = t.enabled
                && t.after_call
                && c.reached != Some(false)
                && transcribes(t.contacts_only, c.contact.is_some(), false);
            if !after_call {
                meta.state = ArchiveState::Done;
            }
            if let Err(e) = folder.ensure_dir().and_then(|()| folder.create(&meta)) {
                log::warn!("keeping the live text of card {card}: {e:#}");
                return;
            }
        }
        let (me, them) = Self::speaker_labels(cfg.ui_language, &name);
        match folder.write_text(LIVE_FILE, &postcall::format_transcript(&log.lines, &me, &them)) {
            Ok(_) => log::info!("live text of card {card} kept in {}", folder.path().display()),
            Err(e) => log::warn!("saving the live text in {}: {e:#}", folder.path().display()),
        }
    }

    /// The recording of the call (see [`pick_recording`]). `Ok(None)`: none found after `tries` looks, 5 s apart.
    fn find_recording(
        &self,
        device: &Device,
        call: CallWindow,
        taken: &HashSet<String>,
        tries: usize,
    ) -> Result<Option<RemoteFile>> {
        for i in 0..tries {
            let files = device.list_recordings().context("listing the recordings on the phone")?;
            if let Some(f) = pick_recording(files, call, taken) {
                return Ok(Some(f));
            }
            if i + 1 < tries && !self.sleep(Duration::from_secs(5)) {
                bail!("shutting down");
            }
        }
        Ok(None)
    }

    /// On connection: archive calls made while Muhatap was closed, then process the pending queue.
    fn start_archive_worker(self: &Arc<Self>, sweep: bool) {
        if self.archive_worker.swap(true, Ordering::SeqCst) {
            return;
        }
        let sh = self.clone();
        let started = spawn("muhatap-archive", move || {
            // A call left untranscribed during this sweep may be missing from the call log it read.
            if sweep && sh.sweep_missed() && !sh.resweep.swap(false, Ordering::SeqCst) {
                *lock(&sh.sweep_held) = None;
                sh.swept.store(true, Ordering::SeqCst);
            }
            sh.refresh_recordings();
            sh.process_pending();
            sh.refresh_recordings();
            let left = sh.count_pending();
            sh.archive_worker.store(false, Ordering::SeqCst);
            sh.schedule_pending_retry(left > 0);
        });
        if started.is_none() {
            self.archive_worker.store(false, Ordering::SeqCst);
        }
    }

    /// Counts the pending queue for [`AppState::pending_calls`].
    fn count_pending(&self) -> usize {
        let n = archive::list_pending(&self.data_dir(), Local::now()).len();
        let changed = {
            let mut s = lock(&self.state);
            std::mem::replace(&mut s.pending_calls, n) != n
        };
        if changed {
            self.repaint();
        }
        n
    }

    /// The next retry of the pending queue: soon after a run that cleared it, later and later while calls stay
    /// pending (a recording that is not on the phone yet will not be there a minute later either).
    fn schedule_pending_retry(&self, some_left: bool) {
        let mut retry = lock(&self.pending_retry);
        let wait = if some_left { retry.1 } else { PENDING_RETRY_MIN };
        retry.0 = Instant::now() + wait;
        retry.1 = if some_left { (wait * 2).min(PENDING_RETRY_MAX) } else { PENDING_RETRY_MIN };
    }

    /// Tick: while the phone is connected, retries pending calls when the next retry is due. Without this a call
    /// that was postponed (engine starting, recording not found yet, a failed pull) waited for the next reconnect.
    /// With nothing pending the worker runs every [`PHONE_CLEANUP_EVERY`], for its phone cleanup. Until a sweep has
    /// completed in this phone session (it failed at connect, or a worker that was still running skipped it) each
    /// run tries the sweep again.
    fn retry_pending_when_due(self: &Arc<Self>) {
        if lock(&self.device).is_none() {
            return;
        }
        let wait = if lock(&self.state).pending_calls == 0 { PHONE_CLEANUP_EVERY } else { Duration::ZERO };
        if lock(&self.pending_retry).0 + wait <= Instant::now() {
            self.start_archive_worker(!self.swept.load(Ordering::SeqCst));
        }
    }

    /// At connect, before this session's live calls add folders: the floor the sweep reads from until one completes
    /// ([`sweep_since`]). A floor still held from an earlier session, whose sweep never completed, stays when it lies
    /// further back: the calls since then have not been swept either.
    fn hold_sweep_floor(&self, device: Option<&Device>) {
        let horizon = self.sweep_horizon(device);
        let folders = archive::list_folders(&self.data_dir(), horizon);
        let floor = sweep_floor(&folders, horizon);
        let mut held = lock(&self.sweep_held);
        *held = Some(held.map_or(floor, |earlier| earlier.min(floor)));
    }

    /// How far back the sweep may read ([`archive::sweep_horizon`]): recordings stay on the phone, so the oldest one
    /// tells how far back calls made away from the PC can be fetched. A week when the phone cannot list them.
    fn sweep_horizon(&self, device: Option<&Device>) -> DateTime<Local> {
        let oldest = device.and_then(|d| match d.list_recordings() {
            Ok(files) => files.iter().map(|f| f.mtime).min(),
            Err(e) => {
                log::warn!("sweep: listing the recordings on the phone: {e:#}");
                None
            }
        });
        archive::sweep_horizon(Local::now(), oldest)
    }

    /// Reads the phone's call log since the newest call archived before the phone connected (a week, or back to the
    /// oldest recording on the phone, [`Self::sweep_horizon`] and [`sweep_since`]) and creates a pending folder for every reached call that passes the after-call rule and has
    /// neither a folder nor a `calls.csv` record yet. Returns whether every such call has its folder now (with
    /// after-call transcription off there is none to make); `false` when the call log or the personal list could not
    /// be read (or the contacts, with "contacts only"), a folder could not be made, or the core shut down meanwhile.
    fn sweep_missed(self: &Arc<Self>) -> bool {
        let cfg = self.cfg();
        if !(cfg.transcription.enabled && cfg.transcription.after_call) {
            return true;
        }
        let Some(device) = lock(&self.device).clone() else { return false };
        let cc = cfg.default_country_code.clone();
        let dir = cfg.data_dir(&self.paths);
        let horizon = self.sweep_horizon(Some(&device));
        let folders = archive::list_folders(&dir, horizon);
        let since = sweep_since(*lock(&self.sweep_held), &folders, horizon);
        let rows = match device.call_log_since(since) {
            Ok(r) => r,
            Err(e) => {
                log::warn!("sweep: reading the phone's call log: {e:#}");
                return false;
            }
        };
        // Only archive folders count as "done": a calls.csv row without a folder is a call that was logged but never
        // archived (e.g. the app closed first), and the after-call rule below decides again whether it qualifies.
        let known = archive::known_from_folders(&folders, &cc);
        let picked = {
            let mut d = lock(&self.deps);
            let mut contacts_stale = false;
            if let Some(b) = d.contacts.as_mut()
                && let Err(e) = b.refresh()
            {
                log::warn!("refreshing contacts: {e:#}");
                contacts_stale = true;
            }
            for e in d.fill(&cfg, &self.paths) {
                log::warn!("{e}");
            }
            if d.personal_error.is_some() {
                // Fail closed: with the personal list unreadable any call could be a personal one.
                log::warn!("sweep skipped: the personal list cannot be read");
                return false;
            }
            let contacts_only = cfg.transcription.contacts_only;
            if contacts_only && (d.contacts.is_none() || contacts_stale) {
                // Fail closed: "contacts only" cannot tell which calls to archive without the current contacts.
                log::warn!("sweep skipped: the contacts cannot be read and only contacts are transcribed");
                return false;
            }
            archive::select_sweep(&rows, &known, since.timestamp_millis(), &cc, |n| {
                let contact = !n.is_empty() && d.contacts.as_ref().is_some_and(|b| b.find(n).is_some());
                let (personal, _) = d.personal(n);
                transcribes(contacts_only, contact, personal)
            })
        };
        let (mut created, mut complete) = (0, true);
        for call in picked {
            if self.is_shutdown() {
                return false;
            }
            let number = self.e164(&call.number, &cc);
            let mut meta = CallMeta::new(&number, &self.display_name(&call.number, &cc), call.direction, call.started);
            meta.duration_sec = Some(call.duration_sec);
            meta.reached = Some(true);
            let folder = CallFolder::locate(&dir, call.started, &number);
            match folder.ensure_dir().and_then(|()| folder.create(&meta)) {
                Ok(_) => created += 1,
                Err(e) => {
                    log::warn!("sweep: creating {}: {e:#}", folder.path().display());
                    complete = false;
                }
            }
        }
        if created > 0 {
            self.activity(Activity::detail("act.calls_found", created.to_string()));
        }
        complete
    }

    /// Contact name, else the phone book's name, else empty.
    fn display_name(&self, number: &str, cc: &str) -> String {
        if number.is_empty() {
            return String::new();
        }
        let cols = self.cfg().contacts;
        {
            let d = lock(&self.deps);
            if let Some(b) = d.contacts.as_ref()
                && let Some(c) = b.find(number)
            {
                return contact_view(b, c, &cols).name;
            }
        }
        lock(&self.phone_book).get(&number::key(number, cc)).cloned().unwrap_or_default()
    }

    /// Processes pending folders, oldest first, until the phone goes away or the core shuts down.
    fn process_pending(self: &Arc<Self>) {
        self.requeue_engine_failures();
        self.remove_archived_from_phone();
        let pending = archive::list_pending(&self.data_dir(), Local::now());
        if pending.is_empty() {
            return;
        }
        self.wait_for_engine(ENGINE_WAIT);
        for (folder, _) in pending {
            if self.is_shutdown() {
                return;
            }
            match self.process_folder(&folder) {
                Ok(Processed::Done { transcript, .. }) => {
                    self.activity(Activity::detail("act.transcript_saved", transcript.display().to_string()));
                }
                Ok(_) => {}
                Err(Failure::Retry(e)) => {
                    log::warn!("pending call {}: {e:#}", folder.path().display());
                    if lock(&self.device).is_none() {
                        return;
                    }
                }
                Err(Failure::Fatal(e)) => log::warn!("pending call {}: {e:#}", folder.path().display()),
                Err(Failure::NoRecording) => {
                    log::info!("pending call {}: closed, the phone has no recording of it", folder.path().display());
                }
                // Logged where it was found.
                Err(Failure::Personal) => {}
            }
        }
    }

    /// Waits while the speech engine is starting (it needs a few seconds after launch).
    fn wait_for_engine(&self, max: Duration) {
        let end = Instant::now() + max;
        while lock(&self.engine).is_none()
            && matches!(lock(&self.state).engine, EngineState::Starting)
            && Instant::now() < end
        {
            if !self.sleep(Duration::from_millis(500)) {
                return;
            }
        }
    }

    // ---- demo mode -----------------------------------------------------------------------------------------

    fn simulate(self: &Arc<Self>, call: SimulatedCall) {
        {
            let mut s = lock(&self.state);
            if s.demo_running {
                return;
            }
            s.demo_running = true;
        }
        self.repaint();
        let audio_secs = call.audio.as_deref().and_then(wav_seconds).map(|s| s.ceil().max(1.0) as u64);
        let talk = audio_secs.map_or(DEMO_NO_AUDIO_TALK, Duration::from_secs);
        let duration_sec = if call.answered { u32::try_from(talk.as_secs()).unwrap_or(u32::MAX) } else { 0 };
        *lock(&self.sim) = Some(SimState { call: call.clone(), duration_sec });
        let sh = self.clone();
        let started = spawn("muhatap-demo", move || {
            sh.run_simulation(&call, talk);
            *lock(&sh.sim) = None;
            lock(&sh.state).demo_running = false;
            sh.repaint();
        });
        if started.is_none() {
            *lock(&self.sim) = None;
            lock(&self.state).demo_running = false;
        }
    }

    /// Feeds the state machine the events a real phone would send.
    fn run_simulation(self: &Arc<Self>, call: &SimulatedCall, talk: Duration) {
        let number = call.number.clone();
        if call.outgoing {
            self.phone_event_from(PhoneEvent::Offhook(number), true);
            if !self.sleep(if call.answered { talk } else { DEMO_UNANSWERED_OUTGOING }) {
                return;
            }
        } else {
            self.phone_event_from(PhoneEvent::Ringing(number.clone()), true);
            if call.answered {
                if !self.sleep(DEMO_ANSWER_AFTER) {
                    return;
                }
                self.phone_event_from(PhoneEvent::Offhook(number), true);
                if !self.sleep(talk) {
                    return;
                }
            } else if !self.sleep(DEMO_RING) {
                return;
            }
        }
        self.phone_event_from(PhoneEvent::Idle, true);
    }

    // ---- phone connection ----------------------------------------------------------------------------------

    /// Connects, watches, and reconnects with backoff 5 s → 120 s until shutdown. The delay starts again at 5 s after
    /// a connection that lasted, or when the user asks for a reconnect; a helper that fails right after connecting
    /// keeps backing off instead of looping.
    fn connection_loop(self: &Arc<Self>, wake: &Receiver<()>) {
        let mut delay = RETRY_MIN;
        // The first connection of this run replaces the phone helpers an earlier run left behind.
        let mut fresh = true;
        while !self.is_shutdown() {
            if !self.cfg().phone.enabled {
                // Used without a phone: wait for the settings to change (apply_config wakes us) or for shutdown.
                self.set_connection(Connection::Off);
                if let Err(RecvTimeoutError::Disconnected) = wake.recv_timeout(Duration::from_secs(2)) {
                    thread::sleep(Duration::from_secs(1));
                }
                delay = RETRY_MIN;
                continue;
            }
            while wake.try_recv().is_ok() {}
            let began = Instant::now();
            let reason = match self.session(wake, &mut fresh) {
                Ok(SessionEnd::Stop) => break,
                Ok(SessionEnd::Reconnect) => {
                    delay = RETRY_MIN;
                    continue;
                }
                Ok(SessionEnd::Disconnected(r)) | Err(r) => r,
            };
            if began.elapsed() >= STABLE_SESSION {
                delay = RETRY_MIN;
            }
            // Another program's adb of a different version stops ours (and ours stops it): say so, whatever broke.
            let reason = if adb::version_conflict_within(began.elapsed() + Duration::from_secs(1)) {
                let cfg = self.cfg();
                let adb_path = Adb::locate(cfg.phone.adb_path.as_deref(), &self.paths.tools_dir)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                PhoneError::AdbConflict { adb_path }
            } else {
                reason
            };
            self.phone_activity(&reason);
            let mut remaining = delay;
            let mut woken = false;
            while remaining > 0 && !self.is_shutdown() {
                self.set_connection(Connection::Failed { reason: reason.clone(), retry_in_sec: remaining });
                match wake.recv_timeout(Duration::from_secs(1)) {
                    Ok(()) => {
                        woken = true;
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => remaining -= 1,
                    Err(RecvTimeoutError::Disconnected) => {
                        thread::sleep(Duration::from_secs(1));
                        remaining -= 1;
                    }
                }
            }
            delay = if woken { RETRY_MIN } else { (delay * 2).min(RETRY_MAX) };
        }
    }

    /// A failed connection in the activity list, in the UI language; the technical detail goes to the log.
    fn phone_activity(&self, e: &PhoneError) {
        log::warn!("phone connection: {e}");
        self.activity(Activity::detail("act.phone", e.text(self.cfg().ui_language)));
    }

    /// One connection: locate adb → find/connect → check Android → helpers → phone book → watcher READY → watch.
    /// `fresh`: restart the helpers that run already (cleared once that was done).
    ///
    /// The status shows "connected" only once the watcher said READY within [`READY_TIMEOUT`]. When the session ends
    /// because Muhatap quits or the phone is turned off in the settings, the helpers on the phone are stopped: they
    /// would record every call otherwise.
    fn session(self: &Arc<Self>, wake: &Receiver<()>, fresh: &mut bool) -> Result<SessionEnd, PhoneError> {
        let cfg = self.cfg();
        let adb_path = loop {
            if self.is_shutdown() {
                return Ok(SessionEnd::Stop);
            }
            let cfg = self.cfg();
            if !cfg.phone.enabled {
                return Ok(SessionEnd::Reconnect);
            }
            if let Some(p) = Adb::locate(cfg.phone.adb_path.as_deref(), &self.paths.tools_dir) {
                break p;
            }
            self.set_connection(Connection::NeedsAdb);
            // The setup wizard installs adb in the meantime; look again every two seconds.
            let _ = wake.recv_timeout(Duration::from_secs(2));
        };
        self.set_connection(Connection::Searching);
        log::info!("adb {}: {}", adb_path.display(), Adb::new(adb_path.clone()).version());
        let adb = Adb::new(adb_path);
        let found = discovery::find_and_connect(&adb, cfg.phone.last_device.as_deref())?;
        let serial = found.serial.clone();
        let device = Device::new(adb, serial.clone()).with_country_code(&cfg.default_country_code);
        device.check_android()?;
        let helper_failed = |e: anyhow::Error| PhoneError::from_chain(&e, |detail| PhoneError::HelperFailed { detail });
        let report = device.ensure_helpers(*fresh, records(&cfg)).map_err(helper_failed)?;
        if !report.deferred {
            *fresh = false;
        }
        self.report_helpers(&report);
        // The call tracker notes every call as it begins, so only one that was running already knows the call going
        // on now; one started just now came in during it, like the watcher.
        let tracker_knows = report.tracker == RecorderStatus::AlreadyRunning;
        self.load_phone_book(&device, &cfg.default_country_code);
        *lock(&self.connected_at) = Some(Local::now());
        let (child, events) = device.start_watcher().map_err(helper_failed)?;
        let stream = WatcherStream(child);
        let early = match wait_ready(&events, wake, || self.is_shutdown())? {
            Startup::Ready(early) => early,
            Startup::End(end) => return Ok(self.end_session(&device, stream, end)),
        };
        // Until this session's sweep has completed, the phone cleanup deletes only recordings beyond any sweep.
        self.swept.store(false, Ordering::SeqCst);
        self.hold_sweep_floor(Some(&device));
        *lock(&self.device) = Some(device.clone());
        self.remember_device(&found.known().to_setting());
        self.set_connection(Connection::Connected { serial: serial.clone() });
        self.activity(Activity::detail("act.phone_connected", serial.clone()));
        self.activity(Activity::new("act.watcher_running"));
        self.start_archive_worker(true);

        let end = self.run_watcher(&device, &events, wake, tracker_knows, early);
        *lock(&self.device) = None;
        if !matches!(end, SessionEnd::Stop) {
            // A card of a call going on must not look live while nothing reports on it.
            self.dispatch(Event::ConnectionLost);
        }
        Ok(self.end_session(&device, stream, end))
    }

    /// Closes the watcher stream; stops the phone helpers when Muhatap quits or the phone was turned off.
    fn end_session(&self, device: &Device, stream: WatcherStream, end: SessionEnd) -> SessionEnd {
        drop(stream);
        if matches!(end, SessionEnd::Stop) || !self.cfg().phone.enabled {
            match device.stop_helpers() {
                Ok(()) => self.activity(Activity::new("act.helpers_stopped")),
                Err(e) => log::warn!("stopping the phone helpers: {e:#}"),
            }
        }
        end
    }

    /// Activity lines for what [`Device::ensure_helpers`] did.
    fn report_helpers(&self, report: &HelperReport) {
        if report.replaced {
            self.activity(Activity::new("act.helpers_updated"));
        }
        for (key, what, status) in [
            ("act.recorder_not_started", "recorder", &report.recorder),
            ("act.tracker_not_started", "call tracker", &report.tracker),
        ] {
            if let RecorderStatus::Failed(why) = status {
                log::warn!("the {what} could not start on the phone: {why}");
                self.activity(Activity::new(key));
            }
        }
    }

    /// After a call (IDLE), makes sure the recorder and the call tracker still run, and replaces helpers that another
    /// Muhatap version started meanwhile; also when transcription is turned on or off, which starts the recorder or
    /// stops it, the latter unless another connected computer records ([`records`], [`Device::ensure_helpers`]). On a thread, so the next ring is not held up. Right after the call the recorder is
    /// still merging its raw files and the phone looks busy, so work that was deferred then is tried once more
    /// [`HELPERS_RETRY_AFTER`] later, while this phone is still connected.
    fn check_helpers(self: &Arc<Self>, device: &Device) {
        if self.helper_check.swap(true, Ordering::SeqCst) {
            return;
        }
        let sh = self.clone();
        let device = device.clone();
        let started = spawn("muhatap-helpers", move || {
            // Whether the work was deferred.
            let check = || match device.ensure_helpers(false, records(&sh.cfg())) {
                Ok(report) => {
                    sh.report_helpers(&report);
                    report.deferred
                }
                Err(e) => {
                    log::warn!("checking the phone helpers: {e:#}");
                    false
                }
            };
            let connected = || lock(&sh.device).as_ref().is_some_and(|d| d.serial == device.serial);
            if check() && sh.sleep(HELPERS_RETRY_AFTER) && connected() {
                check();
            }
            sh.helper_check.store(false, Ordering::SeqCst);
        });
        if started.is_none() {
            self.helper_check.store(false, Ordering::SeqCst);
        }
    }

    fn load_phone_book(&self, device: &Device, cc: &str) {
        match device.phone_contacts() {
            Ok(list) => {
                let map: HashMap<String, String> = list
                    .into_iter()
                    .filter_map(|(name, num)| {
                        let key = number::key(&num, cc);
                        (!key.is_empty() && !name.trim().is_empty()).then_some((key, name))
                    })
                    .collect();
                log::info!("phone book: {} entries", map.len());
                *lock(&self.phone_book) = map;
            }
            Err(e) => {
                log::warn!("reading the phone book: {e:#}");
                lock(&self.phone_book).clear();
            }
        }
    }

    /// Remembers the phone that worked (`<address> <serial number>`, see [`discovery::KnownPhone`]) so the next start
    /// connects directly, and finds it again after its wireless-debugging port changed. A hand edit of `config.toml`
    /// is read first, so this save does not undo it.
    fn remember_device(self: &Arc<Self>, setting: &str) {
        if self.cfg().phone.last_device.as_deref() == Some(setting) {
            return;
        }
        self.reload_config_if_changed_now();
        let snapshot = {
            let mut c = self.config.write().unwrap_or_else(PoisonError::into_inner);
            c.phone.last_device = Some(setting.to_string());
            c.clone()
        };
        self.publish_config(&snapshot);
        self.save_config(&snapshot);
    }

    /// Forwards watcher events until the stream ends, a reconnect is requested or the core shuts down.
    ///
    /// The watcher reports the phone's state right after READY (or just before it: `early`, handled first). An
    /// OFFHOOK then is a call that began before the connection: the watcher knows no number for it (the phone keeps
    /// only a ringing call's number), so the call tracker's note is read once ([`Self::joined_call`]);
    /// `tracker_knows` says whether that note can be trusted. After each later IDLE the helpers are checked
    /// ([`Self::check_helpers`]).
    fn run_watcher(
        self: &Arc<Self>,
        device: &Device,
        events: &Receiver<PhoneEvent>,
        wake: &Receiver<()>,
        tracker_knows: bool,
        mut early: Option<PhoneEvent>,
    ) -> SessionEnd {
        let mut first_state = true;
        loop {
            if self.is_shutdown() {
                return SessionEnd::Stop;
            }
            if wake.try_recv().is_ok() {
                return SessionEnd::Reconnect;
            }
            let next = match early.take() {
                Some(event) => Ok(event),
                None => events.recv_timeout(Duration::from_millis(500)),
            };
            match next {
                Ok(PhoneEvent::Disconnected(detail)) => {
                    return SessionEnd::Disconnected(PhoneError::Disconnected { detail });
                }
                Ok(PhoneEvent::Offhook(number)) if first_state => {
                    first_state = false;
                    self.joined_call(device, number, tracker_knows);
                }
                Ok(ev) => {
                    let after_call = matches!(ev, PhoneEvent::Idle) && !first_state;
                    if matches!(ev, PhoneEvent::Ringing(_) | PhoneEvent::Idle) {
                        first_state = false;
                    }
                    self.phone_event(ev);
                    if after_call {
                        self.check_helpers(device);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return SessionEnd::Disconnected(PhoneError::Disconnected { detail: String::new() });
                }
            }
        }
    }

    /// The phone connected during a call: asks the call tracker once what it noted when the call began.
    fn joined_call(self: &Arc<Self>, device: &Device, reported: String, tracker_knows: bool) {
        let noted = if tracker_knows {
            device.current_call().unwrap_or_else(|e| {
                log::warn!("reading the call going on: {e:#}");
                None
            })
        } else {
            None
        };
        let call = joined_call_from(noted, reported, Local::now());
        if call.number.is_empty() {
            log::info!("connected during a call whose number could not be read");
        }
        let lookup = self.lookup(&call.number);
        self.dispatch(Event::Joined { call, lookup });
    }

    // ---- shutdown ------------------------------------------------------------------------------------------

    /// Stops everything the core started: watcher (its thread notices the flag), live sessions, engine.
    fn shutdown(self: &Arc<Self>) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.wake.send(());
        let fx = {
            let mut m = lock(&self.machine);
            let fx = m.shutdown();
            lock(&self.state).cards = Vec::new();
            fx
        };
        self.run_effects(fx);
        // The rows of the cards closed just now, and those no file took at the last try: a flush running on another
        // thread left them for the tick, which will not come. This flush takes the same way (calls.csv, else
        // calls.pending.csv, else calls.pending.more.csv), and waiting rows stay in those files for the next start.
        if !lock(&self.unsaved).rows.is_empty() {
            drop(lock(&self.unsaved_flush));
            self.flush_unsaved();
        }
        // Rows no file took: the log is the last place they can be found (it masks the numbers).
        for rec in lock(&self.unsaved).rows.drain(..) {
            log::error!("this call is not in calls.csv (the file could not be written): {} {}", rec.time, rec.number);
        }
        let sessions: Vec<LiveSession> = lock(&self.lives).drain().map(|(_, s)| s).collect();
        for s in sessions {
            s.stop();
        }
        self.engine_gen.fetch_add(1, Ordering::SeqCst);
        *lock(&self.engine) = None;
        self.repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn file(name: &str, mtime: i64) -> RemoteFile {
        RemoteFile { path: name.into(), size: 1, mtime, started: None }
    }

    /// A recording named after `started`, finished at `mtime`.
    fn named(name: &str, started: i64, mtime: i64) -> RemoteFile {
        RemoteFile { path: name.into(), size: 1, mtime, started: Some(started) }
    }

    fn outgoing(started: i64, ended: Option<i64>) -> CallWindow {
        CallWindow { started, answered: None, ended, duration: None, incoming: false }
    }

    /// A recording named after `started` and finished at `mtime`, at its real place on the phone.
    fn on_phone(stamp: &str, started: i64, mtime: i64) -> RemoteFile {
        RemoteFile {
            path: format!("/sdcard/Recordings/Muhatap/call_{stamp}.wav"),
            size: 1,
            mtime,
            started: Some(started),
        }
    }

    /// A call-log row on the computer's clock: begun at `at` (Unix seconds), `duration` seconds talked.
    fn row(at: i64, duration: u32, number: &str) -> CallLogRow {
        CallLogRow { number: number.into(), date_ms: at * 1000, duration, kind: Some(2) }
    }

    /// Only a recording the call log shows as an unanswered try or a personal call goes; any doubt keeps it.
    #[test]
    fn only_unanswered_and_personal_recordings_go() {
        let t = 1_764_000_000;
        let lead = "05321234567";
        let home = "05559998877";
        let unanswered = on_phone("a", t + 1, t + 35);
        let business = on_phone("b", t + 1_000, t + 1_300);
        let personal = on_phone("c", t + 5_000, t + 5_200);
        let tried = on_phone("d", t + 9_000, t + 9_030);
        let redial = on_phone("e", t + 9_041, t + 9_170);
        let hidden = on_phone("f", t + 12_000, t + 12_100);
        let rows = [
            row(t, 0, lead),
            row(t + 1_000, 290, lead),
            row(t + 5_000, 190, home),
            row(t + 9_000, 0, lead),
            row(t + 9_040, 120, lead),
            row(t + 12_000, 95, ""),
        ];
        let files = [&unanswered, &business, &personal, &tried, &redial, &hidden];
        let is_home = |n: &str| n == home;
        let now = t + 86_400;
        let gone = expendable_recordings(&files, &rows, is_home, now);
        assert_eq!(gone, vec![unanswered.path.clone(), personal.path.clone()]);
        // The personal list cannot be read (or another computer may judge differently): only the unanswered try goes.
        assert_eq!(expendable_recordings(&files, &rows, |_| false, now), vec![unanswered.path.clone()]);
        // A hidden number is never taken for a personal one.
        assert!(expendable_recordings(&[&hidden], &rows, |_| true, now).is_empty());
        // No row at all: the call log no longer has the call, or never had it.
        assert!(expendable_recordings(&[&unanswered], &[], is_home, now).is_empty());
        // Over four days old: the call log may have lost the recording's own call by then.
        assert!(call_log_places(&unanswered, t + 35 + EXPENDABLE_MAX_SECS));
        assert!(expendable_recordings(&files, &rows, is_home, t + 12_101 + EXPENDABLE_MAX_SECS).is_empty());
    }

    /// Gate review 3: an answered call a few minutes before or after an unanswered try kept the try's recording for
    /// good. Only a call that overlaps the recording's own time has a say: its audio may be in the file.
    #[test]
    fn a_call_next_to_an_unanswered_try_does_not_keep_it() {
        let t = 1_764_000_000;
        let lead = "05321234567";
        let other = "05330001122";
        // Answered at 11:33:52 for 17 s; the try at 11:41 is recorded for 30 s.
        let before = row(t, 17, other);
        let try_at = t + 428;
        let tried = on_phone("a", try_at + 1, try_at + 32);
        let after = row(try_at + 32 + RING_ALLOWANCE_SECS, 60, other);
        let rows = [before, row(try_at, 0, lead), after];
        assert_eq!(expendable_recordings(&[&tried], &rows, |_| false, t + 86_400), vec![tried.path.clone()]);
        // A call that began while the try was still being written (call waiting) keeps it.
        let waiting = row(try_at + 20, 40, other);
        assert!(expendable_recordings(&[&tried], &[row(try_at, 0, lead), waiting], |_| false, t + 86_400).is_empty());
        // So does an answered call that ended, with its ring and merge time, just as the try began.
        let ending = row(try_at - RING_ALLOWANCE_SECS - 30 - MERGE_SLACK_SECS + 1, 30, other);
        assert!(expendable_recordings(&[&tried], &[ending, row(try_at, 0, lead)], |_| false, t + 86_400).is_empty());
    }

    /// A recording named in another time zone (the phone travelled, or its zone changed) lies an hour off its call. An
    /// unanswered try an hour earlier does not take it: the recording's last change, which no time zone moves, does
    /// not fit that try.
    #[test]
    fn a_name_read_in_another_time_zone_fits_no_call() {
        let t = 1_764_000_000;
        let shifted = on_phone("g", t - 3_600 + 1, t + 610);
        let try_an_hour_before = row(t - 3_600, 0, "05321234567");
        assert!(!fits_recording(&shifted, t - 3_600 + 1, &try_an_hour_before));
        let now = t + 86_400;
        let one = std::slice::from_ref(&try_an_hour_before);
        assert!(expendable_recordings(&[&shifted], one, |_| false, now).is_empty());
        // The real call is answered: it does not let the recording go either.
        let real = row(t, 600, "05321234567");
        assert!(expendable_recordings(&[&shifted], &[try_an_hour_before, real], |_| false, now).is_empty());
    }

    /// The cleanup looks only at the recorder's recordings that are over a day old, named by no folder and kept for no
    /// archived call without audio.
    #[test]
    fn the_cleanup_looks_at_old_recordings_no_folder_holds() {
        let day = archive::NO_RECORDING_AFTER.num_seconds();
        let now = 10 * day;
        let old = on_phone("251120_100000", now - 2 * day, now - 2 * day + 30);
        let fresh = on_phone("251129_100000", now - 600, now - 500);
        let archived = on_phone("251120_110000", now - 2 * day + 3_600, now - 2 * day + 3_900);
        let waiting = on_phone("251121_090000", now - day - 7_200, now - day - 7_000);
        let other = file("/sdcard/Recordings/Muhatap/other.wav", 0);
        let unnamed_time = file("/sdcard/Recordings/Muhatap/call_x.wav", 0);
        let files = vec![old.clone(), fresh, archived.clone(), waiting.clone(), other, unnamed_time];
        let named: HashSet<String> = [archived.path.clone()].into();
        let pending = [outgoing(waiting.started.unwrap(), Some(waiting.mtime))];
        let paths = |c: Vec<&RemoteFile>| c.into_iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(cleanup_candidates(&files, &named, &pending, now)), vec![old.path.clone()]);
        assert_eq!(paths(cleanup_candidates(&files, &named, &[], now)), vec![old.path, waiting.path]);
    }

    /// 27.11.2026: two calls had been closed by hand as having no recording while their recordings were on the
    /// phone; 0.2.0-beta.1 took those recordings for no one's and deleted the only copies. Now the closed call keeps
    /// the recording that fits it, and even without that the call log shows an answered call, which keeps it.
    #[test]
    fn a_call_closed_without_audio_keeps_the_recording_that_fits_it() {
        let now = Local.with_ymd_and_hms(2026, 11, 27, 13, 46, 0).unwrap();
        let start = (now - chrono::Duration::days(1) - chrono::Duration::minutes(35)).timestamp();
        let mut meta =
            CallMeta::new("+905550000001", "Ayşe Örnek", Direction::Outgoing, Local.timestamp_opt(start, 0).unwrap());
        meta.duration_sec = Some(400);
        meta.state = ArchiveState::NoRecording;
        let real = on_phone("261126_131118", start + 2, start + 402);
        let files = vec![real.clone()];
        let none = HashSet::new();
        let now = now.timestamp();
        assert!(keeps_its_recording(&meta.state, false));
        assert!(cleanup_candidates(&files, &none, &[CallWindow::of(&meta)], now).is_empty());
        let candidates = cleanup_candidates(&files, &none, &[], now);
        assert_eq!(candidates, vec![&real]);
        let rows = [row(start, 395, "05550000001")];
        assert!(expendable_recordings(&candidates, &rows, |_| false, now).is_empty());
    }

    #[test]
    fn only_a_done_call_or_one_with_audio_lets_its_recording_go() {
        for state in [ArchiveState::Pending, ArchiveState::NoRecording, ArchiveState::Failed("pull failed".into())] {
            assert!(keeps_its_recording(&state, false), "{state:?}");
            assert!(!keeps_its_recording(&state, true), "{state:?}");
        }
        // Done without audio: only the live text was kept, the call was never to be transcribed after it.
        assert!(!keeps_its_recording(&ArchiveState::Done, false));
        assert!(!keeps_its_recording(&ArchiveState::Done, true));
    }

    #[test]
    fn the_cleanup_lists_folders_back_to_the_oldest_recording_on_the_phone() {
        let now = Local.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();
        let usual = now - chrono::Duration::days(PHONE_CLEANUP_DAYS);
        assert_eq!(cleanup_since(&[], now), usual);
        let recent = on_phone("261126_100000", now.timestamp() - 86_400, now.timestamp() - 86_000);
        assert_eq!(cleanup_since(std::slice::from_ref(&recent), now), usual);
        let old_start = (now - chrono::Duration::days(90)).timestamp();
        let old = on_phone("260829_120000", old_start, old_start + 300);
        assert_eq!(cleanup_since(&[recent.clone(), old], now).timestamp(), old_start - 86_400);
        // A file the recorder did not write does not move the listing back.
        let other = file("/sdcard/Recordings/Muhatap/other.wav", 0);
        assert_eq!(cleanup_since(&[recent, other], now), usual);
    }

    /// A swept call's folder carried the phone's clock (40 s ahead here): the attaching match misses its recording,
    /// the keeping match does not. A recording another folder names stays that folder's.
    #[test]
    fn a_call_keeps_a_recording_its_folder_times_miss() {
        let dialled = 1_764_000_000;
        let call =
            CallWindow { started: dialled + 40, answered: None, ended: None, duration: Some(120), incoming: false };
        let rec = on_phone("261124_160000", dialled, dialled + 125);
        let far = on_phone("261124_161000", dialled + 1_000, dialled + 1_100);
        let files = vec![rec.clone(), far];
        let none = HashSet::new();
        assert_eq!(pick_recording(files.clone(), call, &none), None);
        assert_eq!(kept_for(&files, call, &none), vec![&rec]);
        let taken: HashSet<String> = [rec.path.clone()].into();
        assert!(kept_for(&files, call, &taken).is_empty());
    }

    /// A ten-minute call whose times are four minutes off its recording's, either way, still keeps it; by the name or
    /// by the last change when the name was read in another time zone.
    #[test]
    fn a_phone_clock_minutes_off_does_not_lose_a_recording() {
        let none = HashSet::new();
        let t = 1_764_000_000;
        let call = CallWindow { started: t, answered: None, ended: None, duration: Some(600), incoming: false };
        let before = on_phone("before", t - 240, t + 360);
        let after = on_phone("after", t + 840, t + 1_440);
        let zone = on_phone("zone", t + 3_600, t + 605);
        for rec in [before, after, zone] {
            assert_eq!(pick_recording(vec![rec.clone()], call, &none), None, "{}", rec.path);
            assert_eq!(kept_for(std::slice::from_ref(&rec), call, &none), vec![&rec], "{}", rec.path);
        }
        let far = on_phone("far", t + 1_500, t + 1_600);
        assert!(kept_for(std::slice::from_ref(&far), call, &none).is_empty());
    }

    /// The cleanup's reading of real folders: which calls keep the recordings that fit them, which are reported, which
    /// archived copies go. A folder whose `call.json` cannot be read keeps what began near its time; an old folder
    /// near no recording on the phone is not read. Of what is left only the stray recording is looked at, and it
    /// goes only when the call log shows it unanswered.
    #[test]
    fn the_cleanup_reads_which_calls_keep_their_recording() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let now = Local::now();
        let at = |mins: i64| now - chrono::Duration::days(2) + chrono::Duration::minutes(mins);
        let folder_with = |start: DateTime<Local>, n: u32, state: ArchiveState, audio: bool, remote: Option<&str>| {
            let number = format!("+90555000000{n}");
            let folder = CallFolder::locate(data, start, &number);
            folder.ensure_dir().unwrap();
            folder.create(&CallMeta::new(&number, "Ayşe Örnek", Direction::Outgoing, start)).unwrap();
            folder
                .update_meta(|m| {
                    m.state = state.clone();
                    m.phone_recording = remote.map(str::to_string);
                })
                .unwrap();
            if audio {
                std::fs::write(folder.audio(), b"RIFF").unwrap();
            }
            folder
        };
        let no_recording = folder_with(at(0), 1, ArchiveState::NoRecording, false, None);
        let failed = folder_with(at(10), 2, ArchiveState::Failed("pull failed".into()), false, None);
        folder_with(at(20), 3, ArchiveState::Pending, false, None);
        // Live text only: never to be transcribed after the call.
        folder_with(at(30), 4, ArchiveState::Done, false, None);
        let archived_rec = "/sdcard/Recordings/Muhatap/call_x.wav";
        let archived = folder_with(at(40), 5, ArchiveState::Done, true, Some(archived_rec));
        let broken = CallFolder::locate(data, at(50), "+905550000006");
        broken.ensure_dir().unwrap();
        // A hand edit saved with a byte-order mark.
        std::fs::write(broken.path().join("call.json"), "\u{feff}{\"state\":\"no-recording\"}").unwrap();
        let old = now - chrono::Duration::days(90);
        let old_kept = folder_with(old, 7, ArchiveState::NoRecording, false, None);
        folder_with(now - chrono::Duration::days(70), 8, ArchiveState::NoRecording, false, None);
        let s = |t: DateTime<Local>| t.timestamp();
        let old_rec = on_phone("old", s(old) + 3, s(old) + 200);
        let near_broken = on_phone("broken", s(at(50)) + 30, s(at(50)) + 300);
        let stray = on_phone("stray", s(at(-200)), s(at(-200)) + 30);
        let files = vec![named(archived_rec, s(at(40)), s(at(41))), old_rec, near_broken, stray.clone()];

        let folders = archive::list_folders_strict(data, cleanup_since(&files, now)).unwrap();
        assert_eq!(folders.len(), 8);
        let claims = phone_claims(&folders, &files, now);
        assert_eq!(claims.named, HashSet::from([archived_rec.to_string()]));
        assert_eq!(claims.archived.len(), 1);
        assert_eq!((&claims.archived[0].0, claims.archived[0].1.as_str()), (&archived, archived_rec));
        let starts: Vec<i64> = claims.keep.iter().map(|w| w.started).collect();
        assert_eq!(starts, vec![s(old), s(at(0)), s(at(10)), s(at(20)), s(at(50))]);
        let reported: Vec<&Path> = claims.report.iter().map(|r| r.1.as_path()).collect();
        assert_eq!(reported, vec![old_kept.path(), no_recording.path(), failed.path(), broken.path()]);
        assert!(claims.report[3].2.starts_with("call.json cannot be read"), "{}", claims.report[3].2);
        assert!(claims.report[3].2.ends_with(", no audio"), "{}", claims.report[3].2);
        assert!(claims.report[1].2.ends_with(", no audio"), "{}", claims.report[1].2);
        let candidates = cleanup_candidates(&files, &claims.named, &claims.keep, s(now));
        assert_eq!(candidates, vec![&stray]);
        let tried = [row(s(at(-200)), 0, "05550000009")];
        assert_eq!(expendable_recordings(&candidates, &tried, |_| false, s(now)), vec![stray.path.clone()]);
        let talked = [row(s(at(-200)), 25, "05550000009")];
        assert!(expendable_recordings(&candidates, &talked, |_| false, s(now)).is_empty());
    }

    /// A call looked up while the personal list cannot be read gets no folder; the sweep archives it once the list
    /// reads again. Until a sweep after the call has completed, the session counts as not swept: a sweep that ran
    /// during the call (its call-log entry not written yet) does not count.
    #[test]
    fn a_call_left_unjudged_is_swept_again() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        {
            let mut cfg = sh.config.write().unwrap();
            cfg.transcription.enabled = true;
            cfg.transcription.after_call = true;
        }
        sh.swept.store(true, Ordering::SeqCst);
        let list = sh.data_dir().join("personal.csv");
        std::fs::write(&list, "kim\nAyşe Örnek\n").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options().write(true).open(&list).unwrap().set_modified(later).unwrap();
        assert!(sh.lookup("+905550000001").personal_unknown);
        assert!(!sh.swept.load(Ordering::SeqCst));
        assert!(lock(&sh.sweep_held).is_some());

        // No adb at that path; with after-call transcription off the sweep has nothing to do and completes.
        *lock(&sh.device) = Some(Device::new(Adb::new(dir.path().join("no-adb.exe")), "test".into()));
        sh.config.write().unwrap().transcription.after_call = false;
        let run_worker = || {
            lock(&sh.state).pending_calls = 1;
            lock(&sh.pending_retry).0 = Instant::now();
            sh.retry_pending_when_due();
            for _ in 0..1500 {
                if !sh.archive_worker.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for the archive worker");
        };
        // Two sweeps during the call: the first does not count, the second does.
        run_worker();
        assert!(!sh.swept.load(Ordering::SeqCst));
        run_worker();
        assert!(sh.swept.load(Ordering::SeqCst));
        // The call ends: the sweeps that ran during it may have missed it.
        sh.phone_event(PhoneEvent::Idle);
        assert!(!sh.unjudged_call.load(Ordering::SeqCst));
        assert!(!sh.swept.load(Ordering::SeqCst));
        assert!(lock(&sh.sweep_held).is_some());
        run_worker();
        assert!(!sh.swept.load(Ordering::SeqCst));
        run_worker();
        assert!(sh.swept.load(Ordering::SeqCst));
        assert_eq!(*lock(&sh.sweep_held), None);
    }

    /// Phone note 1, and the 7-day sweep reach: a laptop slept over a long weekend (or a holiday) with the recorder
    /// running. The recordings of the answered calls stay on the phone however old they are, swept or not; only the
    /// unanswered tries of the last four days go, as an older one may have lost its own row in the call log.
    #[test]
    fn a_recording_no_call_takes_stays_whatever_its_age() {
        let day = archive::NO_RECORDING_AFTER.num_seconds();
        let now = 30 * day;
        let weekend = on_phone("251122_100000", now - 2 * day, now - 2 * day + 300);
        let weekend_try = on_phone("251122_120000", now - 2 * day + 7_200, now - 2 * day + 7_240);
        let holiday = on_phone("251115_100000", now - 10 * day, now - 10 * day + 300);
        let try_ = on_phone("251115_120000", now - 10 * day + 7_200, now - 10 * day + 7_240);
        let files = vec![weekend.clone(), weekend_try.clone(), holiday.clone(), try_.clone()];
        let candidates = cleanup_candidates(&files, &HashSet::new(), &[], now);
        assert_eq!(candidates.len(), 4);
        let rows = [
            row(now - 2 * day, 290, "05321234567"),
            row(now - 2 * day + 7_200, 0, "05321234567"),
            row(now - 10 * day, 295, "05321234567"),
            row(now - 10 * day + 7_200, 0, "05321234567"),
        ];
        assert_eq!(expendable_recordings(&candidates, &rows, |_| false, now), vec![weekend_try.path]);
    }

    /// Phone note 4: only a call joined midway skips its recording's backlog; a live text that starts late on a call
    /// this session saw begin (a contact added during it) reads from the start.
    #[test]
    fn only_a_call_joined_midway_counts_as_joined() {
        let connected = Local.with_ymd_and_hms(2026, 11, 27, 10, 0, 0).unwrap();
        let minute = chrono::Duration::minutes(1);
        // Rang two minutes after the connection; live started when the caller was added as a contact.
        assert!(!joined_midway(false, connected + minute * 2, Some(connected)));
        // Going on when the phone connected: the tracker's start lies before the connection.
        assert!(joined_midway(false, connected - minute * 20, Some(connected)));
        // Going on without the tracker's note: the card's start is the connection itself.
        assert!(joined_midway(true, connected, Some(connected)));
        assert!(!joined_midway(false, connected, None));
    }

    #[test]
    fn the_sweep_reads_from_the_newest_archived_call_at_most_a_week_back() {
        let now = Local.with_ymd_and_hms(2026, 11, 27, 12, 0, 0).unwrap();
        let margin = chrono::Duration::seconds(archive::SAME_CALL_SECS + 60);
        let week = chrono::Duration::days(archive::SWEEP_MIN_DAYS);
        assert_eq!(sweep_floor(&[], now - week), now - week - margin);
        let listed = |start: DateTime<Local>| archive::Listed {
            folder: CallFolder::at(PathBuf::from("calls")),
            start,
            digits: String::new(),
        };
        let newest = now - chrono::Duration::days(2);
        let folders = [listed(now - chrono::Duration::days(3)), listed(newest)];
        assert_eq!(sweep_floor(&folders, now - week), newest - margin);
        assert_eq!(sweep_floor(&[listed(now - chrono::Duration::days(20))], now - week), now - week - margin);
    }

    /// Phone check 2: until a sweep completes it reads from the floor held at connect, so the calls archived live
    /// since then do not push it past the calls made while the phone was away; never more than a week back.
    #[test]
    fn a_retried_sweep_reads_from_the_floor_held_at_connect() {
        let now = Local.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap();
        let margin = chrono::Duration::seconds(archive::SAME_CALL_SECS + 60);
        let week = chrono::Duration::days(archive::SWEEP_MIN_DAYS);
        let listed = |start: DateTime<Local>| archive::Listed {
            folder: CallFolder::at(PathBuf::from("calls")),
            start,
            digits: String::new(),
        };
        let friday = now - chrono::Duration::days(3);
        let held = sweep_floor(&[listed(friday)], now - week);
        let live = now - chrono::Duration::hours(1);
        let today = [listed(friday), listed(live)];
        assert_eq!(sweep_since(None, &today, now - week), live - margin, "no floor held: a sweep has completed");
        assert_eq!(sweep_since(Some(held), &today, now - week), friday - margin, "the weekend is still read");
        let later = now + chrono::Duration::days(6);
        assert_eq!(sweep_since(Some(held), &today, later - week), later - week - margin);
    }

    /// Phone check 2: a reconnect before a sweep completed keeps the floor held at the first connect, the
    /// pending/hourly worker tries the sweep again, and a completed sweep lets the floor go.
    #[test]
    fn a_sweep_that_did_not_complete_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let done_call = |start: DateTime<Local>| {
            let folder = CallFolder::locate(&data, start, "+905550000001");
            folder.ensure_dir().unwrap();
            folder.create(&CallMeta::new("+905550000001", "Ayşe Örnek", Direction::Incoming, start)).unwrap();
            folder.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        };
        let friday = Local::now() - chrono::Duration::days(3);
        done_call(friday);
        sh.hold_sweep_floor(None);
        let held = *lock(&sh.sweep_held);
        assert!(held.is_some_and(|h| h < friday));
        done_call(Local::now() - chrono::Duration::minutes(10));
        sh.hold_sweep_floor(None);
        assert_eq!(*lock(&sh.sweep_held), held, "the live call does not move the floor");

        // No adb at that path: the sweep cannot read the call log and is tried again at the next run.
        *lock(&sh.device) = Some(Device::new(Adb::new(dir.path().join("no-adb.exe")), "test".into()));
        let run_worker = || {
            lock(&sh.state).pending_calls = 1;
            lock(&sh.pending_retry).0 = Instant::now();
            sh.retry_pending_when_due();
            for _ in 0..1500 {
                if !sh.archive_worker.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for the archive worker");
        };
        run_worker();
        assert!(!sh.swept.load(Ordering::SeqCst));
        assert_eq!(*lock(&sh.sweep_held), held);
        // With after-call transcription off there is nothing to sweep: the retried sweep completes.
        sh.config.write().unwrap().transcription.after_call = false;
        run_worker();
        assert!(sh.swept.load(Ordering::SeqCst));
        assert_eq!(*lock(&sh.sweep_held), None);
    }

    /// Answers each request with one piece and notes how old the job's claim was then; then makes the claim look 25
    /// minutes old, as a window that first waited for back-to-back live calls would.
    struct AgingClaim {
        claim: PathBuf,
        ages: Mutex<Vec<Duration>>,
    }

    impl Transcriber for AgingClaim {
        fn transcribe(&self, _: &[f32], _: &TranscribeOptions) -> Result<Vec<Segment>> {
            let modified = std::fs::metadata(&self.claim)?.modified()?;
            lock(&self.ages).push(SystemTime::now().duration_since(modified).unwrap_or_default());
            let old = SystemTime::now() - Duration::from_secs(25 * 60);
            std::fs::File::options().write(true).open(&self.claim)?.set_modified(old)?;
            Ok(vec![Segment { start: 0.0, end: 1.0, text: " Merhaba".into(), no_speech_prob: None, avg_logprob: None }])
        }

        fn describe(&self) -> String {
            "aging".into()
        }
    }

    /// Phone check 1: the claim is refreshed before every window, so a long call transcribed between live calls
    /// never holds a claim old enough for another worker to take the folder.
    #[test]
    fn every_window_of_a_transcription_starts_with_a_fresh_claim() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let start = Local::now() - chrono::Duration::minutes(30);
        let folder = CallFolder::locate(&sh.data_dir(), start, "+905550000001");
        folder.ensure_dir().unwrap();
        let mut meta = CallMeta::new("+905550000001", "Ayşe Örnek", Direction::Incoming, start);
        folder.create(&meta).unwrap();
        // One channel, three bursts of tone: three utterances, three requests.
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: crate::stt::SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut wav = hound::WavWriter::create(folder.audio(), spec).unwrap();
        let rate = f64::from(crate::stt::SAMPLE_RATE);
        for i in 0..(8.0 * rate) as usize {
            let t = i as f64 / rate;
            let speech = [(1.0, 2.0), (3.5, 4.5), (6.0, 7.0)].iter().any(|&(a, b)| t >= a && t < b);
            let s = if speech { 8000.0 * (t * 2.0 * 440.0 * std::f64::consts::PI).sin() } else { 0.0 };
            wav.write_sample(s as i16).unwrap();
        }
        wav.finalize().unwrap();
        let claim = folder.claim().unwrap().unwrap();
        // The claim's file name is private to the archive; checked here so a rename fails loudly.
        let claim_file = folder.file(".claim");
        assert!(claim_file.exists());
        let engine = Arc::new(AgingClaim { claim: claim_file, ages: Mutex::new(Vec::new()) });
        *lock(&sh.engine) = Some(engine.clone() as Arc<dyn Transcriber>);

        let done = sh.ensure_text(&folder, &mut meta, &claim, None);
        assert!(matches!(done, Ok(Processed::Done { .. })));
        let ages = lock(&engine.ages).clone();
        assert!(ages.len() >= 2, "{ages:?}");
        assert!(ages.iter().all(|age| *age < Duration::from_secs(60)), "{ages:?}");
    }

    #[test]
    fn the_recorder_runs_only_while_calls_are_transcribed() {
        let mut cfg = Config::default();
        cfg.transcription.enabled = true;
        cfg.transcription.live = true;
        cfg.transcription.after_call = false;
        assert!(records(&cfg));
        cfg.transcription.live = false;
        assert!(!records(&cfg), "neither live nor after the call");
        cfg.transcription.after_call = true;
        assert!(records(&cfg));
        cfg.transcription.enabled = false;
        assert!(!records(&cfg));
    }

    #[test]
    fn a_call_state_reported_before_ready_is_kept_for_the_watcher() {
        let (tx, events) = crossbeam_channel::unbounded();
        let (_wake_tx, wake) = crossbeam_channel::unbounded();
        for event in [
            PhoneEvent::Connected("phone".into()),
            PhoneEvent::Info("starting".into()),
            PhoneEvent::Offhook(String::new()),
            PhoneEvent::Ready,
        ] {
            tx.send(event).unwrap();
        }
        match wait_ready(&events, &wake, || false) {
            Ok(Startup::Ready(early)) => assert_eq!(early, Some(PhoneEvent::Offhook(String::new()))),
            Ok(Startup::End(_)) => panic!("ended before READY"),
            Err(e) => panic!("{e}"),
        }
        // Without a state before READY, nothing is kept.
        tx.send(PhoneEvent::Ready).unwrap();
        assert!(matches!(wait_ready(&events, &wake, || false), Ok(Startup::Ready(None))));
    }

    #[test]
    fn unnamed_recording_is_the_oldest_one_after_the_call_start_within_the_call_window() {
        let files = vec![file("old", 900), file("a", 1_100), file("b", 1_300), file("late", 5_000)];
        let none = HashSet::new();
        let call = |duration: Option<i64>| CallWindow { duration, ..outgoing(1_000, None) };
        // Started at 1000 s, talked 60 s: "old" predates the call, "late" is a different call.
        assert_eq!(pick_recording(files.clone(), call(Some(60)), &none).unwrap().path, "a");
        assert_eq!(pick_recording(files.clone(), call(None), &none).unwrap().path, "a");
        // The first recording after the start may be 5 s older than the start (clock slack).
        assert_eq!(pick_recording(vec![file("x", 996)], call(Some(10)), &none).unwrap().path, "x");
        // The call has no recording of its own: do not take the next call's.
        assert!(pick_recording(vec![file("late", 5_000)], call(Some(60)), &none).is_none());
        // Without a known duration the window is open.
        assert_eq!(pick_recording(vec![file("late", 5_000)], call(None), &none).unwrap().path, "late");
    }

    #[test]
    fn recording_is_matched_by_the_time_in_its_name() {
        let none = HashSet::new();
        // Two calls back to back: the first one's file was merged (changed) after the second one began.
        let files = vec![named("first", 1_000, 1_130), named("second", 1_120, 1_300)];
        assert_eq!(pick_recording(files.clone(), outgoing(1_000, Some(1_110)), &none).unwrap().path, "first");
        assert_eq!(pick_recording(files.clone(), outgoing(1_119, Some(1_290)), &none).unwrap().path, "second");
        // An incoming call is recorded from the answer, not from the first ring.
        let incoming = CallWindow { answered: Some(1_140), incoming: true, ..outgoing(1_100, Some(1_300)) };
        let files = vec![named("earlier", 1_101, 1_105), named("answered", 1_141, 1_305)];
        assert_eq!(pick_recording(files.clone(), incoming, &none).unwrap().path, "answered");
        // Without the answer time the nearest start within the ring allowance is taken.
        let unanswered = CallWindow { answered: None, ended: None, ..incoming };
        assert_eq!(pick_recording(vec![named("rang", 1_170, 1_400)], unanswered, &none).unwrap().path, "rang");
        assert!(pick_recording(vec![named("next", 1_100 + 91, 1_400)], unanswered, &none).is_none());
        // Never a recording that began after the call ended.
        assert!(pick_recording(vec![named("after", 1_020, 1_100)], outgoing(1_000, Some(1_010)), &none).is_none());
    }

    #[test]
    fn one_recording_never_goes_to_two_calls() {
        let files = vec![named("/r/call_1.wav", 1_000, 1_100)];
        let taken: HashSet<String> = ["/r/call_1.wav".to_string()].into();
        assert!(pick_recording(files.clone(), outgoing(1_002, Some(1_090)), &taken).is_none());
        assert!(pick_recording(files, outgoing(1_002, Some(1_090)), &HashSet::new()).is_some());
    }

    #[test]
    fn a_call_joined_midway_takes_the_recording_that_spans_it() {
        let none = HashSet::new();
        // Connected at 1300 during a call recorded since 1000, which ended at 1600.
        let files = vec![named("before", 400, 700), named("this", 1_000, 1_610)];
        assert_eq!(pick_recording(files, outgoing(1_300, Some(1_600)), &none).unwrap().path, "this");
        // A previous call's recording that ended long before this call's end is not it.
        assert!(pick_recording(vec![named("previous", 1_000, 1_310)], outgoing(1_300, Some(1_600)), &none).is_none());
    }

    #[test]
    fn engine_failures_are_tried_again_but_unreadable_recordings_are_not() {
        assert!(engine_failure(
            "transcribing the recording: transcribing utterance at 3.0 s: posting audio to whisper-server: timeout"
        ));
        assert!(engine_failure("transcribing the recording: speech engine stopped: connection refused"));
        assert!(engine_failure("x.wav: expected 16 kHz 16-bit PCM, got 48000 Hz 16-bit Int"));
        assert!(!engine_failure(
            "transcribing the recording: speech engine response failed: whisper-server returned 500"
        ));
        assert!(!engine_failure("reading the recording: x.wav: expected 1 or 2 channels, got 4"));
        assert!(!engine_failure("no recording"));
    }

    #[test]
    fn pending_and_failed_texts_are_plain_language() {
        let gone = anyhow::Error::new(TranscribeError::Gone("connection refused".into())).context("transcribing");
        assert!(retry_text(UiLanguage::Tr, &gone).contains("konuşma motoru"));
        assert!(!retry_text(UiLanguage::Tr, &gone).contains("refused"));
        let phone = anyhow!("listing the recordings on the phone: device offline");
        assert_eq!(retry_text(UiLanguage::Tr, &phone), text(UiLanguage::Tr, Text::TranscriptPending));
        assert!(failed_text(UiLanguage::Tr).starts_with(text(UiLanguage::Tr, Text::TranscriptFailed)));
        assert!(failed_text(UiLanguage::En).contains("log"));
    }

    #[test]
    fn call_window_comes_from_the_call_json() {
        let t = Local.with_ymd_and_hms(2026, 11, 25, 14, 5, 0).unwrap();
        let mut meta = CallMeta::new("+905550000001", "Ayşe Örnek", Direction::Incoming, t);
        meta.answer = Some((t + chrono::TimeDelta::seconds(12)).to_rfc3339());
        meta.duration_sec = Some(40);
        let start = t.timestamp();
        assert_eq!(
            CallWindow::of(&meta),
            CallWindow { started: start, answered: Some(start + 12), ended: None, duration: Some(40), incoming: true }
        );
    }

    #[test]
    fn a_call_joined_midway_takes_the_call_trackers_note() {
        let now = Local.with_ymd_and_hms(2026, 11, 26, 15, 0, 0).unwrap();
        let minutes = chrono::TimeDelta::minutes;
        let noted = CurrentCall {
            incoming: true,
            started: now - minutes(3),
            answered: Some(now - minutes(2)),
            number: "+905321234567".into(),
        };
        assert_eq!(
            joined_call_from(Some(noted.clone()), String::new(), now),
            JoinedCall {
                number: "+905321234567".into(),
                direction: Some(Direction::Incoming),
                started: now - minutes(3),
                answered_at: Some(now - minutes(2)),
            }
        );
        // Without a note only the watcher's number is known, which is usually none.
        assert_eq!(
            joined_call_from(None, String::new(), now),
            JoinedCall { number: String::new(), direction: None, started: now, answered_at: None }
        );
        // A note without a number: the watcher's number fills in.
        let blank = CurrentCall { number: String::new(), ..noted.clone() };
        assert_eq!(joined_call_from(Some(blank), "+905329876543".into(), now).number, "+905329876543");
        // A note from hours ago is a leftover, not this call.
        let stale = CurrentCall { started: now - chrono::TimeDelta::hours(7), ..noted };
        assert_eq!(joined_call_from(Some(stale), String::new(), now).direction, None);
    }

    #[test]
    fn transcript_header_lists_the_call() {
        let t = Local.with_ymd_and_hms(2026, 11, 25, 14, 5, 0).unwrap();
        let mut meta = CallMeta::new("+905321234567", "Ali", Direction::Outgoing, t);
        meta.duration_sec = Some(42);
        let text = transcript_text(&meta, "[00:01] Ben: Merhaba");
        assert_eq!(
            text,
            "Number: +905321234567\nName: Ali\nStarted: 2026-11-25 14:05\nDirection: outgoing\nDuration: 42 s\n\n[00:01] Ben: Merhaba"
        );
    }

    /// Drives the list commands through a real core on a temp data folder, without a phone.
    #[test]
    fn list_commands_update_the_snapshot_detail_and_notice() {
        use crate::core::Core;
        use crate::leads::{ManualCall, Patch};
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        std::fs::create_dir_all(&paths.default_data_dir).unwrap();
        std::fs::write(
            paths.default_data_dir.join("contacts.csv"),
            "phone,name,status,next_step\n+905321110001,Selin Kaya,new,\n",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        cfg.profile.statuses.clear();
        // A config from before the date column became the default: no date column.
        cfg.contacts.next_step_date.clear();
        let core = Core::start(cfg, paths, Arc::new(|| {}));
        let state = core.state();
        let wait = |ok: &dyn Fn(&AppState) -> bool| {
            for _ in 0..400 {
                if ok(&lock(&state)) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {:?}", lock(&state).list_notice);
        };
        let notice = |seq: u64, ok: bool, done: Option<ListOp>| {
            move |s: &AppState| s.list_notice.as_ref().is_some_and(|n| n.seq == seq && n.ok == ok && n.done == done)
        };
        // 4.18: the files are read on the core thread after start, not before the first frame.
        wait(&|s| !s.loading);
        assert_eq!(lock(&state).list.rows.len(), 1);
        // Status is mapped, the date column is not.
        assert!(lock(&state).list.has_status && !lock(&state).list.has_date);
        let key = lock(&state).list.rows[0].key.clone();
        assert_eq!(key, "tel:+905321110001");

        core.send(Command::LoadDetail { key: key.clone() });
        wait(&|s| s.detail.as_ref().is_some_and(|d| d.detail.is_some()));
        let rev = lock(&state).detail.as_ref().unwrap().revision;
        // Loading the key that is already open reloads it: the revision grows.
        core.send(Command::LoadDetail { key: key.clone() });
        wait(&|s| s.detail.as_ref().is_some_and(|d| d.revision > rev));

        core.send(Command::UpdateContact {
            key: key.clone(),
            patch: Patch { status: Some("talked".into()), ..Default::default() },
        });
        wait(&notice(1, true, Some(ListOp::Update)));
        assert_eq!(lock(&state).list.rows[0].summary.status, "talked");
        assert_eq!(lock(&state).list.statuses, [("talked".to_string(), 1)]);
        let detail = lock(&state).detail.clone().unwrap();
        assert_eq!(detail.detail.as_ref().unwrap().contact.status, "talked");
        assert!(detail.revision > rev + 1, "a write reloads the open detail");

        core.send(Command::AddNote { key: key.clone(), text: "likes the garden".into() });
        wait(&notice(2, true, Some(ListOp::Note)));
        assert_eq!(lock(&state).detail.as_ref().unwrap().detail.as_ref().unwrap().notes.len(), 1);

        let call = ManualCall { reached: true, outcome: "visit".into(), ..Default::default() };
        core.send(Command::LogCall { key: key.clone(), call });
        wait(&notice(3, true, Some(ListOp::Call)));
        assert_eq!(lock(&state).detail.as_ref().unwrap().detail.as_ref().unwrap().calls.len(), 1);

        // The date column is not mapped: the call is logged, but the notice says the contact was not written.
        let call = ManualCall { reached: true, next_call: "2026-12-05".into(), ..Default::default() };
        core.send(Command::LogCall { key: key.clone(), call });
        wait(&notice(4, false, Some(ListOp::Call)));
        let text = lock(&state).list_notice.clone().unwrap().text;
        assert!(text.starts_with("Arama kaydedildi ama kişiye yazılamadı: "), "{text}");
        assert!(text.ends_with(super::super::machine::text(UiLanguage::Tr, Text::ColumnNotMapped)), "{text}");
        assert_eq!(lock(&state).detail.as_ref().unwrap().detail.as_ref().unwrap().calls.len(), 2);

        // A bad date writes nothing at all: an error notice without `done`.
        let call = ManualCall { next_call: "soon".into(), ..Default::default() };
        core.send(Command::LogCall { key: key.clone(), call });
        wait(&notice(5, false, None));
        assert_eq!(lock(&state).detail.as_ref().unwrap().detail.as_ref().unwrap().calls.len(), 2);

        core.send(Command::AddListContact {
            number: "0532 222 33 44".into(),
            name: "Deniz Arslan".into(),
            interest: String::new(),
            note: String::new(),
        });
        wait(&notice(6, true, Some(ListOp::Add)));
        assert_eq!(lock(&state).list.rows.len(), 2);
        // The tab is told which row to select: the new contact.
        let added = lock(&state).list_notice.clone().unwrap().select.expect("the added contact is selected");
        assert!(lock(&state).list.rows.iter().any(|r| r.key == added && r.summary.name == "Deniz Arslan"));
        // The same number again: nothing is written, so no `done` (the form stays).
        core.send(Command::AddListContact {
            number: "+90 532 222 33 44".into(),
            name: "Again".into(),
            interest: String::new(),
            note: String::new(),
        });
        wait(&notice(7, true, None));
        assert_eq!(lock(&state).list.rows.len(), 2);
        assert_eq!(lock(&state).list_notice.clone().unwrap().select, Some(added), "the contact the number belongs to");

        // No phone: dialling is refused with a notice in the user's language, and a key that matches nothing is an
        // error notice.
        core.send(Command::DialContact { key: key.clone() });
        wait(&|s| s.list_notice.as_ref().is_some_and(|n| n.seq == 8 && !n.ok && n.done.is_none()));
        let refused = super::super::machine::text(UiLanguage::Tr, Text::DialNoPhone);
        assert_eq!(lock(&state).list_notice.clone().unwrap().text, refused);
        core.send(Command::AddNote { key: "nobody".into(), text: "x".into() });
        wait(&notice(9, false, None));
        core.send(Command::AddNote { key: "tel:+905550000000".into(), text: "x".into() });
        wait(&notice(10, false, None));
        assert!(lock(&state).list_notice.clone().unwrap().text.contains("Liste değişti"));

        // A wrong call record is corrected in place, then removed; a stale copy is reported, not guessed.
        core.send(Command::LoadDetail { key: key.clone() });
        let calls = |s: &AppState| s.detail.as_ref().and_then(|d| d.detail.as_ref()).map(|d| d.calls.clone());
        wait(&|s: &AppState| calls(s).is_some_and(|c| c.len() == 2));
        let old = calls(&lock(&state)).unwrap()[0].clone();
        let fix = CallFix { outcome: Some("Sonra ara".into()), ..Default::default() };
        core.send(Command::FixCall { key: key.clone(), old: Box::new(old.clone()), fix: fix.clone() });
        wait(&notice(11, true, Some(ListOp::Fix)));
        let now = calls(&lock(&state)).unwrap();
        assert_eq!((now.len(), now[0].outcome.as_str()), (2, "Sonra ara"));
        core.send(Command::FixCall { key: key.clone(), old: Box::new(old), fix });
        wait(&notice(12, false, None));
        let stale = super::super::machine::text(UiLanguage::Tr, Text::CallChanged);
        assert!(lock(&state).list_notice.clone().unwrap().text.ends_with(stale));
        let delete = CallFix { delete: true, ..Default::default() };
        core.send(Command::FixCall { key: key.clone(), old: Box::new(now[0].clone()), fix: delete });
        wait(&notice(13, true, Some(ListOp::Fix)));
        assert_eq!(calls(&lock(&state)).unwrap().len(), 1);

        // Edited outside the app: the mtime check rebuilds the list and reloads the open detail.
        let before = lock(&state).list.revision;
        let detail_before = lock(&state).detail.as_ref().unwrap().revision;
        let path = dir.path().join("local").join("data").join("contacts.csv");
        let mut text = std::fs::read_to_string(&path).unwrap().replace(",talked,", ",visit,");
        text.push_str("+905333330003,Ece Aydin,new,\n");
        std::fs::write(&path, text).unwrap();
        // Make sure the time differs even on a coarse file system clock.
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(30)).unwrap();
        drop(file);
        wait(&|s| s.list.rows.len() == 3 && s.list.revision > before);
        wait(&|s| s.detail.as_ref().is_some_and(|d| d.revision > detail_before));
        let shown = lock(&state).detail.clone().unwrap();
        assert_eq!(shown.detail.as_ref().unwrap().contact.status, "visit");
    }

    /// The list tab numbers its commands, and the notice each one ends with carries that number: a slow write is
    /// never settled by another command's notice.
    #[test]
    fn a_numbered_list_command_is_answered_with_its_id() {
        use crate::core::Core;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        std::fs::create_dir_all(&paths.default_data_dir).unwrap();
        let file = paths.default_data_dir.join("contacts.csv");
        std::fs::write(file, "phone,name,status\n+905550000001,Ayşe Örnek,yeni\n").unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        let core = Core::start(cfg, paths, Arc::new(|| {}));
        let state = core.state();
        let answer = |seq: u64| {
            for _ in 0..400 {
                if let Some(n) = lock(&state).list_notice.clone().filter(|n| n.seq == seq) {
                    return n;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {:?}", lock(&state).list_notice);
        };
        for _ in 0..400 {
            if !lock(&state).loading {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let key = lock(&state).list.rows[0].key.clone();
        let note = Command::AddNote { key: key.clone(), text: "fiyat sordu".into() };
        core.send(Command::List { id: 41, cmd: Box::new(note) });
        let n = answer(1);
        assert_eq!((n.id, n.ok, n.done), (41, true, Some(ListOp::Note)));
        // A refusal answers its command too.
        core.send(Command::List { id: 42, cmd: Box::new(Command::DialContact { key }) });
        let n = answer(2);
        assert_eq!((n.id, n.ok, n.done), (42, false, None));
        // A command sent without an id: 0.
        core.send(Command::AddNote { key: "nobody".into(), text: "x".into() });
        assert_eq!(answer(3).id, 0);
    }

    /// 4.19: every activity key the core uses has a Turkish and an English text.
    #[test]
    fn a_failed_contacts_read_keeps_the_last_rows() {
        // 0.10: a read that fails for a moment (Excel holding the file) must not empty the list.
        use crate::core::Core;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        std::fs::create_dir_all(&paths.default_data_dir).unwrap();
        let file = paths.default_data_dir.join("contacts.csv");
        std::fs::write(
            &file,
            "phone,name,status,next_step
+905550000001,Ayşe Örnek,yeni,
",
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        let core = Core::start(cfg, paths, Arc::new(|| {}));
        let state = core.state();
        let wait = |ok: &dyn Fn(&AppState) -> bool| {
            for _ in 0..800 {
                if ok(&lock(&state)) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out: {:?}", lock(&state).list.error);
        };
        wait(&|s| !s.loading && s.list.rows.len() == 1 && s.list.error.is_none());
        let before = lock(&state).list.revision;
        // The file cannot be read any more: here a folder takes its place.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        wait(&|s| s.list.error.is_some());
        let list = lock(&state).list.clone();
        assert!(list.revision > before, "the tab sees a new snapshot");
        assert_eq!(list.rows.len(), 1, "the last good rows stay on screen");
        assert_eq!(list.rows[0].summary.name, "Ayşe Örnek");
        assert!(list.statuses.contains(&("yeni".to_string(), 1)), "{:?}", list.statuses);
    }

    #[test]
    fn every_activity_key_has_both_languages() {
        let re = regex::Regex::new(r#""(act\.[a-z_]+)""#).unwrap();
        for src in [include_str!("machine.rs"), include_str!("runtime.rs")] {
            for cap in re.captures_iter(src) {
                let key = &cap[1];
                let (tr, en) = (i18n::t(UiLanguage::Tr, key), i18n::t(UiLanguage::En, key));
                assert!(tr != key && en != key, "missing i18n key {key}");
            }
        }
        let line = Activity::who("act.note_saved", "0555 000 00 01", "Ayşe Örnek");
        assert_eq!(line.render(i18n::t(UiLanguage::Tr, line.key), true), "Not kaydedildi: 0555 000 00 01 Ayşe Örnek");
        let logged = line.render(i18n::t(UiLanguage::En, line.key), false);
        assert_eq!(logged, "Note saved: 0555 000 00 01", "no name in the log");
    }

    /// 4.10: a settings save made from an older copy keeps what changed elsewhere (a hand edit, the remembered
    /// phone) and applies what the user changed.
    #[test]
    fn a_settings_save_merges_with_what_changed_elsewhere() {
        let base = Config::default();
        let mut core = base.clone();
        core.phone.last_device = Some("192.168.1.5:5555".into());
        core.ui_language = UiLanguage::En;
        let mut ui = base.clone();
        ui.default_country_code = "49".into();
        let merged = merge_config(&base, &core, &ui);
        assert_eq!(merged.phone.last_device.as_deref(), Some("192.168.1.5:5555"));
        assert_eq!(merged.ui_language, UiLanguage::En);
        assert_eq!(merged.default_country_code, "49");
        // Changed on both sides: the newer (theirs) wins.
        ui.ui_language = UiLanguage::Tr;
        let mut both = core.clone();
        both.ui_language = UiLanguage::Tr;
        assert_eq!(merge_config(&core, &core, &both).ui_language, UiLanguage::Tr);
    }

    /// 4.10 through a real core: a hand edit of config.toml is applied, and a later settings save from the UI's
    /// older copy does not revert it.
    #[test]
    fn a_hand_edit_of_config_toml_is_applied_and_survives_a_settings_save() {
        use crate::core::Core;
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        std::fs::create_dir_all(dir.path().join("cfg")).unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        cfg.save(&paths.config_file).unwrap();
        let core = Core::start(cfg.clone(), paths.clone(), Arc::new(|| {}));
        let state = core.state();
        let wait = |ok: &dyn Fn(&AppState) -> bool| {
            for _ in 0..600 {
                if ok(&lock(&state)) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out");
        };
        wait(&|s| !s.loading);
        let text = std::fs::read_to_string(&paths.config_file).unwrap();
        let edited = if text.contains("ui_language") {
            text.replace("ui_language = \"tr\"", "ui_language = \"en\"")
        } else {
            format!("ui_language = \"en\"\n{text}")
        };
        std::fs::write(&paths.config_file, edited).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&paths.config_file).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(30)).unwrap();
        drop(file);
        wait(&|s| s.config.config.ui_language == UiLanguage::En);
        // The settings screen still holds the copy from before the edit and changes something else.
        let mut from_ui = cfg;
        from_ui.default_country_code = "49".into();
        core.send(Command::ApplyConfig(Box::new(from_ui)));
        wait(&|s| s.config.config.default_country_code == "49");
        assert_eq!(lock(&state).config.config.ui_language, UiLanguage::En);
        let on_disk = Config::load(&paths.config_file).unwrap();
        assert_eq!((on_disk.ui_language, on_disk.default_country_code.as_str()), (UiLanguage::En, "49"));
    }

    /// 1.10: a demo call never writes the user's calls.csv, contacts or archive.
    #[test]
    fn a_demo_call_writes_nothing_to_the_data_folder() {
        use crate::core::{Core, SimulatedCall};
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        let data = paths.default_data_dir.clone();
        std::fs::create_dir_all(&data).unwrap();
        let contacts = "phone,name\n+905550000001,Ayşe Örnek\n";
        std::fs::write(data.join("contacts.csv"), contacts).unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        let core = Core::start(cfg, paths, Arc::new(|| {}));
        let state = core.state();
        let wait = |what: &str, ok: &dyn Fn(&AppState) -> bool| {
            for _ in 0..1500 {
                if ok(&lock(&state)) {
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for {what}");
        };
        wait("loading", &|s| !s.loading);
        let call = SimulatedCall { number: "+905550000001".into(), outgoing: true, answered: false, audio: None };
        core.send(Command::Simulate(call));
        wait("the demo card", &|s| s.cards.iter().any(|c| c.demo));
        let id = lock(&state).cards[0].id;
        core.send(Command::SaveNote { card: id, outcome: "x".into(), note: "demo".into(), next_call: String::new() });
        let add = Command::AddContact { card: id, name: "Deneme".into(), interest: String::new(), note: String::new() };
        core.send(add);
        wait("the demo to end", &|s| !s.demo_running);
        wait("the note", &|s| s.cards.iter().any(|c| c.note_saved));
        core.send(Command::CloseCard { card: id });
        wait("the card to go", &|s| s.cards.is_empty());
        // The list keeps the day's old-lead picks there (`quota.json`); the demo itself adds nothing.
        let names: Vec<String> = std::fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != crate::leads::QUOTA_FILE)
            .collect();
        assert_eq!(names, ["contacts.csv"], "only the contacts file, unchanged");
        assert_eq!(std::fs::read_to_string(data.join("contacts.csv")).unwrap(), contacts);
    }

    /// A core without threads over a temporary data folder (phone off), its data files open.
    fn quiet_core(dir: &Path) -> Arc<Shared> {
        let paths = Paths::under(dir.join("cfg"), dir.join("local"));
        std::fs::create_dir_all(&paths.default_data_dir).unwrap();
        let mut cfg = Config::default();
        cfg.phone.enabled = false;
        let (wake, _) = unbounded();
        let sh = Shared::new(cfg, paths, Arc::new(|| {}), wake);
        sh.init_deps();
        sh
    }

    /// core-store.2 / phone-stt.0: a number marked personal after its call ended (the mark comes after the card's
    /// undo time, while the after-call job already runs) stops that job and any pending folder of the number: nothing
    /// is pulled or transcribed, the texts made so far go and the folder is closed. While the list cannot be read
    /// nothing goes ahead and nothing is deleted.
    #[test]
    fn a_number_marked_personal_after_the_call_is_not_transcribed() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let start = Local::now() - chrono::Duration::minutes(5);
        let folder_of = |number: &str, start: DateTime<Local>| {
            let folder = CallFolder::locate(&data, start, number);
            folder.ensure_dir().unwrap();
            folder.create(&CallMeta::new(number, "Ayşe Örnek", Direction::Incoming, start)).unwrap();
            folder.write_text(LIVE_FILE, "[00:01] Ben: alo").unwrap();
            folder.write_text(TRANSCRIPT_FILE, "yarım").unwrap();
            folder
        };
        let folder = folder_of("+905550000001", start);
        lock(&sh.deps).personal.as_mut().unwrap().add("0555 000 00 01", "Ayşe Örnek").unwrap();
        assert!(matches!(sh.process_folder(&folder), Err(Failure::Personal)));
        assert!(!folder.has(LIVE_FILE) && !folder.has(TRANSCRIPT_FILE));
        assert_eq!(folder.read_meta().unwrap().state, ArchiveState::Done);
        assert!(archive::list_pending(&data, Local::now()).is_empty(), "no worker takes it again");

        // Marking a card whose job already finished deletes the texts in its folder at once.
        let done = folder_of("+905550000003", start - chrono::Duration::minutes(10));
        lock(&sh.archives).insert(7, done.clone());
        sh.forget_personal_call(7, None);
        assert!(!done.has(LIVE_FILE) && !done.has(TRANSCRIPT_FILE));

        // The list cannot be read (no number column): fail closed, the folder waits with its files.
        let other = folder_of("+905550000002", start + chrono::Duration::minutes(2));
        let list = data.join("personal.csv");
        std::fs::write(&list, "kim\nAyşe Örnek\n").unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options().write(true).open(&list).unwrap().set_modified(later).unwrap();
        assert!(matches!(sh.process_folder(&other), Err(Failure::Retry(_))));
        assert!(other.has(LIVE_FILE) && other.has(TRANSCRIPT_FILE));
        assert_eq!(other.read_meta().unwrap().state, ArchiveState::Pending);
    }

    /// core-store.1, core note 2: the row of a card closed without a note waits in calls.pending.csv while calls.csv
    /// is held open by Excel, survives a quit, and is written once the file is free; the activity list says so with
    /// the plain reason in the meantime.
    #[cfg(windows)]
    #[test]
    fn a_call_row_calls_csv_did_not_take_is_written_later() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let calls = sh.data_dir().join("calls.csv");
        let pending = sh.data_dir().join("calls.pending.csv");
        let header = "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\n";
        std::fs::write(&calls, header).unwrap();
        let mut m = CallMachine::new(MachineConfig::default());
        m.handle(Event::Ringing { number: "+905550000001".into(), lookup: Lookup::default() }, Local::now());
        let card = m.cards()[0].clone();

        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&calls).unwrap();
        sh.log_unsaved(&card);
        assert_eq!(lock(&sh.unsaved).waiting, 1);
        assert!(lock(&sh.unsaved).rows.is_empty(), "the row is on disk, not only in memory");
        let tr = UiLanguage::Tr;
        let why = waiting_reason(tr, Text::FileBusy, Some("calls.csv"));
        assert!(why.starts_with("calls.csv: ") && why.ends_with(text(tr, Text::FileBusy)), "{why}");
        let line = Activity::detail("act.calls_waiting", why.clone());
        let shown = line.render(i18n::t(tr, line.key), true);
        assert!(lock(&sh.state).activity.iter().any(|l| l.ends_with(&shown)), "{:?}", lock(&sh.state).activity);
        let warning = lock(&sh.state).data_warning.clone().unwrap_or_default();
        assert!(warning.contains(text(tr, Text::CallsWaiting)) && warning.contains(&why), "{warning}");
        sh.retry_unsaved_when_due();
        assert_eq!(lock(&sh.unsaved).waiting, 1, "not due yet");

        // Muhatap quits while Excel still holds the file: the row stays in calls.pending.csv for the next start.
        sh.shutdown();
        drop(sh);
        assert!(pending.exists());
        drop(held);
        let sh = quiet_core(dir.path());
        assert!(!pending.exists());
        let rows = CallLog::open(&sh.data_dir()).records_since("").unwrap();
        assert_eq!(rows.iter().map(|r| r.number.as_str()).collect::<Vec<_>>(), ["+905550000001"]);
        assert!(lock(&sh.state).data_warning.is_none());
    }

    /// core-store.6, ui-docs.2: failures reach the user in plain words of the interface language, in the form the
    /// card reads back; the technical chain stays in the log.
    #[test]
    fn save_and_list_failures_are_plain_words() {
        use crate::store::encoding::{TextEncoding, encode};
        let (tr, en) = (UiLanguage::Tr, UiLanguage::En);
        let os = std::io::Error::from_raw_os_error(32);
        let busy = anyhow::Error::new(FileBusy { path: PathBuf::from("data/contacts.csv"), source: os });
        let busy = busy.context("updating the contact");
        for lang in [tr, en] {
            let shown = save_failed_text(lang, &busy);
            assert_eq!(shown, format!("{} (contacts.csv)", SaveFailure::FileBusy.message(lang)));
            assert_eq!(super::super::save_failure(&shown), Some(SaveFailure::FileBusy));
        }
        assert_eq!(list_error_text(tr, &LeadsError::Other(busy)), text(tr, Text::FileBusy));
        let held =
            anyhow::Error::new(LockError::Busy { path: PathBuf::from("contacts.csv.lock"), holder: "1@PC".into() });
        assert_eq!(list_error_text(tr, &LeadsError::Other(held)), text(tr, Text::FileLocked));
        let ansi = encode("☎", TextEncoding::Windows1254).unwrap_err().context("writing contacts.csv");
        assert_eq!(save_failed_text(tr, &ansi), SaveFailure::CannotEncode.message(tr));
        let broken =
            anyhow::Error::new(HeaderBroken { path: PathBuf::from("calls.csv"), missing: vec!["name".into()] });
        assert_eq!(save_failed_text(en, &broken), SaveFailure::CallsHeaderBroken.message(en));
        assert!(matches!(reason_in_message(&broken.to_string()), Some(Text::CallsHeaderBroken)), "{broken}");

        // Unknown chains and the rules' English refusals never reach the Turkish interface.
        let raw = anyhow!("opening contacts.csv: Access is denied. (os error 5)");
        assert_eq!(save_failed_text(tr, &raw), text(tr, Text::SaveFailed));
        assert_eq!(list_error_text(tr, &LeadsError::Other(raw)), text(tr, Text::SomethingWrong));
        let refused = LeadsError::Refused("the status column is not mapped in the config; cannot set it".into());
        assert_eq!(list_error_text(tr, &refused), text(tr, Text::ColumnNotMapped));
        let refused = LeadsError::Refused("the file has 3 columns but the row has 4".into());
        assert_eq!(list_error_text(tr, &refused), text(tr, Text::SomethingWrong));
        assert!(list_error_text(en, &refused).contains("3 columns"));
        assert_eq!(list_error_text(tr, &LeadsError::NotFound(STALE_KEY.into())), text(tr, Text::ListChanged));
        // A contact update the leads reported as text.
        let why = "contacts.csv is open in another program (Excel?); close it and save again: (os error 32)";
        assert_eq!(contact_reason_text(tr, why), text(tr, Text::FileBusy));
        assert_eq!(contact_reason_text(tr, "the status column is not mapped"), text(tr, Text::ColumnNotMapped));
        assert_eq!(contact_reason_text(tr, "row 4 could not be updated"), text(tr, Text::SomethingWrong));
    }

    /// core note 3: the refusals the user can act on are plain sentences in both languages, never the log hint: an
    /// outcome that needs a date, a column the settings name but the file lacks, several rows matching the contact.
    #[test]
    fn refusals_the_user_can_act_on_are_plain_words() {
        let needs_date =
            LeadsError::Refused("the outcome \"Sonra ara\" needs a next date: give --next-date YYYY-MM-DD".into());
        let no_column = LeadsError::Refused("updating: data/kişiler.csv has no \"durum\" column".into());
        let many = LeadsError::Other(
            anyhow!("2 rows match Phone(\"+905550000001\"), refusing to update more than one: line 2 (Ayşe), line 3")
                .context("updating the contact"),
        );
        for lang in [UiLanguage::Tr, UiLanguage::En] {
            assert_eq!(list_error_text(lang, &needs_date), text(lang, Text::NeedsDate));
            assert_eq!(list_error_text(lang, &no_column), text(lang, Text::ColumnNotInFile));
            assert_eq!(list_error_text(lang, &many), text(lang, Text::ManyRowsMatch));
        }
        let why = "contacts.csv has no \"sonraki arama\" column";
        assert_eq!(contact_reason_text(UiLanguage::Tr, why), text(UiLanguage::Tr, Text::ColumnNotInFile));
    }

    /// A data folder with `calls.csv` as Muhatap writes it and `lines` waiting in `calls.pending.csv`.
    fn calls_with_pending(data: &Path, lines: &[&str]) {
        let header = "time,number,name,direction,duration_sec,reached,outcome,note,next_call,archive,channel\n";
        std::fs::write(data.join("calls.csv"), header).unwrap();
        let rows: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(data.join("calls.pending.csv"), format!("{header}{rows}")).unwrap();
    }

    /// core note 2: rows an earlier run left waiting (it quit, crashed or lost power while calls.csv was held) are
    /// written when the core starts, and the pending file goes.
    #[test]
    fn waiting_call_rows_are_written_at_start_up() {
        let dir = tempfile::tempdir().unwrap();
        let data = quiet_core(dir.path()).data_dir();
        calls_with_pending(
            &data,
            &[
                "2026-11-01 10:00,+905550000001,Ayşe Örnek,incoming,,false,,,,,",
                "2026-11-01 11:00,+905550000002,,incoming,,false,,,,,",
            ],
        );
        let sh = quiet_core(dir.path());
        let rows = CallLog::open(&data).records_since("").unwrap();
        assert_eq!(rows.iter().map(|r| r.number.as_str()).collect::<Vec<_>>(), ["+905550000001", "+905550000002"]);
        assert!(!data.join("calls.pending.csv").exists());
        assert_eq!(lock(&sh.unsaved).waiting, 0);
        assert!(lock(&sh.state).data_warning.is_none());
    }

    /// Round 4 R1: while another program holds calls.pending.csv open (Excel showing what waits), the row of a card
    /// closed without a note still reaches calls.csv when that one is free, not only memory, and the waiting
    /// warning names calls.pending.csv as the file to close. A quit meanwhile loses nothing.
    #[cfg(windows)]
    #[test]
    fn a_call_row_reaches_calls_csv_while_the_pending_file_is_held() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir().unwrap();
        let data = quiet_core(dir.path()).data_dir();
        calls_with_pending(&data, &["2026-11-01 10:00,+905550000002,,incoming,,false,,,,,"]);
        let pending = data.join("calls.pending.csv");
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&pending).unwrap();
        let sh = quiet_core(dir.path());
        let mut m = CallMachine::new(MachineConfig::default());
        m.handle(Event::Ringing { number: "+905550000001".into(), lookup: Lookup::default() }, Local::now());
        let card = m.cards()[0].clone();
        sh.log_unsaved(&card);
        assert!(lock(&sh.unsaved).rows.is_empty(), "the row is on disk, not only in memory");
        assert_eq!(lock(&sh.unsaved).waiting, 1);
        let numbers = || -> Vec<String> {
            CallLog::open(&data).records_since("").unwrap().into_iter().map(|r| r.number).collect()
        };
        assert_eq!(numbers(), ["+905550000001"]);
        let tr = UiLanguage::Tr;
        let warning = lock(&sh.state).data_warning.clone().unwrap_or_default();
        let why = waiting_reason(tr, Text::FileBusy, Some("calls.pending.csv"));
        assert!(warning.contains(text(tr, Text::CallsWaiting)) && warning.contains(&why), "{warning}");

        sh.shutdown();
        drop(sh);
        drop(held);
        let sh = quiet_core(dir.path());
        assert_eq!(numbers(), ["+905550000001", "+905550000002"]);
        assert!(!pending.exists());
        assert!(lock(&sh.state).data_warning.is_none());
    }

    /// core notes 1 and 2: a row calls.csv can never take as it is (its header lost a needed column) goes to
    /// calls.unsaved.csv with the plain reason and holds back no other row; the activity list and the data warning say
    /// so, and the warning goes once the user deleted that file.
    #[test]
    fn a_call_row_calls_csv_can_never_take_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let broken = "time,number,name,direction,duration_sec,reached,outcome,note\n";
        std::fs::write(data.join("calls.csv"), broken).unwrap();
        let mut m = CallMachine::new(MachineConfig::default());
        m.handle(Event::Ringing { number: "+905550000001".into(), lookup: Lookup::default() }, Local::now());
        let card = m.cards()[0].clone();
        sh.log_unsaved(&card);
        sh.log_unsaved(&card);
        let tr = UiLanguage::Tr;
        let unsaved = std::fs::read_to_string(data.join("calls.unsaved.csv")).unwrap();
        let lines: Vec<&str> = unsaved.lines().collect();
        assert!(lines[0].starts_with("\u{feff}time,number,") && lines[0].ends_with(",channel,reason"), "{unsaved}");
        assert_eq!(lines.len(), 3, "both rows set aside, neither waits: {unsaved}");
        assert!(lines[1].contains("+905550000001") && lines[1].contains(text(tr, Text::CallsHeaderBroken)));
        assert!(!data.join("calls.pending.csv").exists());
        assert_eq!(std::fs::read_to_string(data.join("calls.csv")).unwrap(), broken);
        let line = Activity::detail("act.call_set_aside", text(tr, Text::CallsHeaderBroken));
        let shown = line.render(i18n::t(tr, line.key), true);
        assert!(lock(&sh.state).activity.iter().any(|l| l.ends_with(&shown)), "{:?}", lock(&sh.state).activity);
        let warning = lock(&sh.state).data_warning.clone().unwrap_or_default();
        assert!(warning.contains(text(tr, Text::CallsSetAside)) && !warning.contains(text(tr, Text::CallsWaiting)));

        std::fs::remove_file(data.join("calls.unsaved.csv")).unwrap();
        lock(&sh.unsaved).retry_at = Some(Instant::now());
        sh.retry_unsaved_when_due();
        assert!(lock(&sh.state).data_warning.is_none());
    }

    /// A pending call folder of `number` whose `call.wav` was pulled; `on_phone`: the phone still has its copy.
    fn pulled_folder(data: &Path, number: &str, start: DateTime<Local>, on_phone: bool) -> CallFolder {
        let folder = CallFolder::locate(data, start, number);
        folder.ensure_dir().unwrap();
        folder.create(&CallMeta::new(number, "Ayşe Örnek", Direction::Incoming, start)).unwrap();
        std::fs::write(folder.audio(), b"RIFF").unwrap();
        folder
            .update_meta(|m| {
                m.phone_recording = Some("/sdcard/Recordings/Muhatap/call_261125_100000.wav".into());
                m.on_phone = on_phone;
            })
            .unwrap();
        folder
    }

    /// core note 4: a personal call's archived audio goes while the phone still has its copy, and stays when it is
    /// the only one left; a finished call marked from its card follows the same rule.
    #[test]
    fn a_personal_call_keeps_its_recording_only_where_the_phone_put_it() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let start = Local::now() - chrono::Duration::minutes(30);
        lock(&sh.deps).personal.as_mut().unwrap().add("0555 000 00 01", "Ayşe Örnek").unwrap();

        let on_phone = pulled_folder(&data, "+905550000001", start, true);
        assert!(matches!(sh.process_folder(&on_phone), Err(Failure::Personal)));
        assert!(!on_phone.has_audio(), "the phone keeps the recording, the archive gets none");
        let only = pulled_folder(&data, "+905550000001", start + chrono::Duration::minutes(1), false);
        assert!(matches!(sh.process_folder(&only), Err(Failure::Personal)));
        assert!(only.has_audio(), "the phone's copy is gone: this one is kept");
        assert_eq!(only.read_meta().unwrap().state, ArchiveState::Done);

        let done = pulled_folder(&data, "+905550000002", start + chrono::Duration::minutes(2), true);
        done.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        lock(&sh.archives).insert(9, done.clone());
        sh.forget_personal_call(9, None);
        assert!(!done.has_audio());
        let last = pulled_folder(&data, "+905550000003", start + chrono::Duration::minutes(3), false);
        last.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        sh.forget_personal_call(10, Some(last.path().to_path_buf()));
        assert!(last.has_audio());
    }

    /// A recording the pending worker pulls later (the after-call job was postponed) still reaches the card linked
    /// to its folder, which may wait on screen for its note; a folder no card is linked to tells no card.
    #[test]
    fn a_recording_pulled_later_reaches_its_card() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let start = Local::now() - chrono::Duration::minutes(30);
        lock(&sh.machine).handle(Event::Ringing { number: "+905550000001".into(), lookup: Lookup::default() }, start);
        let card = lock(&sh.machine).cards()[0].id;
        let recording = |sh: &Arc<Shared>| lock(&sh.machine).cards()[0].recording.clone();

        let other = pulled_folder(&data, "+905550000002", start - chrono::Duration::minutes(5), false);
        other.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        assert!(matches!(sh.process_folder(&other), Ok(Processed::AlreadyDone { .. })));
        assert_eq!(recording(&sh), None);

        let folder = pulled_folder(&data, "+905550000001", start, false);
        folder.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        lock(&sh.archives).insert(card, folder.clone());
        assert!(matches!(sh.process_folder(&folder), Ok(Processed::AlreadyDone { .. })));
        assert_eq!(recording(&sh), Some(folder.audio()));
    }

    /// core note 4, core checks 3 and 4: the phone's copy is deleted only once the call is known not to be personal:
    /// never while the folder is pending or the number is personal. Whenever the phone keeps its copy `on_phone`
    /// stays set, so a personal mark later still deletes `call.wav`, which is then not the only copy.
    #[test]
    fn the_phone_copy_goes_only_after_the_last_personal_check() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        // No adb at that path: a delete the core does ask for fails (adb gone, the phone unplugged).
        let device = Device::new(Adb::new(dir.path().join("no-adb.exe")), "test".into());
        let start = Local::now() - chrono::Duration::minutes(30);
        let remote = "/sdcard/Recordings/Muhatap/call_261125_100000.wav";
        let on_phone = |f: &CallFolder| f.read_meta().unwrap().on_phone;

        let pending = pulled_folder(&data, "+905550000001", start, true);
        sh.remove_from_phone(&device, &pending, remote, 4);
        assert!(on_phone(&pending), "not yet known not to be personal");

        let personal = pulled_folder(&data, "+905550000002", start + chrono::Duration::minutes(1), true);
        personal.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        lock(&sh.deps).personal.as_mut().unwrap().add("0555 000 00 02", "").unwrap();
        sh.remove_from_phone(&device, &personal, remote, 4);
        assert!(
            on_phone(&personal) && !personal.has_audio(),
            "the phone keeps it, call.wav goes as for any personal call"
        );

        let done = pulled_folder(&data, "+905550000003", start + chrono::Duration::minutes(2), true);
        done.update_meta(|m| m.state = ArchiveState::Done).unwrap();
        sh.remove_from_phone(&device, &done, remote, 5);
        assert!(on_phone(&done), "call.wav does not hold the phone file's size");
        sh.remove_from_phone(&device, &done, remote, 4);
        assert!(on_phone(&done), "the delete failed: the phone still has its copy");
        assert!(done.has_audio(), "the archive keeps the audio");
        lock(&sh.deps).personal.as_mut().unwrap().add("0555 000 00 03", "").unwrap();
        sh.forget_personal_call(11, Some(done.path().to_path_buf()));
        assert!(!done.has_audio(), "marked personal later: the phone's copy is still there, so call.wav goes");
    }

    /// A phone whose adb is a batch file in `folder` (its own path finds the folder's files): it adds each command it
    /// gets to `adb.txt` and copies `call.json` as it is at that moment to `seen.json`. Every command succeeds.
    #[cfg(windows)]
    fn recording_phone(folder: &CallFolder) -> Device {
        let stub = folder.file("adb.cmd");
        let script = "@echo off\r\necho %*>>\"%~dp0adb.txt\"\r\ncopy /y \"%~dp0call.json\" \"%~dp0seen.json\" >nul\r\n";
        std::fs::write(&stub, script).unwrap();
        Device::new(Adb::new(stub), "test".into())
    }

    /// core check 5: through the job's last steps the phone is asked once to delete the copy pulled in this run, after
    /// the call was marked done (and `on_phone` cleared), and never for a personal call: that recording stays on the
    /// phone only.
    #[cfg(windows)]
    #[test]
    fn the_job_deletes_the_phone_copy_once_done_and_never_for_a_personal_call() {
        let dir = tempfile::tempdir().unwrap();
        let sh = quiet_core(dir.path());
        let data = sh.data_dir();
        let start = Local::now() - chrono::Duration::minutes(30);
        let remote = "/sdcard/Recordings/Muhatap/call_261125_100000.wav";
        let finish = |folder: &CallFolder| {
            // A transcript from an earlier run: no speech engine is needed.
            folder.write_text(TRANSCRIPT_FILE, "Ayşe Örnek\n\n[00:01] Ben: alo").unwrap();
            *lock(&sh.device) = Some(recording_phone(folder));
            let claim = folder.claim().unwrap().unwrap();
            let mut meta = folder.read_meta().unwrap();
            sh.finish_claimed(folder, &mut meta, &claim, None, Some((remote.to_string(), 4)))
        };

        let done = pulled_folder(&data, "+905550000001", start, true);
        assert!(matches!(finish(&done), Ok(Processed::Done { .. })));
        let asked = std::fs::read_to_string(done.file("adb.txt")).unwrap();
        assert_eq!(asked.lines().count(), 1, "{asked}");
        assert!(asked.contains(&format!("rm -f '{remote}'")), "{asked}");
        let seen: CallMeta = serde_json::from_str(&std::fs::read_to_string(done.file("seen.json")).unwrap()).unwrap();
        assert_eq!((seen.state, seen.on_phone), (ArchiveState::Done, false), "asked only once done");
        assert!(!done.read_meta().unwrap().on_phone && done.has_audio());

        lock(&sh.deps).personal.as_mut().unwrap().add("0555 000 00 02", "").unwrap();
        let personal = pulled_folder(&data, "+905550000002", start + chrono::Duration::minutes(1), true);
        assert!(matches!(finish(&personal), Err(Failure::Personal)));
        assert!(!personal.has("adb.txt"), "the phone is not asked");
        let meta = personal.read_meta().unwrap();
        assert_eq!((meta.state, meta.on_phone, personal.has_audio()), (ArchiveState::Done, true, false));
    }
}
