//! One connected phone: deploys the dex, runs the watcher and recorder, reads call log, contacts and recordings.
//!
//! On-phone processes (`<tag>` = the first 8 hex digits of the embedded dex's SHA-256, so a newer Muhatap replaces
//! the helpers an older one left running; see [`Device::ensure_helpers`]):
//! - `muhatap_watcher_<host>_<tag>` — `CallWatcher`, foreground, its stdout is our event stream; dies with the adb
//!   stream. The host tag lets two computers use one phone without killing each other's watcher.
//! - `muhatap_recorder_<tag>` — `CallRecorder`, detached (`setsid nohup`), one per phone. Writes
//!   `/sdcard/Recordings/Muhatap/call_<yyMMdd_HHmmss>.up.raw|.down.raw` (16 kHz s16le mono; up = user, down = other
//!   side) while a call is active, then merges them into `call_<…>.wav` (stereo, L = user, R = other) and deletes
//!   the raws. The name's time is the phone's local time when the call's audio began.
//! - `muhatap_calls_<tag>` — `CallWatcher track`, detached, one per phone. Keeps the call that is going on in
//!   [`CALL_FILE`] (direction, start, answer, number), for a watcher that starts in the middle of a call and so learns
//!   only the state (see [`Device::current_call`]).
//!
//! The recorder records every call while it runs, so it runs only while a computer transcribes calls
//! ([`Device::ensure_helpers`]). A computer that transcribes says so on the phone with a marker file
//! ([`RECORDING_MARKER_PREFIX`]`<host>`); a computer with transcription off stops the recorder at an idle check
//! unless another computer's watcher is listed and that computer has its marker. A listed watcher alone does not
//! keep it: with transcription off on both computers, both would keep it for the other and the phone would record
//! every call that nothing takes. Muhatap stops the detached helpers at once when
//! it quits and when the phone is turned off in Settings ([`Device::stop_helpers`]), even when another computer's
//! watcher is listed: a computer that went to sleep leaves its watcher listed for hours, and the recorder must not
//! keep recording personal calls for it. A computer that really is connected starts them again at its next idle
//! check, the recorder only when it transcribes. Every shell command here touches only Muhatap's own processes
//! (`muhatap_*`) and files ([`RECORDINGS_DIR`], `/data/local/tmp/muhatap*`), and does nothing when they are missing.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Child;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeZone};
use crossbeam_channel::Receiver;
use regex::Regex;
use sha2::{Digest, Sha256};

use super::error::MIN_SDK;
use super::protocol::parse_line;
use super::{Adb, PhoneError, PhoneEvent};
use crate::config::DialMode;
use crate::stt::live::{AudioSource, ChannelChunk};

/// The phone side, built by `phone/build.sh`.
pub const PHONE_DEX: &[u8] = include_bytes!("../../phone/muhatap.dex");
pub const REMOTE_DEX: &str = "/data/local/tmp/muhatap.dex";
pub const RECORDINGS_DIR: &str = "/sdcard/Recordings/Muhatap";

/// Process names without the version tag; an older Muhatap used these exact names.
const RECORDER_BASE: &str = "muhatap_recorder";
const RECORDER_LOG: &str = "/data/local/tmp/muhatap_recorder.log";
const TRACKER_BASE: &str = "muhatap_calls";
const TRACKER_LOG: &str = "/data/local/tmp/muhatap_calls.log";
/// Followed by a host tag (the one in that computer's watcher name), the file a computer that transcribes calls
/// keeps on the phone, so that another computer with transcription off leaves the shared recorder running for it
/// ([`helpers_to_replace`]). Written and removed by [`Device::ensure_helpers`], removed by [`Device::stop_helpers`].
const RECORDING_MARKER_PREFIX: &str = "/data/local/tmp/muhatap_rec_";
/// Followed by a host tag, the file a computer that transcribes calls touches with its recording marker at every check
/// ([`Device::ensure_helpers`]) and leaves on the phone when it quits: it may still need a recording after that (a call
/// waiting for its audio, or one its sweep will find). Another computer's phone cleanup reads it
/// ([`Device::other_recording_hosts`]).
const HOST_MARKER_PREFIX: &str = "/data/local/tmp/muhatap_host_";
/// Another computer's marker counts this long after it was last touched: twice as long as any computer's sweep reaches
/// back. A computer retired, renamed or switched off without quitting Muhatap is then no longer waited for.
pub const OTHER_HOST_FRESH_SECS: i64 = 14 * 86_400;
/// The last line of the marker listing ([`Device::other_recording_hosts`]): without it the phone did not run the
/// listing (the connection's own error text comes back as output).
const MARKERS_LISTED: &str = "muhatap_markers_listed";
/// Makes galleries and the media index skip the recordings (`/sdcard/Recordings` is a standard audio collection, so
/// other apps could otherwise read every call).
const NOMEDIA: &str = "/sdcard/Recordings/Muhatap/.nomedia";
/// How long each command of [`Device::stop_helpers`] may take: it also runs while Muhatap quits, and the app waits
/// only a few seconds for its threads.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
/// A recording counts as finished when its size did not change over this long.
const SETTLE_WAIT: Duration = Duration::from_secs(2);
/// The call tracker's note of the call going on (format in `phone/CallWatcher.java`); absent while the phone is idle.
pub const CALL_FILE: &str = "/data/local/tmp/muhatap_call";
/// Country code used until [`Device::with_country_code`] sets the configured one.
const DEFAULT_CC: &str = "90";
/// A recording counts as "being written now" when its raw file changed at most this many seconds ago.
const ACTIVE_RECORDING_SECS: i64 = 15;
/// After [`Device::ensure_helpers`] deferred its work at an idle, it is tried again this long later: by then the
/// recorder has merged the call's raw files (it looks at the audio mode every second), so the phone no longer looks
/// busy. Without the retry an unticked transcription left the recorder running until the next connection.
pub const HELPERS_RETRY_AFTER: Duration = Duration::from_secs(ACTIVE_RECORDING_SECS as u64 + 5);
/// The call log is written a moment after a call ends: wait this long before each look, up to this many looks.
const CALL_LOG_DELAY: Duration = Duration::from_millis(1500);
const CALL_LOG_ATTEMPTS: u32 = 4;
/// Entries starting up to this long before `since` still count (clock differences between phone and PC).
const CALL_LOG_SLACK_SECS: i64 = 60;
/// An entry that started at most this long before the call's start (on the phone's clock) is taken at once. An older
/// one in the slack is taken only at the last look: it may be an earlier call to the same number (a redial a few
/// seconds after an unanswered call) while this call's entry is not written yet.
const CALL_LOG_CLOSE_SECS: i64 = 10;
/// [`Device::call_log_since`] cannot know the phone's clock before its query: it reads this much further back and
/// drops what began before `since` once the rows are on the computer's clock.
const CALL_LOG_SKEW_MARGIN_SECS: i64 = 86_400;
const CONTACTS_TIMEOUT: Duration = Duration::from_secs(120);
const WATCHER_NAME_PREFIX: &str = "muhatap_watcher_";
const MAX_HOST_TAG_LEN: usize = 12;
/// Consecutive successful polls without new audio, while the raw file is still there, after which the live source
/// gives up (the recorder stopped writing). A vanished raw file ends the source at once; failed reads never count.
const MAX_EMPTY_POLLS: u32 = 30;
const AUDIO_POLL: Duration = Duration::from_secs(1);
/// A live recording whose name time is this much before the call's start belongs to an earlier call.
const RECORDING_START_TOLERANCE_SECS: i64 = 5;
/// Bytes of one raw channel per second (16 kHz s16le mono).
const RAW_BYTES_PER_SEC: u64 = 32_000;
/// The live text of a call joined midway reads at most this much of what its recording already holds: it would
/// otherwise queue minutes of old speech ahead of what is said now. A live text that starts late on a call this
/// computer saw begin (a contact added during the call) reads from the start, since in live-only mode its text is the
/// call's only transcript.
const LIVE_BACKLOG_BYTES: u64 = 20 * RAW_BYTES_PER_SEC;
/// One read of a growing recording takes at most this much per channel (four minutes of audio), so a long backlog
/// comes in several polls: 38 MB per channel after 20 minutes is more than one exec-out carries on a slow link in
/// its time limit, and a read that fails is sent again every second.
const LIVE_READ_MAX_BYTES: u64 = 240 * RAW_BYTES_PER_SEC;

/// First 8 hex digits of the embedded dex's SHA-256: part of the helpers' process names.
pub static DEX_TAG: LazyLock<String> = LazyLock::new(|| hex::encode(Sha256::digest(PHONE_DEX))[..8].to_string());

/// State of a detached helper on the phone (the recorder or the call tracker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderStatus {
    AlreadyRunning,
    Started,
    Failed(String),
    /// Not started: this computer does not transcribe calls, so it would take none of the recordings. One that
    /// another computer started keeps running while that computer's watcher is listed and it says it records
    /// ([`RECORDING_MARKER_PREFIX`]).
    Off,
}

/// The call going on, as the call tracker noted it when the call began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentCall {
    pub incoming: bool,
    /// First ring, or dialling.
    pub started: DateTime<Local>,
    /// Incoming calls: when it was answered.
    pub answered: Option<DateTime<Local>>,
    /// As the phone reported it; empty when unknown.
    pub number: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    /// Last change in Unix seconds of the computer's clock (the phone's clock difference is taken out when the
    /// listing tells it).
    pub mtime: i64,
    /// When the recording began, from its name (`call_<yyMMdd_HHmmss>`, the phone's local time), in Unix seconds of
    /// the computer's clock (the phone's clock difference is taken out); `None` for another name.
    pub started: Option<i64>,
}

/// What [`Device::ensure_helpers`] found and did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperReport {
    pub recorder: RecorderStatus,
    pub tracker: RecorderStatus,
    /// Helpers of another Muhatap version were stopped and replaced.
    pub replaced: bool,
    /// Helpers of another version run, but a call is going on: they stay until the phone is idle.
    pub deferred: bool,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub adb: Adb,
    pub serial: String,
    /// Sanitised computer name, used in the watcher's process name.
    pub host_tag: String,
    /// Country calling code used to match call-log numbers (`Config::default_country_code`).
    pub country_code: String,
}

impl Device {
    pub fn new(adb: Adb, serial: String) -> Self {
        let computer = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default();
        Self { adb, serial, host_tag: sanitize_host_tag(&computer), country_code: DEFAULT_CC.to_string() }
    }

    /// Sets the country calling code used to match call-log numbers.
    pub fn with_country_code(mut self, cc: &str) -> Self {
        self.country_code = cc.to_string();
        self
    }

    /// This computer's watcher without the version tag.
    fn watcher_base(&self) -> String {
        format!("{WATCHER_NAME_PREFIX}{}", self.host_tag)
    }

    fn watcher_name(&self) -> String {
        format!("{}_{}", self.watcher_base(), *DEX_TAG)
    }

    /// The file that says this computer transcribes calls ([`RECORDING_MARKER_PREFIX`]).
    fn recording_marker(&self) -> String {
        format!("{RECORDING_MARKER_PREFIX}{}", self.host_tag)
    }

    /// The file that says this computer transcribes from this phone, also after it quits ([`HOST_MARKER_PREFIX`]).
    fn host_marker(&self) -> String {
        format!("{HOST_MARKER_PREFIX}{}", self.host_tag)
    }

    fn shell(&self, cmd: &str) -> Result<String> {
        self.adb.shell(&self.serial, cmd)
    }

    /// Like [`Self::shell`] with a shorter time limit.
    fn shell_within(&self, cmd: &str, timeout: Duration) -> Result<String> {
        self.adb.run(&["-s", &self.serial, "shell", cmd], timeout)
    }

    /// Android release and API level (`ro.build.version.*`). Muhatap's helper needs API [`MIN_SDK`] (Android 12).
    pub fn check_android(&self) -> Result<(), PhoneError> {
        let out = self
            .shell("getprop ro.build.version.sdk; getprop ro.build.version.release")
            .map_err(|e| PhoneError::AdbFailed { detail: format!("{e:#}") })?;
        let mut lines = out.lines().map(str::trim);
        let sdk = lines.next().and_then(|l| l.parse::<u32>().ok());
        let release = lines.next().unwrap_or("?").to_string();
        log::info!("phone: Android {release} (API {})", sdk.map_or_else(|| "?".into(), |s| s.to_string()));
        match sdk {
            Some(sdk) if sdk < MIN_SDK => Err(PhoneError::AndroidTooOld { release, sdk }),
            _ => Ok(()),
        }
    }

    /// Muhatap's processes on the phone as `(pid, name)`, from `ps -A -o PID,ARGS`.
    fn helper_processes(&self) -> Result<Vec<(u32, String)>> {
        Ok(parse_helper_processes(&self.shell("ps -A -o PID,ARGS")?))
    }

    /// Whether a call is going on: the call tracker's note exists, or a raw recording grew in the last 15 s.
    fn phone_busy(&self) -> Result<bool> {
        let cmd = format!("[ -f {CALL_FILE} ] && echo call; {}", recording_probe("up.raw"));
        let out = self.shell(&cmd)?;
        Ok(out.lines().any(|l| l.trim() == "call") || parse_current_recording(&out, now_secs(), None).is_some())
    }

    /// Makes sure this version's recorder and call tracker run. Helpers of another version (an older Muhatap, or the
    /// unversioned names of v0.1) are stopped first, and with `restart` (the first connection after Muhatap starts)
    /// this version's too, so leftovers of an earlier run are replaced by fresh ones. Nothing is stopped while a call
    /// is going on: killing the recorder then would lose that call's recording, so the helpers stay
    /// ([`HelperReport::deferred`]) and a later call to this function, at the next idle, replaces them. Also puts
    /// `.nomedia` into the recordings folder.
    ///
    /// `record`: this computer transcribes calls. It then leaves its marker on the phone ([`RECORDING_MARKER_PREFIX`])
    /// and removes it otherwise, even when the work is deferred. Without `record` the recorder is not started
    /// ([`RecorderStatus::Off`]), and it is stopped unless another computer's watcher is listed and that computer has
    /// its marker, so the phone does not fill up with recordings nothing takes. Such a computer records, and both
    /// check at the same idle, so the recorder stays for it ([`helpers_to_replace`]).
    pub fn ensure_helpers(&self, restart: bool, record: bool) -> Result<HelperReport> {
        self.ensure_dex()?;
        if let Err(e) = self.shell(&format!("mkdir -p {RECORDINGS_DIR} && [ -e {NOMEDIA} ] || touch {NOMEDIA}")) {
            log::warn!("creating {NOMEDIA}: {e:#}");
        }
        let marker = self.recording_marker();
        let mark = if record { format!("touch {marker} {}", self.host_marker()) } else { format!("rm -f {marker}") };
        let out = self.shell(&format!("{mark}; ps -A -o PID,ARGS; ls -1d {RECORDING_MARKER_PREFIX}* 2>/dev/null"))?;
        let procs = parse_helper_processes(&out);
        let recording = parse_recording_markers(&out);
        if record && !recording.contains(&self.host_tag) {
            log::warn!("the phone did not keep {marker}; a computer with transcription off may stop the recorder");
        }
        let names = [helper_name(RECORDER_BASE), helper_name(TRACKER_BASE)];
        let helper = |n: &str| is_helper(n, RECORDER_BASE) || is_helper(n, TRACKER_BASE);
        let other_version = procs.iter().any(|(_, n)| helper(n) && !names.iter().any(|m| m == n));
        let stale = helpers_to_replace(&procs, &recording, restart, record, &self.watcher_base());
        let mut report = HelperReport {
            recorder: RecorderStatus::AlreadyRunning,
            tracker: RecorderStatus::AlreadyRunning,
            replaced: false,
            deferred: false,
        };
        if !stale.is_empty() {
            if self.phone_busy()? {
                log::info!("phone helpers are to be replaced, but a call is going on; they stay until it is over");
                report.deferred = true;
                return Ok(report);
            }
            log::info!("stopping phone helpers {stale:?} (another version: {other_version})");
            self.kill_pids(&stale)?;
            report.replaced = other_version;
        }
        let running = |name: &str| procs.iter().any(|(pid, n)| n == name && !stale.contains(pid));
        report.recorder = if !record {
            RecorderStatus::Off
        } else if running(&names[0]) {
            RecorderStatus::AlreadyRunning
        } else {
            self.start_detached(&names[0], "CallRecorder", RECORDER_LOG, "The recorder did not start on the phone")?
        };
        report.tracker = if running(&names[1]) {
            RecorderStatus::AlreadyRunning
        } else {
            let failed = "The call tracker did not start on the phone";
            self.start_detached(&names[1], "CallWatcher track", TRACKER_LOG, failed)?
        };
        Ok(report)
    }

    /// Stops Muhatap's helpers on the phone: the recorder, the call tracker and this computer's watcher (of every
    /// version), and removes the call tracker's note and this computer's recording marker
    /// ([`RECORDING_MARKER_PREFIX`]). The recordings stay, and so does this computer's host marker
    /// ([`HOST_MARKER_PREFIX`]). The shared recorder and tracker stop even while another
    /// computer's watcher is listed ([`helpers_to_stop`]); that computer's watcher and marker stay. Harmless when
    /// nothing runs. Each of its two phone commands may take [`STOP_TIMEOUT`], as it also runs while Muhatap quits.
    pub fn stop_helpers(&self) -> Result<()> {
        let procs = parse_helper_processes(&self.shell_within("ps -A -o PID,ARGS", STOP_TIMEOUT)?);
        let pids: Vec<String> = helpers_to_stop(&procs, &self.watcher_base()).iter().map(u32::to_string).collect();
        let kill = if pids.is_empty() { String::new() } else { format!("kill {}; ", pids.join(" ")) };
        self.shell_within(&format!("{kill}rm -f {CALL_FILE} {}", self.recording_marker()), STOP_TIMEOUT)?;
        log::info!("phone helpers stopped ({} processes)", pids.len());
        Ok(())
    }

    fn kill_pids(&self, pids: &[u32]) -> Result<()> {
        if !pids.is_empty() {
            let list: Vec<String> = pids.iter().map(u32::to_string).collect();
            self.shell(&format!("kill {}", list.join(" ")))?;
        }
        Ok(())
    }

    /// Dials `number` on the phone: `am start -a android.intent.action.<CALL|DIAL> -d tel:<number>`. `Dial` opens the
    /// dialler with the number filled in (the user presses the call key), `Call` places the call at once.
    pub fn dial(&self, number: &str, mode: DialMode) -> Result<()> {
        let cmd = dial_command(number, mode)?;
        let out = self.shell(&cmd)?;
        if out.contains("Error") || out.contains("Exception") {
            bail!("the phone refused to dial: {}", out.trim());
        }
        Ok(())
    }

    /// Opens a WhatsApp chat on the phone by its WhatsApp ID (`<digits>@lid`, see
    /// [`crate::phone::number::whatsapp_ids`]). No link opens such a chat, but WhatsApp's own chat screen
    /// (`com.whatsapp.Conversation`, the one its chat shortcuts start) takes the ID. WhatsApp Business is used when it
    /// is installed, as a chat that began from an ad is with a business account. The screen is woken, so the chat is in
    /// front once the phone is unlocked. Returns the app's package.
    pub fn open_whatsapp_chat(&self, jid: &str) -> Result<&'static str> {
        let cmd = whatsapp_chat_command("com.whatsapp", jid)?;
        let installed = self.shell("pm list packages --user 0 com.whatsapp 2>/dev/null")?;
        let package = whatsapp_package(&installed).ok_or_else(|| anyhow!("WhatsApp is not installed on the phone"))?;
        let cmd = if package == "com.whatsapp" { cmd } else { whatsapp_chat_command(package, jid)? };
        let out = self.shell(&cmd)?;
        if out.contains("Error") || out.contains("Exception") {
            bail!("the phone did not open the WhatsApp chat: {}", out.trim());
        }
        Ok(package)
    }

    /// Process ids of the phone's processes named `name`. `pidof` first; if the (long) name is not found that way,
    /// the process list is searched, because the kernel truncates the short process name to 15 characters.
    fn pids_of(&self, name: &str) -> Result<Vec<u32>> {
        let pids = parse_pids(&self.shell(&format!("pidof {name}"))?);
        if !pids.is_empty() {
            return Ok(pids);
        }
        Ok(parse_ps_pids(&self.shell("ps -A -o PID,ARGS")?, name))
    }

    /// Pushes [`PHONE_DEX`] when the phone's copy differs in size or SHA-256 (`sha256sum` on the phone).
    pub fn ensure_dex(&self) -> Result<()> {
        let local_hash = hex::encode(Sha256::digest(PHONE_DEX));
        let remote = self.shell(&format!("sha256sum {REMOTE_DEX} 2>/dev/null"))?;
        if remote.split_whitespace().next().is_some_and(|h| h.eq_ignore_ascii_case(&local_hash)) {
            return Ok(());
        }
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let temp = std::env::temp_dir().join(format!("muhatap-{}-{nanos}.dex", std::process::id()));
        std::fs::write(&temp, PHONE_DEX).context("Could not prepare the phone helper for sending")?;
        let pushed = self.adb.push(&self.serial, &temp, REMOTE_DEX);
        let _ = std::fs::remove_file(&temp);
        pushed.context("Could not install the phone helper on the phone")
    }

    /// Kills this host's stale watcher, starts a new one and returns its process plus a channel of events.
    /// A reader thread parses lines with [`super::protocol::parse_line`]; on EOF it sends
    /// `PhoneEvent::Disconnected` and ends.
    ///
    /// The channel starts with `PhoneEvent::Connected(serial)`. Lines the protocol does not know (for example a Java
    /// stack trace from the phone) are forwarded as `PhoneEvent::Info`.
    ///
    /// The event of a closed stream carries the local adb's last message (for example a version conflict).
    pub fn start_watcher(&self) -> Result<(Child, Receiver<PhoneEvent>)> {
        self.ensure_dex()?;
        let base = self.watcher_base();
        let old: Vec<u32> =
            self.helper_processes()?.into_iter().filter(|(_, n)| is_helper(n, &base)).map(|(pid, _)| pid).collect();
        self.kill_pids(&old)?;
        let name = self.watcher_name();
        let cmd = format!("CLASSPATH={REMOTE_DEX} exec app_process / --nice-name={name} CallWatcher 2>&1");
        let mut child = self.adb.spawn_shell(&self.serial, &cmd)?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("The phone connection gave no output stream"))?;
        let last_error = Arc::new(Mutex::new(String::new()));
        let stderr_reader = child.stderr.take().map(|stderr| {
            let last_error = Arc::clone(&last_error);
            thread::spawn(move || {
                let mut text = String::new();
                let _ = BufReader::new(stderr).read_to_string(&mut text);
                super::adb::note_output(&text);
                if let Some(line) = text.lines().map(str::trim).rfind(|l| !l.is_empty()) {
                    *last_error.lock().unwrap_or_else(|p| p.into_inner()) = line.to_string();
                }
            })
        });

        let (tx, rx) = crossbeam_channel::unbounded();
        let serial = self.serial.clone();
        thread::Builder::new()
            .name("phone-watcher-reader".into())
            .spawn(move || {
                if tx.send(PhoneEvent::Connected(serial)).is_err() {
                    return;
                }
                let mut reader = BufReader::new(stdout);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    match reader.read_until(b'\n', &mut raw) {
                        Ok(0) => break,
                        Ok(_) => {
                            let line = String::from_utf8_lossy(&raw);
                            let event = match parse_line(&line) {
                                Some(event) => event,
                                None => {
                                    let text = line.trim();
                                    if text.is_empty() {
                                        continue;
                                    }
                                    PhoneEvent::Info(text.to_string())
                                }
                            };
                            if tx.send(event).is_err() {
                                return;
                            }
                        }
                        Err(_) => break,
                    }
                }
                // The adb client ends right after the stream; give its stderr reader a moment.
                if let Some(h) = stderr_reader {
                    let until = Instant::now() + Duration::from_secs(1);
                    while !h.is_finished() && Instant::now() < until {
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                let detail = last_error.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let _ = tx.send(PhoneEvent::Disconnected(detail));
            })
            .context("Could not start the phone reader")?;
        Ok((child, rx))
    }

    /// Starts `class` from the dex as the detached process `name` (log appended to `log`).
    fn start_detached(&self, name: &str, class: &str, log: &str, failed: &str) -> Result<RecorderStatus> {
        self.shell(&format!(
            "CLASSPATH={REMOTE_DEX} setsid nohup app_process / --nice-name={name} {class} >>{log} 2>&1 < /dev/null &"
        ))?;
        thread::sleep(Duration::from_secs(2));
        if !self.pids_of(name)?.is_empty() {
            return Ok(RecorderStatus::Started);
        }
        let log_tail = self.shell(&format!("tail -n 5 {log} 2>/dev/null")).unwrap_or_default();
        let log_tail = log_tail.trim();
        Ok(RecorderStatus::Failed(if log_tail.is_empty() {
            failed.to_string()
        } else {
            format!("{failed}: {log_tail}")
        }))
    }

    /// The call tracker's note of the call going on ([`CALL_FILE`]), on this computer's clock (the tracker notes the
    /// phone's, the folders and recordings are on the computer's); `None` when the phone is idle or the tracker
    /// knows nothing of the call.
    pub fn current_call(&self) -> Result<Option<CurrentCall>> {
        let pc_now = now_secs();
        let output = self.shell(&format!("cat {CALL_FILE} 2>/dev/null; echo; echo \"now $(date +%s)\""))?;
        Ok(current_call_on_pc_clock(&output, pc_now))
    }

    /// The other computers that transcribe calls from this phone, by their markers ([`RECORDING_MARKER_PREFIX`],
    /// [`HOST_MARKER_PREFIX`]) and when they were last touched. An error when the phone did not list them.
    pub fn other_recording_hosts(&self) -> Result<OtherHosts> {
        let out = self.shell(&format!(
            "echo \"now $(date +%s)\"; for f in {RECORDING_MARKER_PREFIX}* {HOST_MARKER_PREFIX}*; do              [ -e \"$f\" ] && echo \"marker $(stat -c %Y \"$f\") $f\"; done; echo {MARKERS_LISTED}"
        ))?;
        parse_other_hosts(&out, &self.host_tag)
    }

    /// Duration in seconds of the call-log entry for `number` that started at or after `since - 60 s`
    /// (`content query --uri content://call_log/calls`). `Some(0)` = not answered. `None` = no entry yet.
    ///
    /// The phone writes its call log a moment after a call ends, so this looks up to four times, 1.5 s apart. An
    /// entry that began well before `since` (on the phone's clock, read with each look) is only taken at the last
    /// look ([`CALL_LOG_CLOSE_SECS`]).
    pub fn call_duration(&self, number: &str, since: DateTime<Local>) -> Result<Option<u32>> {
        let cc = self.country_code.as_str();
        let wanted = crate::phone::number::key(number, cc);
        let since_ms = (since - chrono::Duration::seconds(CALL_LOG_SLACK_SECS)).timestamp_millis();
        let cmd = format!(
            "echo \"now $(date +%s)\"; \
             content query --uri content://call_log/calls --projection number:date:duration:type \
             --where \"date>={since_ms}\" --sort \"date DESC\""
        );
        for look in 1..=CALL_LOG_ATTEMPTS {
            thread::sleep(CALL_LOG_DELAY);
            let pc_now = now_secs();
            let output = self.shell(&cmd)?;
            let skew = phone_skew(&output, pc_now).unwrap_or(0);
            let window = CallLogWindow {
                since_ms,
                close_ms: (since.timestamp() + skew - CALL_LOG_CLOSE_SECS) * 1000,
                last_look: look == CALL_LOG_ATTEMPTS,
            };
            let rows = parse_call_log(&output);
            let found = select_duration(&rows, &wanted, window, |n| crate::phone::number::key(n, cc));
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Every call-log row that started at or after `since`, newest first (one query, no retries), on this computer's
    /// clock: the call log keeps the phone's, while the recordings' names and the folders of live calls are on the
    /// computer's, so a swept call's folder is matched to its recording even when the clocks differ.
    pub fn call_log_since(&self, since: DateTime<Local>) -> Result<Vec<CallLogRow>> {
        let since_ms = since.timestamp_millis();
        let query_ms = since_ms - CALL_LOG_SKEW_MARGIN_SECS * 1000;
        let cmd = format!(
            "echo \"now $(date +%s)\"; \
             content query --uri content://call_log/calls --projection number:date:duration:type \
             --where \"date>={query_ms}\" --sort \"date DESC\""
        );
        let pc_now = now_secs();
        let output = self.shell(&cmd)?;
        Ok(call_log_on_pc_clock(&output, pc_now, since_ms))
    }

    /// All phone-book entries as (display name, number).
    ///
    /// Reads the contacts data table (name and phone rows joined on `raw_contact_id`) rather than the legacy
    /// `content://contacts/phones/` view, which newer Android versions no longer serve; this is what runs on the
    /// reference phone.
    pub fn phone_contacts(&self) -> Result<Vec<(String, String)>> {
        let cmd = "content query --uri content://com.android.contacts/data \
                   --projection raw_contact_id:mimetype:data1 \
                   --where \"mimetype IN ('vnd.android.cursor.item/name','vnd.android.cursor.item/phone_v2')\"";
        let output = self.adb.run(&["-s", &self.serial, "shell", cmd], CONTACTS_TIMEOUT)?;
        Ok(parse_contacts(&output))
    }

    /// Base path (without `.up.raw`) of the recording being written now: newest `*.up.raw` modified ≤ 15 s ago and,
    /// with `not_before` (the call's start, Unix seconds of this computer), begun no earlier than 5 s before it, so
    /// a previous call's recording that is still being merged is not taken for this one.
    pub fn current_recording(&self, not_before: Option<i64>) -> Result<Option<String>> {
        Ok(parse_current_recording(&self.shell(&recording_probe("up.raw"))?, now_secs(), not_before))
    }

    /// Sizes of `<base>.up.raw` and `<base>.down.raw`; `None` for a file that is not there.
    fn raw_sizes(&self, base: &str) -> Result<[Option<u64>; 2]> {
        let stat =
            |side: &str| format!("stat -c %s {} 2>/dev/null || echo -", shell_quote(&format!("{base}.{side}.raw")));
        Ok(parse_raw_sizes(&self.shell(&format!("{}; {}", stat("up"), stat("down")))?))
    }

    /// Whether `<base>.up.raw` still exists (the recorder writes or merges it).
    fn raw_exists(&self, base: &str) -> Result<bool> {
        let out = self.shell(&format!("[ -e {} ] && echo yes", shell_quote(&format!("{base}.up.raw"))))?;
        Ok(out.trim() == "yes")
    }

    /// Bytes of `remote` from `offset` to the current end (`tail -c +N`), at most [`LIVE_READ_MAX_BYTES`], even
    /// length. Empty if missing.
    pub fn read_from(&self, remote: &str, offset: u64) -> Result<Vec<u8>> {
        let mut bytes = self.adb.exec_out(&self.serial, &read_command(remote, offset))?;
        bytes.truncate(bytes.len() / 2 * 2);
        Ok(bytes)
    }

    /// Recordings (`*.wav`) in [`RECORDINGS_DIR`], newest first, with their start times from the names.
    pub fn list_recordings(&self) -> Result<Vec<RemoteFile>> {
        let output = self.shell(&format!(
            "echo \"now $(date +%s) $(date +%z)\"; stat -c '%Y|%s|%n' {RECORDINGS_DIR}/*.wav 2>/dev/null"
        ))?;
        Ok(parse_recordings(&output, now_secs()))
    }

    /// The size of a recording once the recorder has finished it: its raw files are gone and its size stays the
    /// same over 2 s. `None` while it is still being written or merged (a pull then would give a cut-off file).
    pub fn settled_size(&self, file: &RemoteFile) -> Result<Option<u64>> {
        let base = file.path.strip_suffix(".wav").unwrap_or(&file.path);
        if self.raw_exists(base)? {
            return Ok(None);
        }
        let size = || -> Result<Option<u64>> {
            Ok(self.shell(&format!("stat -c %s {} 2>/dev/null", shell_quote(&file.path)))?.trim().parse().ok())
        };
        let first = size()?;
        thread::sleep(SETTLE_WAIT);
        let second = size()?;
        Ok(if first.is_some() && first == second { first } else { None })
    }

    /// Copies the recording `remote` of `size` bytes (from [`Self::settled_size`]; it sets the time limit).
    pub fn pull(&self, remote: &str, local: &Path, size: u64) -> Result<()> {
        self.adb.pull(&self.serial, remote, local, size)
    }

    /// Deletes a recording from the phone after the computer archived it. Refuses any path that is not a recording
    /// in [`RECORDINGS_DIR`].
    pub fn remove_recording(&self, remote: &str) -> Result<()> {
        if !is_recording_path(remote) {
            bail!("not a Muhatap recording: {remote:?}");
        }
        self.shell(&format!("rm -f {}", shell_quote(remote)))?;
        Ok(())
    }
}

/// A recording Muhatap's recorder wrote: `RECORDINGS_DIR/call_<…>.wav`, nothing else.
fn is_recording_path(path: &str) -> bool {
    let Some(name) = path.strip_prefix(RECORDINGS_DIR).and_then(|r| r.strip_prefix('/')) else { return false };
    name.starts_with("call_")
        && name.ends_with(".wav")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        && !name.contains("..")
}

/// This computer's clock, Unix seconds.
fn now_secs() -> i64 {
    Local::now().timestamp()
}

/// Shell snippet printing `<path> <mtime> <phone now> <phone UTC offset>` of the newest `*.<ext>` recording.
fn recording_probe(ext: &str) -> String {
    format!(
        "f=$(ls -t {RECORDINGS_DIR}/*.{ext} 2>/dev/null | head -1); \
         [ -n \"$f\" ] && echo \"$f $(stat -c %Y \"$f\") $(date +%s) $(date +%z)\""
    )
}

/// `<base>.up.raw` and similar helper process names: `base` itself (an older Muhatap) or `base_<tag>`.
fn is_helper(name: &str, base: &str) -> bool {
    name == base || name.strip_prefix(base).is_some_and(|rest| rest.starts_with('_'))
}

/// This version's name of a detached helper.
fn helper_name(base: &str) -> String {
    format!("{base}_{}", *DEX_TAG)
}

/// What [`Device::ensure_helpers`] stops before it starts this version's helpers: those of another version, all of
/// them with `restart`, and the recorder when this computer does not record. The recorder stays, though, while
/// another computer that records is connected: its watcher is listed and its host is in `recording` (the hosts whose
/// marker is on the phone, [`parse_recording_markers`]). Both computers check the helpers at the same idle, so a stop
/// here would undo its start after every call and it would lose every other call. A listed watcher without a marker
/// (a computer with transcription off too, or an older Muhatap) and a marker without a listed watcher (a computer
/// that crashed) do not keep it. Quitting and turning the phone off stop the recorder even then
/// ([`helpers_to_stop`]).
fn helpers_to_replace(
    procs: &[(u32, String)],
    recording: &[String],
    restart: bool,
    record: bool,
    own_watcher_base: &str,
) -> Vec<u32> {
    let names = [helper_name(RECORDER_BASE), helper_name(TRACKER_BASE)];
    let other_records = procs.iter().any(|(_, n)| {
        !is_helper(n, own_watcher_base) && watcher_host(n).is_some_and(|host| recording.iter().any(|r| r == host))
    });
    let unwanted = |n: &str| !record && is_helper(n, RECORDER_BASE);
    let kept_for_others = |n: &str| !record && other_records && n == names[0];
    procs
        .iter()
        .filter(|(_, n)| is_helper(n, RECORDER_BASE) || is_helper(n, TRACKER_BASE))
        .filter(|(_, n)| !names.iter().any(|m| m == n) || ((restart || unwanted(n)) && !kept_for_others(n)))
        .map(|(pid, _)| *pid)
        .collect()
}

/// What [`Device::stop_helpers`] stops: this computer's watcher and the shared recorder and call tracker, never
/// another computer's watcher. The shared helpers go even while another computer's watcher is listed: one that went
/// to sleep stays listed for hours (adb notices a half-open wireless link late), and the recorder would record every
/// call meanwhile. A computer that is connected starts them again at its next idle check, the recorder only if that
/// computer transcribes.
fn helpers_to_stop(procs: &[(u32, String)], own_watcher_base: &str) -> Vec<u32> {
    procs
        .iter()
        .filter(|(_, n)| is_helper(n, own_watcher_base) || is_helper(n, RECORDER_BASE) || is_helper(n, TRACKER_BASE))
        .map(|(pid, _)| *pid)
        .collect()
}

/// The host tag in a watcher's process name: `muhatap_watcher_<host>_<tag>`, or `muhatap_watcher_<host>` of an older
/// Muhatap (host tags have no `_`, [`sanitize_host_tag`]); `None` for another process.
fn watcher_host(name: &str) -> Option<&str> {
    let rest = name.strip_prefix(WATCHER_NAME_PREFIX)?;
    Some(rest.split_once('_').map_or(rest, |(host, _)| host))
}

/// The WhatsApp app to open a chat in ([`Device::open_whatsapp_chat`]), from `pm list packages` output: WhatsApp
/// Business when it is installed, else WhatsApp.
fn whatsapp_package(output: &str) -> Option<&'static str> {
    let has = |package: &str| output.lines().any(|line| line.trim().strip_prefix("package:") == Some(package));
    ["com.whatsapp.w4b", "com.whatsapp"].into_iter().find(|p| has(p))
}

/// The phone command that wakes the screen and opens the chat of a WhatsApp ID in `package`. Only `<digits>@lid` is
/// taken, as the ID goes into a shell command.
fn whatsapp_chat_command(package: &str, jid: &str) -> Result<String> {
    let digits = jid.strip_suffix("@lid").unwrap_or_default();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        bail!("not a WhatsApp ID: {jid:?}");
    }
    Ok(format!("input keyevent KEYCODE_WAKEUP; am start -n {package}/com.whatsapp.Conversation --es jid {jid}"))
}

/// The other computers that transcribe from a phone ([`Device::other_recording_hosts`]), by host tag.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct OtherHosts {
    /// A marker touched within [`OTHER_HOST_FRESH_SECS`] (or at a time the phone did not tell): such a computer may
    /// still need a recording, and it may judge a call by a personal list this one does not have.
    pub recent: Vec<String>,
    /// Every marker older than that.
    pub stale: Vec<String>,
}

/// [`OtherHosts`] from the marker listing: a `now <phone time>` line, a `marker <last change> <path>` line for each
/// marker and [`MARKERS_LISTED`] last. A host counts by its newest marker, and a marker whose time cannot be read
/// counts as touched now.
fn parse_other_hosts(output: &str, own: &str) -> Result<OtherHosts> {
    if !output.lines().any(|line| line.trim() == MARKERS_LISTED) {
        bail!("the phone did not list the markers: {}", output.trim());
    }
    let now = output.lines().find_map(|line| line.trim().strip_prefix("now ")?.trim().parse::<i64>().ok());
    let mut newest: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for line in output.lines() {
        let Some((time, path)) = line.trim().strip_prefix("marker ").and_then(|rest| rest.split_once(' ')) else {
            continue;
        };
        let path = path.trim();
        let Some(host) = path.strip_prefix(RECORDING_MARKER_PREFIX).or_else(|| path.strip_prefix(HOST_MARKER_PREFIX))
        else {
            continue;
        };
        if !is_host_tag(host) || host == own {
            continue;
        }
        let touched = time.trim().parse::<i64>().ok().or(now).unwrap_or(i64::MAX);
        let entry = newest.entry(host.to_string()).or_insert(touched);
        *entry = (*entry).max(touched);
    }
    let mut hosts = OtherHosts::default();
    for (host, touched) in newest {
        if now.is_none_or(|now| now.saturating_sub(touched) <= OTHER_HOST_FRESH_SECS) {
            hosts.recent.push(host);
        } else {
            hosts.stale.push(host);
        }
    }
    Ok(hosts)
}

/// A host tag as [`sanitize_host_tag`] makes it: lower-case letters and digits.
fn is_host_tag(tag: &str) -> bool {
    !tag.is_empty() && tag.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Host tags of the computers that record, from the `ls -1d <RECORDING_MARKER_PREFIX>*` lines of a shell output.
/// Only a whole line counts: the process listing in the same output can show another computer's command that names
/// a marker it is removing (`<pid> sh -c rm -f /data/local/tmp/muhatap_rec_…`).
fn parse_recording_markers(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.trim().strip_prefix(RECORDING_MARKER_PREFIX))
        .filter(|host| is_host_tag(host))
        .map(str::to_string)
        .collect()
}

/// Muhatap's processes (`muhatap_*`) from `ps -A -o PID,ARGS` as `(pid, name)`.
fn parse_helper_processes(output: &str) -> Vec<(u32, String)> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let name = fields.next()?;
            name.starts_with("muhatap_").then(|| (pid, name.to_string()))
        })
        .collect()
}

/// Unix seconds (in the computer's clock) of the start written in a recording's name `call_<yyMMdd_HHmmss>`, read
/// in the phone's UTC offset (`+0300`) and moved by the phone's clock difference `skew` (phone − computer).
fn name_start(path: &str, offset: Option<FixedOffset>, skew: i64) -> Option<i64> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"call_(\d{6}_\d{6})").expect("valid pattern"));
    let stamp = NAME.captures(path)?.get(1)?.as_str();
    let naive = NaiveDateTime::parse_from_str(stamp, "%y%m%d_%H%M%S").ok()?;
    let phone = match offset {
        Some(o) => o.from_local_datetime(&naive).single()?.timestamp(),
        None => Local.from_local_datetime(&naive).earliest()?.timestamp(),
    };
    Some(phone - skew)
}

/// `+0300` → UTC+3.
fn parse_offset(s: &str) -> Option<FixedOffset> {
    let (sign, digits) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i32 = digits[..2].parse().ok()?;
    let minutes: i32 = digits[2..].parse().ok()?;
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Live audio of the call being recorded on the phone, for [`crate::stt::live::LiveSession`].
///
/// Polls both raw files once a second. It ends when the raw file is gone (the recorder merged and deleted it after
/// the call), or after [`MAX_EMPTY_POLLS`] polls that read nothing while the file is still there. A failed read (the
/// phone briefly out of reach, the network busy) does not count, so a slow connection does not cut the transcript.
pub struct PhoneAudioSource {
    pub device: Device,
    /// The call's start in Unix seconds: an older recording (a previous call still being merged) is not taken.
    not_before: Option<i64>,
    /// The watcher connected during the call: its recording's backlog is skipped ([`LIVE_BACKLOG_BYTES`]).
    joined: bool,
    /// Recording path without extension, once found.
    base: Option<String>,
    /// Bytes already read from the `.up.raw` and `.down.raw` files.
    offsets: [u64; 2],
    /// Seconds of the recording skipped when it was found ([`LIVE_BACKLOG_BYTES`]).
    skipped_secs: f64,
    empty_polls: u32,
    polled_before: bool,
}

impl PhoneAudioSource {
    /// `call_start` is when the call began; `None` when it is not known (a watcher that joined mid-call). `joined`:
    /// the watcher connected during the call, so the call began before this computer saw it.
    pub fn new(device: Device, call_start: Option<DateTime<Local>>, joined: bool) -> Self {
        let not_before = call_start.map(|t| t.timestamp());
        let (base, offsets, skipped_secs) = (None, [0, 0], 0.0);
        Self { device, not_before, joined, base, offsets, skipped_secs, empty_polls: 0, polled_before: false }
    }

    /// Takes `base` as the call's recording. For a call joined midway, a recording that holds more than
    /// [`LIVE_BACKLOG_BYTES`] already is read from that far before its end; when its size cannot be read, and for
    /// every other call, from the start.
    fn found(&mut self, base: String) {
        if !self.joined {
            self.base = Some(base);
            return;
        }
        match self.device.raw_sizes(&base) {
            Ok(sizes) => {
                let skip = backlog_skip(sizes);
                if skip > 0 {
                    log::info!("live text of {base} starts {} s into the recording", skip / RAW_BYTES_PER_SEC);
                }
                self.offsets = [skip, skip];
                self.skipped_secs = skip as f64 / RAW_BYTES_PER_SEC as f64;
            }
            Err(e) => log::warn!("reading the size of {base}.up.raw: {e:#}"),
        }
        self.base = Some(base);
    }

    /// Counts a poll that brought no audio; `None` once the recording is considered over.
    fn empty_poll(&mut self) -> Option<ChannelChunk> {
        self.empty_polls += 1;
        (self.empty_polls < MAX_EMPTY_POLLS).then(ChannelChunk::default)
    }
}

impl AudioSource for PhoneAudioSource {
    fn wait_ready(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(base) = self.device.current_recording(self.not_before)? {
                self.found(base);
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(AUDIO_POLL);
        }
    }

    fn read(&mut self) -> Result<Option<ChannelChunk>> {
        if self.polled_before {
            thread::sleep(AUDIO_POLL);
        }
        self.polled_before = true;

        if self.base.is_none()
            && let Some(base) = self.device.current_recording(self.not_before).unwrap_or(None)
        {
            self.found(base);
        }
        let Some(base) = self.base.clone() else {
            return Ok(self.empty_poll());
        };

        let mut samples: [Vec<i16>; 2] = [Vec::new(), Vec::new()];
        let mut failed = false;
        for (i, side) in ["up", "down"].into_iter().enumerate() {
            match self.device.read_from(&format!("{base}.{side}.raw"), self.offsets[i]) {
                Ok(bytes) => {
                    self.offsets[i] += bytes.len() as u64;
                    samples[i] = bytes_to_samples(&bytes);
                }
                Err(e) => {
                    log::warn!("Reading {base}.{side}.raw failed: {e:#}");
                    failed = true;
                }
            }
        }
        let [me, them] = samples;
        if !me.is_empty() || !them.is_empty() {
            self.empty_polls = 0;
            return Ok(Some(ChannelChunk { me, them }));
        }
        if failed {
            return Ok(Some(ChannelChunk::default()));
        }
        match self.device.raw_exists(&base) {
            Ok(false) => Ok(None),
            Ok(true) => Ok(self.empty_poll()),
            Err(e) => {
                log::warn!("Checking {base}.up.raw failed: {e:#}");
                Ok(Some(ChannelChunk::default()))
            }
        }
    }

    fn start_secs(&self) -> f64 {
        self.skipped_secs
    }
}

/// The command of [`Device::read_from`].
fn read_command(remote: &str, offset: u64) -> String {
    format!("tail -c +{} {} 2>/dev/null | head -c {LIVE_READ_MAX_BYTES}", offset + 1, shell_quote(remote))
}

/// The output of [`Device::raw_sizes`]: one line per side, a size or `-`.
fn parse_raw_sizes(output: &str) -> [Option<u64>; 2] {
    let mut lines = output.lines().map(|l| l.trim().parse().ok());
    [lines.next().flatten(), lines.next().flatten()]
}

/// Where both channels of a recording of these raw sizes start being read: [`LIVE_BACKLOG_BYTES`] before the end of
/// the shorter one present (the two grow together), on a sample boundary; 0 for a short backlog.
fn backlog_skip(sizes: [Option<u64>; 2]) -> u64 {
    let Some(size) = sizes.into_iter().flatten().min() else { return 0 };
    size.saturating_sub(LIVE_BACKLOG_BYTES) / 2 * 2
}

// ---- pure helpers (parsers and formatting), kept free of IO so they can be tested on fixed strings ----

/// Lower-case `[a-z0-9]` computer name, at most 12 characters; `pc` when nothing usable is left.
fn sanitize_host_tag(computer_name: &str) -> String {
    let tag: String = computer_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .take(MAX_HOST_TAG_LEN)
        .collect();
    if tag.is_empty() { "pc".to_string() } else { tag }
}

/// Single-quotes `s` for the phone's shell.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Little-endian s16 samples from raw bytes (a trailing odd byte is ignored).
fn bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
    bytes.as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect()
}

/// The call tracker's line `<in|out> <start_ms> <answered_ms> <number>` (answered 0 = not answered or unknown).
/// [`parse_current_call`] of the tracker's note followed by the phone's `now` line, its times moved onto the
/// computer's clock (`pc_now` read just before; without the line they stay as they are).
fn current_call_on_pc_clock(output: &str, pc_now: i64) -> Option<CurrentCall> {
    let skew = chrono::Duration::seconds(phone_skew(output, pc_now).unwrap_or(0));
    parse_current_call(output).map(|c| CurrentCall {
        started: c.started - skew,
        answered: c.answered.map(|t| t - skew),
        ..c
    })
}

fn parse_current_call(output: &str) -> Option<CurrentCall> {
    let line = output.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut parts = line.splitn(4, ' ');
    let incoming = match parts.next()? {
        "in" => true,
        "out" => false,
        _ => return None,
    };
    let started = Local.timestamp_millis_opt(parts.next()?.parse().ok()?).single()?;
    let answered: i64 = parts.next()?.parse().ok()?;
    let answered = (answered > 0).then(|| Local.timestamp_millis_opt(answered).single()).flatten();
    let number = parts.next().unwrap_or("").trim().to_string();
    Some(CurrentCall { incoming, started, answered, number })
}

/// Process ids from the output of `pidof`.
fn parse_pids(output: &str) -> Vec<u32> {
    output.split_whitespace().filter_map(|t| t.parse().ok()).collect()
}

/// Process ids of processes whose command line starts with `name`, from `ps -A -o PID,ARGS`.
fn parse_ps_pids(output: &str, name: &str) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            (fields.next()? == name).then_some(pid)
        })
        .collect()
}

/// One row of the phone's call log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallLogRow {
    /// As stored on the phone; empty for withheld numbers.
    pub number: String,
    /// Start of the call, Unix milliseconds.
    pub date_ms: i64,
    /// Seconds talked.
    pub duration: u32,
    /// Android call type: 1 incoming, 2 outgoing, 3 missed, 5 rejected, …; `None` when the row has none.
    pub kind: Option<u8>,
}

static CALL_LOG_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"number=([^,]*), date=(\d+), duration=(\d+)(?:, type=(\d+))?").expect("call-log row pattern is valid")
});

/// [`parse_call_log`] of an output that begins with the phone's `now` line, its times moved onto the computer's
/// clock (`pc_now` read just before the query; without the line they stay as they are), and only the rows that
/// began at or after `since_ms` (computer's clock).
fn call_log_on_pc_clock(output: &str, pc_now: i64, since_ms: i64) -> Vec<CallLogRow> {
    let skew_ms = phone_skew(output, pc_now).unwrap_or(0) * 1000;
    parse_call_log(output)
        .into_iter()
        .map(|row| CallLogRow { date_ms: row.date_ms - skew_ms, ..row })
        .filter(|row| row.date_ms >= since_ms)
        .collect()
}

/// Rows of `content query --uri content://call_log/calls --projection number:date:duration:type`.
pub(crate) fn parse_call_log(output: &str) -> Vec<CallLogRow> {
    output
        .lines()
        .filter_map(|line| {
            let caps = CALL_LOG_ROW.captures(line)?;
            let number = caps[1].trim();
            Some(CallLogRow {
                number: if number.eq_ignore_ascii_case("null") { String::new() } else { number.to_string() },
                date_ms: caps[2].parse().ok()?,
                duration: caps[3].parse().ok()?,
                kind: caps.get(4).and_then(|m| m.as_str().parse().ok()),
            })
        })
        .collect()
}

/// Which call-log rows [`select_duration`] takes for a call (Unix milliseconds of the phone's clock).
#[derive(Debug, Clone, Copy)]
struct CallLogWindow {
    /// Rows that started before this are never the call's.
    since_ms: i64,
    /// Rows that started at or after this are the call's at once; earlier ones only at the last look.
    close_ms: i64,
    last_look: bool,
}

/// Duration of the newest row (rows come newest first) for the wanted number key that started at or after
/// `window.since_ms`; a row older than `window.close_ms` only at the last look (it may be an earlier call to the
/// same number, and this call's row may still come).
fn select_duration(
    rows: &[CallLogRow],
    wanted_key: &str,
    window: CallLogWindow,
    key: impl Fn(&str) -> String,
) -> Option<u32> {
    let row = rows.iter().find(|row| row.date_ms >= window.since_ms && key(&row.number) == wanted_key)?;
    (row.date_ms >= window.close_ms || window.last_look).then_some(row.duration)
}

/// The phone's clock minus the computer's (`pc_now`), in seconds, from an `echo "now $(date +%s)"` line.
fn phone_skew(output: &str, pc_now: i64) -> Option<i64> {
    let line = output.lines().find_map(|l| l.trim().strip_prefix("now "))?;
    let phone: i64 = line.split_whitespace().next()?.parse().ok()?;
    Some(phone - pc_now)
}

static CONTACT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"raw_contact_id=(\d+), mimetype=vnd\.android\.cursor\.item/(\w+), data1=(.*)$")
        .expect("contact row pattern is valid")
});

/// (display name, number) pairs from the contacts data table rows, in phone-book order. A contact with several
/// numbers yields one pair per number; contacts without a name or number are skipped.
fn parse_contacts(output: &str) -> Vec<(String, String)> {
    #[derive(Default)]
    struct Contact {
        name: Option<String>,
        phones: Vec<String>,
    }
    let mut order: Vec<String> = Vec::new();
    let mut contacts: HashMap<String, Contact> = HashMap::new();
    for line in output.lines() {
        let Some(caps) = CONTACT_ROW.captures(line.trim()) else { continue };
        let value = caps[3].trim();
        if value.is_empty() || value == "NULL" {
            continue;
        }
        let id = caps[1].to_string();
        let contact = contacts.entry(id.clone()).or_insert_with(|| {
            order.push(id);
            Contact::default()
        });
        match &caps[2] {
            "name" => {
                contact.name.get_or_insert_with(|| value.to_string());
            }
            "phone_v2" => contact.phones.push(value.to_string()),
            _ => {}
        }
    }
    order
        .iter()
        .filter_map(|id| contacts.get(id))
        .filter_map(|c| c.name.as_ref().map(|name| (name, &c.phones)))
        .flat_map(|(name, phones)| phones.iter().map(move |phone| (name.clone(), phone.clone())))
        .collect()
}

/// The [`recording_probe`] line `<path>.up.raw <mtime> <phone now> [<phone offset>]` → the recording's base path if
/// the file changed at most 15 s ago and, with `not_before` (Unix seconds, computer clock), its name time is no more
/// than 5 s before it. `pc_now` is the computer's clock when the probe ran, to take out the phone's clock difference.
fn parse_current_recording(output: &str, pc_now: i64, not_before: Option<i64>) -> Option<String> {
    let fields: Vec<&str> = output.lines().find(|l| l.contains(".up.raw "))?.split_whitespace().collect();
    let (path, mtime, now, offset) = match fields[..] {
        [path, mtime, now] => (path, mtime, now, None),
        [path, mtime, now, offset] => (path, mtime, now, parse_offset(offset)),
        _ => return None,
    };
    let (mtime, now): (i64, i64) = (mtime.parse().ok()?, now.parse().ok()?);
    if now - mtime > ACTIVE_RECORDING_SECS {
        return None;
    }
    let base = path.strip_suffix(".up.raw")?;
    if let (Some(not_before), Some(started)) = (not_before, name_start(base, offset, now - pc_now))
        && started < not_before - RECORDING_START_TOLERANCE_SECS
    {
        return None;
    }
    Some(base.to_string())
}

/// The output of [`Device::list_recordings`]: a line `now <phone secs> <phone offset>`, then lines of
/// `stat -c '%Y|%s|%n'`. Newest first. `pc_now` is the computer's clock when the listing ran.
fn parse_recordings(output: &str, pc_now: i64) -> Vec<RemoteFile> {
    let header = output.lines().find_map(|l| l.trim().strip_prefix("now ")).map(|rest| {
        let mut parts = rest.split_whitespace();
        let now: Option<i64> = parts.next().and_then(|n| n.parse().ok());
        (now, parts.next().and_then(parse_offset))
    });
    let (skew, offset) = match header {
        Some((now, offset)) => (now.map_or(0, |n| n - pc_now), offset),
        None => (0, None),
    };
    let mut files: Vec<RemoteFile> = output
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim().splitn(3, '|');
            let mtime: i64 = parts.next()?.parse().ok()?;
            let size = parts.next()?.parse().ok()?;
            let path = parts.next()?.to_string();
            let started = name_start(&path, offset, skew);
            path.ends_with(".wav").then_some(RemoteFile { path, size, mtime: mtime - skew, started })
        })
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.mtime));
    files
}

/// The `am start` command line for [`Device::dial`]. Only digits and a leading `+` are accepted, so nothing from the
/// number can reach the phone's shell.
fn dial_command(number: &str, mode: DialMode) -> Result<String> {
    let number = number.trim();
    let digits = number.strip_prefix('+').unwrap_or(number);
    if digits.len() < 5 || !digits.chars().all(|c| c.is_ascii_digit()) {
        bail!("not a dialable number: {number:?}");
    }
    let action = match mode {
        DialMode::Call => "CALL",
        DialMode::Dial => "DIAL",
        DialMode::Off => bail!("dialling is switched off (phone.dial_mode = \"off\")"),
    };
    Ok(format!("am start -a android.intent.action.{action} -d tel:{number}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stand-in for `number::key` so these tests do not depend on another module: last 10 digits.
    fn test_key(s: &str) -> String {
        let digits: String = s.chars().filter(char::is_ascii_digit).collect();
        if digits.len() < 7 { String::new() } else { digits[digits.len().saturating_sub(10)..].to_string() }
    }

    #[test]
    fn host_tag_is_sanitised() {
        assert_eq!(sanitize_host_tag("DESKTOP-4F2K9"), "desktop4f2k9");
        assert_eq!(sanitize_host_tag("Ali's PC"), "alispc");
        assert_eq!(sanitize_host_tag("ÖĞÜ"), "pc");
        assert_eq!(sanitize_host_tag(""), "pc");
    }

    #[test]
    fn converts_bytes_to_even_little_endian_samples() {
        assert_eq!(bytes_to_samples(&[0x01, 0x00, 0xff, 0xff, 0x00, 0x80, 0x7f]), vec![1, -1, i16::MIN]);
        assert!(bytes_to_samples(&[]).is_empty());
    }

    #[test]
    fn quotes_for_the_phone_shell() {
        assert_eq!(shell_quote("/sdcard/a b/c.raw"), "'/sdcard/a b/c.raw'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn parses_the_call_trackers_note() {
        let t = |ms: i64| Local.timestamp_millis_opt(ms).unwrap();
        let got = parse_current_call("in 1764163813000 1764163820000 +905321234567\n").unwrap();
        assert_eq!(
            got,
            CurrentCall {
                incoming: true,
                started: t(1_764_163_813_000),
                answered: Some(t(1_764_163_820_000)),
                number: "+905321234567".into()
            }
        );
        // Outgoing, number not reported: direction and start are still known.
        let got = parse_current_call("out 1764163813000 0 \n").unwrap();
        assert_eq!((got.incoming, got.answered, got.number.as_str()), (false, None, ""));
        // No call going on (no file), or something else in it.
        assert!(parse_current_call("").is_none());
        assert!(parse_current_call("cat: /data/local/tmp/muhatap_call: No such file or directory").is_none());
        assert!(parse_current_call("in soon 0 +905321234567").is_none());
    }

    /// The tracker notes the phone's clock (40 s ahead here); the note comes back on the computer's, like the folders
    /// and the recordings' names. An idle phone gives only the `now` line.
    #[test]
    fn the_trackers_note_is_read_on_the_computers_clock() {
        let t = |ms: i64| Local.timestamp_millis_opt(ms).unwrap();
        let pc_now = 1_764_163_900;
        let out = format!("in 1764163853000 1764163860000 +905321234567\nnow {}\n", pc_now + 40);
        let got = current_call_on_pc_clock(&out, pc_now).unwrap();
        assert_eq!((got.started, got.answered), (t(1_764_163_813_000), Some(t(1_764_163_820_000))));
        assert_eq!(got.number, "+905321234567");
        assert!(current_call_on_pc_clock(&format!("\nnow {pc_now}\n"), pc_now).is_none());
        // A note written without a final newline still reads: the command adds one before the `now` line.
        let got = current_call_on_pc_clock("out 1764163813000 0 \nnow 1764163900\n", pc_now).unwrap();
        assert_eq!((got.incoming, got.started), (false, t(1_764_163_813_000)));
    }

    #[test]
    fn parses_process_ids() {
        assert_eq!(parse_pids("1234\n"), vec![1234]);
        assert_eq!(parse_pids("12 34\n"), vec![12, 34]);
        assert!(parse_pids("").is_empty());

        let ps = "  PID ARGS\n  101 muhatap_watcher_desktop4f2k\n  102 muhatap_watcher_laptop\n  103 sh -c ps -A\n";
        assert_eq!(parse_ps_pids(ps, "muhatap_watcher_desktop4f2k"), vec![101]);
        assert!(parse_ps_pids(ps, "muhatap_recorder").is_empty());
    }

    #[test]
    fn parses_call_log_rows() {
        let output = "Row: 0 number=05321234567, date=1764100000000, duration=95, type=2\n\
                      Row: 1 number=+905551112233, date=1764000000000, duration=0, type=3\n\
                      Row: 2 number=NULL, date=1763900000000, duration=7, type=1\n\
                      No result found.\n";
        let rows = parse_call_log(output);
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            CallLogRow { number: "05321234567".into(), date_ms: 1_764_100_000_000, duration: 95, kind: Some(2) }
        );
        assert_eq!(rows[1].kind, Some(3));
        assert_eq!(rows[2].number, "");
        assert!(parse_call_log("No result found.\n").is_empty());
    }

    #[test]
    fn selects_the_newest_matching_call() {
        let rows = parse_call_log(
            "Row: 0 number=0555 111 22 33, date=1764100000000, duration=0, type=3\n\
             Row: 1 number=05321234567, date=1764090000000, duration=95, type=2\n\
             Row: 2 number=05321234567, date=1764000000000, duration=40, type=1\n",
        );
        let wanted = test_key("+90 532 123 45 67");
        let since = |since_ms| CallLogWindow { since_ms, close_ms: since_ms, last_look: false };
        assert_eq!(select_duration(&rows, &wanted, since(1_764_050_000_000), test_key), Some(95));
        // Entries older than `since` are ignored.
        assert_eq!(select_duration(&rows, &wanted, since(1_764_095_000_000), test_key), None);
        assert_eq!(select_duration(&rows, &test_key("0555 111 22 33"), since(0), test_key), Some(0));
        assert_eq!(select_duration(&rows, &test_key("0599 000 00 00"), since(0), test_key), None);
    }

    #[test]
    fn a_redials_lookup_does_not_take_the_earlier_attempts_row_at_once() {
        // 10:00:00 an unanswered call (duration 0); the redial at 10:00:35 is not in the call log yet.
        let first = 1_764_140_400_000;
        let redial = first + 35_000;
        let rows = parse_call_log(&format!("Row: 0 number=05321234567, date={first}, duration=0, type=2\n"));
        let wanted = test_key("0532 123 45 67");
        let window = |last_look| CallLogWindow {
            since_ms: redial - CALL_LOG_SLACK_SECS * 1000,
            close_ms: redial - CALL_LOG_CLOSE_SECS * 1000,
            last_look,
        };
        assert_eq!(select_duration(&rows, &wanted, window(false), test_key), None, "looks again");
        assert_eq!(select_duration(&rows, &wanted, window(true), test_key), Some(0), "the last look takes it");
        // Once the redial's row is written it is the newest, and it is taken at once.
        let rows = parse_call_log(&format!(
            "Row: 0 number=05321234567, date={}, duration=300, type=2\n\
             Row: 1 number=05321234567, date={first}, duration=0, type=2\n",
            redial - 500
        ));
        assert_eq!(select_duration(&rows, &wanted, window(false), test_key), Some(300));
    }

    #[test]
    fn reads_the_phones_clock_difference() {
        assert_eq!(phone_skew("now 1764140430\nRow: 0 number=1, date=2, duration=3\n", 1_764_140_400), Some(30));
        assert_eq!(phone_skew("Row: 0 number=1, date=2, duration=3\n", 1_764_140_400), None);
    }

    /// The sweep's rows on the computer's clock: with the phone 40 s ahead, a call dialled at 10:00:00 (computer)
    /// is logged at 10:00:40 and comes back at 10:00:00, the time in its recording's name; the row from before
    /// `since` read for the margin is dropped.
    #[test]
    fn the_sweep_reads_the_call_log_on_the_computers_clock() {
        let pc_now = 1_764_140_400;
        let dialled = (pc_now - 3_600) * 1000;
        let since = (pc_now - 7_200) * 1000;
        let output = format!(
            "now {}\nRow: 0 number=05321234567, date={}, duration=60, type=2\n\
             Row: 1 number=05321234567, date={}, duration=0, type=2\n",
            pc_now + 40,
            dialled + 40_000,
            since - 60_000 + 40_000
        );
        let rows = call_log_on_pc_clock(&output, pc_now, since);
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].date_ms, rows[0].duration), (dialled, 60));
        // Without the phone's time the rows stay as they are.
        let plain = format!("Row: 0 number=05321234567, date={dialled}, duration=60, type=2\n");
        assert_eq!(call_log_on_pc_clock(&plain, pc_now, since)[0].date_ms, dialled);
    }

    #[test]
    fn parses_contacts_in_phone_book_order() {
        let output = "Row: 0 raw_contact_id=7, mimetype=vnd.android.cursor.item/phone_v2, data1=0532 123 45 67\n\
                      Row: 1 raw_contact_id=7, mimetype=vnd.android.cursor.item/name, data1=Ali Veli, Kuyumcu\n\
                      Row: 2 raw_contact_id=3, mimetype=vnd.android.cursor.item/name, data1=Ayşe\n\
                      Row: 3 raw_contact_id=3, mimetype=vnd.android.cursor.item/phone_v2, data1=+90 555 111 22 33\n\
                      Row: 4 raw_contact_id=3, mimetype=vnd.android.cursor.item/phone_v2, data1=0312 444 55 66\n\
                      Row: 5 raw_contact_id=9, mimetype=vnd.android.cursor.item/phone_v2, data1=0505 000 00 00\n\
                      Row: 6 raw_contact_id=11, mimetype=vnd.android.cursor.item/name, data1=Numarasız\n";
        assert_eq!(
            parse_contacts(output),
            vec![
                ("Ali Veli, Kuyumcu".to_string(), "0532 123 45 67".to_string()),
                ("Ayşe".to_string(), "+90 555 111 22 33".to_string()),
                ("Ayşe".to_string(), "0312 444 55 66".to_string()),
            ]
        );
    }

    /// Unix seconds of a phone-local time at UTC+3.
    fn at_plus3(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        FixedOffset::east_opt(3 * 3600).unwrap().with_ymd_and_hms(y, mo, d, h, mi, s).unwrap().timestamp()
    }

    #[test]
    fn finds_the_active_recording() {
        let base = "/sdcard/Recordings/Muhatap/call_251125_101500";
        let probe = |mtime: i64, now: i64| format!("{base}.up.raw {mtime} {now} +0300\n");
        assert_eq!(parse_current_recording(&probe(1000, 1004), 1004, None), Some(base.to_string()));
        assert_eq!(parse_current_recording(&probe(1000, 1015), 1015, None), Some(base.to_string()));
        assert_eq!(parse_current_recording(&probe(1000, 1016), 1016, None), None);
        assert_eq!(parse_current_recording(&format!("{base}.up.raw 1000 1004\n"), 1004, None), Some(base.to_string()));
        assert_eq!(parse_current_recording("", 0, None), None);
        assert_eq!(parse_current_recording("garbage", 0, None), None);
        // With the call tracker's line in front (the busy check).
        let busy = format!("call\n{}", probe(1000, 1004));
        assert_eq!(parse_current_recording(&busy, 1004, None), Some(base.to_string()));
    }

    #[test]
    fn an_older_recording_is_not_taken_for_a_new_call() {
        let base = "/sdcard/Recordings/Muhatap/call_251125_101500";
        let named = at_plus3(2025, 11, 25, 10, 15, 0);
        // The phone's clock is 7 s ahead of the computer's.
        let phone_now = named + 30;
        let pc_now = phone_now - 7;
        let probe = format!("{base}.up.raw {} {phone_now} +0300\n", phone_now - 2);
        // In computer time the recording began at named - 7.
        let began = named - 7;
        assert_eq!(parse_current_recording(&probe, pc_now, Some(began)), Some(base.to_string()));
        assert_eq!(parse_current_recording(&probe, pc_now, Some(began + 5)), Some(base.to_string()));
        assert_eq!(parse_current_recording(&probe, pc_now, Some(began + 6)), None, "a previous call's file");
    }

    #[test]
    fn lists_recordings_newest_first_with_their_start() {
        let named = at_plus3(2025, 11, 25, 10, 15, 0);
        let phone_now = named + 3600;
        let output = format!(
            "now {phone_now} +0300\n\
             1764000000|1920044|/sdcard/Recordings/Muhatap/call_251124_090000.wav\n\
             1764100000|640044|/sdcard/Recordings/Muhatap/call_251125_101500.wav\n\
             1764100001|44|/sdcard/Recordings/Muhatap/other.wav\n\
             stat: '/sdcard/Recordings/Muhatap/*.mp3': No such file\n"
        );
        // The phone is 4 s behind the computer.
        let files = parse_recordings(&output, phone_now + 4);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].started, None);
        assert_eq!(files[1].path, "/sdcard/Recordings/Muhatap/call_251125_101500.wav");
        assert_eq!(files[1].size, 640_044);
        assert_eq!(files[1].started, Some(named + 4));
        assert_eq!(files[2].mtime, 1_764_000_004, "in the computer's clock");
        assert_eq!(files[2].started, Some(at_plus3(2025, 11, 24, 9, 0, 0) + 4));
        assert!(parse_recordings("", 0).is_empty());
        // Without the header the name is read in this computer's time zone and no clock difference.
        let bare = parse_recordings("1764100000|640044|/sdcard/Recordings/Muhatap/call_251125_101500.wav\n", 0);
        let local = Local.with_ymd_and_hms(2025, 11, 25, 10, 15, 0).unwrap().timestamp();
        assert_eq!(bare[0].started, Some(local));
    }

    #[test]
    fn parses_phone_offsets() {
        assert_eq!(parse_offset("+0300"), FixedOffset::east_opt(3 * 3600));
        assert_eq!(parse_offset("-0530"), FixedOffset::east_opt(-(5 * 3600 + 30 * 60)));
        for bad in ["", "0300", "+03", "+03:00", "+0a00"] {
            assert_eq!(parse_offset(bad), None, "{bad}");
        }
    }

    #[test]
    fn recognises_muhatap_helpers_of_any_version() {
        let ps = "  PID ARGS\n\
                  101 muhatap_recorder\n\
                  102 muhatap_recorder_1a2b3c4d\n\
                  103 muhatap_calls_0f0f0f0f\n\
                  104 muhatap_watcher_desktop4f2k_1a2b3c4d\n\
                  105 muhatap_watcher_laptop\n\
                  106 sh -c ps -A\n\
                  107 com.example.muhatap_recorder\n";
        let procs = parse_helper_processes(ps);
        assert_eq!(procs.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![101, 102, 103, 104, 105]);
        assert!(is_helper("muhatap_recorder", RECORDER_BASE));
        assert!(is_helper("muhatap_recorder_1a2b3c4d", RECORDER_BASE));
        assert!(!is_helper("muhatap_recorderx", RECORDER_BASE));
        assert!(is_helper("muhatap_watcher_desktop4f2k_1a2b3c4d", "muhatap_watcher_desktop4f2k"));
        // Another computer's watcher (a name that only starts the same) is not ours.
        assert!(!is_helper("muhatap_watcher_desktop4f2kx_1a2b3c4d", "muhatap_watcher_desktop4f2k"));
        assert!(!is_helper("muhatap_watcher_laptop", "muhatap_watcher_desktop4f2k"));
        assert_eq!(DEX_TAG.len(), 8);
        assert!(helper_name(TRACKER_BASE).starts_with("muhatap_calls_"));
    }

    /// Phone note 3: a laptop that went to sleep leaves its watcher listed; quitting on the desktop still stops the
    /// recorder and the call tracker, so personal calls are not recorded for it. The laptop's watcher stays.
    #[test]
    fn quitting_stops_the_shared_helpers_even_with_another_computer_listed() {
        let own = "muhatap_watcher_desktop4f2k";
        let alone = parse_helper_processes(
            "101 muhatap_recorder_1a2b3c4d\n102 muhatap_calls_1a2b3c4d\n103 muhatap_watcher_desktop4f2k_1a2b3c4d\n",
        );
        assert_eq!(helpers_to_stop(&alone, own), vec![101, 102, 103]);

        let mut both = alone.clone();
        both.push((104, "muhatap_watcher_laptop_1a2b3c4d".to_string()));
        // A host whose name only starts like ours is another computer.
        both.push((105, "muhatap_watcher_desktop4f2kx_1a2b3c4d".to_string()));
        assert_eq!(helpers_to_stop(&both, own), vec![101, 102, 103], "never another computer's watcher");
    }

    /// Phone check 4: at an idle check a computer with transcription off stops the recorder unless another
    /// computer that records is connected (its watcher listed, its marker on the phone); then the recorder stays,
    /// also at a restart. Helpers of another version always go.
    #[test]
    fn a_computer_that_does_not_record_leaves_the_recorder_to_another_computer() {
        let own = "muhatap_watcher_desktop4f2k";
        let ours = |base: &str| helper_name(base);
        let laptop_records = ["laptop".to_string()];
        let alone = vec![
            (101, ours(RECORDER_BASE)),
            (102, ours(TRACKER_BASE)),
            (103, format!("{own}_{}", *DEX_TAG)),
            (104, "muhatap_recorder".to_string()),
        ];
        assert_eq!(helpers_to_replace(&alone, &[], false, true, own), vec![104], "only another version");
        assert_eq!(helpers_to_replace(&alone, &[], true, true, own), vec![101, 102, 104]);
        assert_eq!(helpers_to_replace(&alone, &[], false, false, own), vec![101, 104], "nothing takes the recordings");

        let mut shared = alone.clone();
        shared.push((105, format!("muhatap_watcher_laptop_{}", *DEX_TAG)));
        assert_eq!(helpers_to_replace(&shared, &laptop_records, false, false, own), vec![104], "the laptop records");
        let restart = helpers_to_replace(&shared, &laptop_records, true, false, own);
        assert_eq!(restart, vec![102, 104], "a restart does not stop it either");
        assert_eq!(helpers_to_replace(&shared, &laptop_records, true, true, own), vec![101, 102, 104]);
        // A host whose name only starts like ours is another computer; our own watcher is not.
        let mut lookalike = alone.clone();
        lookalike.push((106, format!("{own}x_{}", *DEX_TAG)));
        let lookalike_records = ["desktop4f2kx".to_string()];
        assert_eq!(helpers_to_replace(&lookalike, &lookalike_records, false, false, own), vec![104]);
        // Our own marker never keeps it for us.
        let own_records = ["desktop4f2k".to_string()];
        assert_eq!(helpers_to_replace(&alone, &own_records, false, false, own), vec![101, 104]);
    }

    /// Phone check 1 of round 4: a listed watcher alone does not keep the recorder. With transcription off on both
    /// computers each one saw the other's watcher and kept it, so the phone recorded every call and nothing took them.
    #[test]
    fn the_recorder_stays_only_for_a_connected_computer_that_records() {
        let desktop = "muhatap_watcher_desktop4f2k";
        let laptop = "muhatap_watcher_laptop";
        let procs = vec![
            (101, helper_name(RECORDER_BASE)),
            (102, helper_name(TRACKER_BASE)),
            (103, format!("{desktop}_{}", *DEX_TAG)),
            (104, format!("{laptop}_{}", *DEX_TAG)),
        ];
        // Both computers off: neither has a marker, so each one stops the recorder.
        assert_eq!(helpers_to_replace(&procs, &[], false, false, desktop), vec![101]);
        assert_eq!(helpers_to_replace(&procs, &[], false, false, laptop), vec![101]);
        // Desktop on, laptop off: the laptop keeps it for the desktop, which keeps it too.
        let desktop_records = ["desktop4f2k".to_string()];
        assert!(helpers_to_replace(&procs, &desktop_records, false, false, laptop).is_empty());
        assert!(helpers_to_replace(&procs, &desktop_records, false, true, desktop).is_empty());
        // The desktop's watcher is listed but it left no marker (transcription off, or an older Muhatap): it stops.
        assert_eq!(helpers_to_replace(&procs, &["laptop".to_string()], false, false, laptop), vec![101]);
        // A marker without a listed watcher (a computer that crashed) does not count.
        let without_desktop: Vec<_> = procs.iter().filter(|(pid, _)| *pid != 103).cloned().collect();
        assert_eq!(helpers_to_replace(&without_desktop, &desktop_records, false, false, laptop), vec![101]);
        // An older Muhatap's unversioned watcher name carries the host too.
        assert_eq!(watcher_host("muhatap_watcher_desktop4f2k"), Some("desktop4f2k"));
        assert_eq!(watcher_host(&format!("{laptop}_{}", *DEX_TAG)), Some("laptop"));
        assert_eq!(watcher_host(&helper_name(RECORDER_BASE)), None);
    }

    /// The markers come from the `ls` lines of the helpers' shell call, never from the process listing in the same
    /// output, which can show another computer's command that is removing its marker.
    #[test]
    fn reads_the_recording_markers_from_whole_lines() {
        let out = "  PID ARGS\n\
                   101 muhatap_recorder_1a2b3c4d\n\
                   104 muhatap_watcher_laptop_1a2b3c4d\n\
                   201 sh -c rm -f /data/local/tmp/muhatap_rec_laptop; ps -A -o PID,ARGS\n\
                   /data/local/tmp/muhatap_rec_desktop4f2k\n\
                   /data/local/tmp/muhatap_rec_Bad.Name\n\
                   /data/local/tmp/muhatap_rec_\n";
        assert_eq!(parse_recording_markers(out), vec!["desktop4f2k".to_string()]);
        let procs = parse_helper_processes(out);
        assert_eq!(procs.iter().map(|(p, _)| *p).collect::<Vec<_>>(), vec![101, 104]);
        let failed_touch = "touch: '/data/local/tmp/muhatap_rec_pc': Read-only file system\n";
        assert!(parse_recording_markers(failed_touch).is_empty());
    }

    /// 27.11.2026: a chat that began from an ad is known only by its WhatsApp ID; WhatsApp Business on the phone opened
    /// it from this command.
    #[test]
    fn a_whatsapp_chat_opens_by_its_id_in_whatsapp_business_first() {
        let both = "package:com.whatsapp\npackage:com.whatsapp.w4b\n";
        assert_eq!(whatsapp_package(both), Some("com.whatsapp.w4b"));
        assert_eq!(whatsapp_package("package:com.whatsapp\r\n"), Some("com.whatsapp"));
        assert_eq!(whatsapp_package("package:com.whatsapp.extra\n"), None);
        assert_eq!(whatsapp_package(""), None);
        assert_eq!(
            whatsapp_chat_command("com.whatsapp.w4b", "100000000000001@lid").unwrap(),
            "input keyevent KEYCODE_WAKEUP; am start -n com.whatsapp.w4b/com.whatsapp.Conversation --es jid \
             100000000000001@lid"
        );
        for bad in ["", "@lid", "1@lid; reboot", "905321110001@s.whatsapp.net", "12a@lid", "100000000000001"] {
            assert!(whatsapp_chat_command("com.whatsapp", bad).is_err(), "{bad:?}");
        }
    }

    /// Gate review 3: another computer's marker kept for good a recording this one judged by its own personal list
    /// once that computer quit, and an adb error read as "no other computer".
    #[test]
    fn the_other_computers_are_read_from_their_markers_and_their_age() {
        let now = 1_795_782_442;
        let fresh = now - 3_600;
        let old = now - OTHER_HOST_FRESH_SECS - 1;
        let out = format!(
            "now {now}
             marker {fresh} /data/local/tmp/muhatap_rec_desktop4f2k
             marker {fresh} /data/local/tmp/muhatap_host_desktop4f2k
             marker {old} /data/local/tmp/muhatap_host_laptop
             marker {old} /data/local/tmp/muhatap_rec_retired
             marker {old} /data/local/tmp/muhatap_host_retired
             marker  /data/local/tmp/muhatap_host_nostat
             marker {fresh} /data/local/tmp/muhatap_host_Bad.Name
             marker {fresh} /data/local/tmp/muhatap_host_
             {MARKERS_LISTED}
"
        );
        let hosts = parse_other_hosts(&out, "laptopx").unwrap();
        assert_eq!(hosts.recent, vec!["desktop4f2k".to_string(), "nostat".to_string()]);
        assert_eq!(hosts.stale, vec!["laptop".to_string(), "retired".to_string()]);
        // A quit computer leaves only its host marker; it still counts.
        let quit = format!(
            "now {now}
marker {fresh} /data/local/tmp/muhatap_host_laptop
{MARKERS_LISTED}
"
        );
        assert_eq!(parse_other_hosts(&quit, "desktop4f2k").unwrap().recent, vec!["laptop".to_string()]);
        // Our own markers are not another computer.
        assert_eq!(parse_other_hosts(&quit, "laptop").unwrap(), OtherHosts::default());
        // Without the phone's time every marker is recent.
        let no_now = format!(
            "marker {old} /data/local/tmp/muhatap_host_laptop
{MARKERS_LISTED}
"
        );
        assert_eq!(parse_other_hosts(&no_now, "pc").unwrap().recent, vec!["laptop".to_string()]);
        // The connection's own error text is no listing.
        assert!(
            parse_other_hosts(
                "error: closed
",
                "pc"
            )
            .is_err()
        );
        assert!(parse_other_hosts("", "pc").is_err());
        assert!(
            parse_other_hosts(
                &format!(
                    "now {now}
{MARKERS_LISTED}
"
                ),
                "pc"
            )
            .unwrap()
                == OtherHosts::default()
        );
    }

    #[test]
    fn a_joined_call_skips_the_recordings_backlog() {
        // Twenty minutes in: start 20 s before the end of the shorter channel.
        let twenty_minutes = 20 * 60 * RAW_BYTES_PER_SEC;
        assert_eq!(
            backlog_skip([Some(twenty_minutes), Some(twenty_minutes + 3_201)]),
            twenty_minutes - LIVE_BACKLOG_BYTES
        );
        assert_eq!(backlog_skip([Some(twenty_minutes + 1), None]), twenty_minutes - LIVE_BACKLOG_BYTES);
        // A live text that starts with its call reads everything.
        assert_eq!(backlog_skip([Some(3 * RAW_BYTES_PER_SEC), Some(3 * RAW_BYTES_PER_SEC)]), 0);
        assert_eq!(backlog_skip([None, None]), 0);
        assert_eq!(parse_raw_sizes("38400000\n-\n"), [Some(38_400_000), None]);
        assert_eq!(parse_raw_sizes("-\n640000\n"), [None, Some(640_000)]);
        assert_eq!(parse_raw_sizes(""), [None, None]);
    }

    /// Phone note 4: a live text that starts late on an ordinary call reads from the start, so a long backlog comes
    /// in bounded reads rather than one exec-out that times out on a slow link.
    #[test]
    fn a_read_of_a_growing_recording_is_bounded() {
        assert_eq!(
            read_command("/sdcard/Recordings/Muhatap/call_251127_100000.up.raw", 640_000),
            "tail -c +640001 '/sdcard/Recordings/Muhatap/call_251127_100000.up.raw' 2>/dev/null | head -c 7680000"
        );
        assert_eq!(LIVE_READ_MAX_BYTES % 2, 0, "a read ends on a sample boundary");
    }

    #[test]
    fn only_recordings_may_be_removed() {
        assert!(is_recording_path("/sdcard/Recordings/Muhatap/call_251125_101500.wav"));
        for bad in [
            "/sdcard/Recordings/Muhatap/call_251125_101500.up.raw",
            "/sdcard/Recordings/Muhatap/.nomedia",
            "/sdcard/Recordings/Muhatap/sub/call_1.wav",
            "/sdcard/Recordings/Muhatap/call_..wav",
            "/sdcard/Recordings/Muhatap/call_1 2.wav",
            "/sdcard/Recordings/Muhatap/call_1';rm -rf x;'.wav",
            "/sdcard/Recordings/Muhatapx/call_1.wav",
            "/sdcard/DCIM/call_1.wav",
            "",
        ] {
            assert!(!is_recording_path(bad), "{bad}");
        }
    }

    #[test]
    fn embedded_dex_is_present() {
        assert!(PHONE_DEX.starts_with(b"dex\n"));
    }

    #[test]
    fn dial_command_is_strict() {
        assert_eq!(
            dial_command("+905321110001", DialMode::Dial).unwrap(),
            "am start -a android.intent.action.DIAL -d tel:+905321110001"
        );
        assert!(
            dial_command("05321110001", DialMode::Call).unwrap().contains("android.intent.action.CALL -d tel:0532")
        );
        assert!(dial_command("+905321110001", DialMode::Off).is_err());
        for bad in ["", "+90 532", "123", "+9053; reboot", "tel:+90532111", "+90532111000a"] {
            assert!(dial_command(bad, DialMode::Dial).is_err(), "{bad}");
        }
    }
}
