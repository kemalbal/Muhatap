//! Updates from the public GitHub releases of [`REPOSITORY`]; no account or token is needed.
//!
//! - [`release`]: asks the REST API for the releases and picks the newest complete one above the running version
//!   (semver; betas only when asked for).
//! - [`install`]: downloads the zip and its `.sha256` from the release-download address, verifies the zip and swaps
//!   `muhatap.exe` and `muhatap-cli.exe`, keeping the previous ones as `.old`.
//! - [`Updater`]: a background thread that checks at start and every few hours, installs when the user says so, and
//!   deletes the previous version only after the new one has run for [`CONFIRM_AFTER`].
//! - Restart: the old process starts the new one and watches it for [`WATCH_FOR`]; when it fails at once, the
//!   previous version is put back and started again ([`relaunch_if_scheduled`]).
//!
//! Nothing here runs git or any other program but Muhatap itself; HTTPS goes through `ureq` like the setup downloads.

pub mod install;
pub mod release;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use semver::Version;
use serde::{Deserialize, Serialize};

pub use self::release::{Candidate, CheckError, Found, Source};
use crate::paths::Paths;
use crate::setup::download::Progress;

/// The repository whose releases are installed. Muhatap 0.1.0 has this name compiled in, so it must not change.
pub const REPOSITORY: &str = "github.com/kemalbal/Muhatap";

/// `(owner, name)` of [`REPOSITORY`].
pub fn repository() -> (&'static str, &'static str) {
    REPOSITORY
        .strip_prefix("github.com/")
        .and_then(|p| p.split_once('/'))
        .expect("REPOSITORY is github.com/<owner>/<name>")
}

/// How often the automatic check runs while Muhatap is open.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The first automatic check waits this long after start, so it does not compete with the start itself.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(20);
/// How long a freshly updated Muhatap must run (window and core up) before the previous version is deleted.
pub const CONFIRM_AFTER: Duration = Duration::from_secs(60);
/// How long the old process watches the new one after starting it; a failed exit in this time rolls back.
pub const WATCH_FOR: Duration = Duration::from_secs(20);
/// For this long after a start by an update, a failure ends the process at once instead of waiting on the error box
/// ([`fail_without_box`]). Shorter than [`WATCH_FOR`]: the watch also covers loading the new exe and its exit.
const QUIET_FAILURE_FOR: Duration = Duration::from_secs(15);
/// How long a failing start after an update waits to see that the process that started it stays: a version that
/// watches stays for the whole [`WATCH_FOR`], a build from before the watch (0.1.0) exits right after the start.
const WATCHER_GRACE: Duration = Duration::from_secs(1);
const _: () = assert!(
    QUIET_FAILURE_FOR.as_secs() + WATCHER_GRACE.as_secs() + 3 <= WATCH_FOR.as_secs(),
    "the watcher must still see the exit"
);
/// In the program folder while an update is not confirmed yet: `version`, `from`, `time` (TOML).
pub const PENDING_FILE: &str = "update-pending";
/// Left by a rollback for the restored version, which shows it once in Settings > Updates.
pub const ROLLED_BACK_FILE: &str = "update-rolled-back";

/// `[update]` in `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateSettings {
    /// Check at start and every few hours.
    pub auto_check: bool,
    /// Count pre-releases (betas) too.
    pub beta: bool,
}

impl Default for UpdateSettings {
    /// Betas are on by default only while the running version is itself a beta: a tester keeps getting the next
    /// beta, someone on a final release gets final releases.
    fn default() -> Self {
        Self { auto_check: true, beta: !release::current_version().pre.is_empty() }
    }
}

/// Why Muhatap restarts after the exes on disk changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restart {
    /// A new version was installed; the restart watches it and rolls back if it fails at once.
    Update(Version),
    /// The previous version was put back from Settings (`to` when known).
    Revert { to: Option<Version> },
}

/// Where an install stands.
#[derive(Debug, Clone, Default)]
pub enum InstallState {
    #[default]
    Idle,
    /// Downloading, verifying or swapping; the progress is shared with the UI.
    Running(Arc<Progress>),
    /// `error` is set when the cause is one the UI can name in the user's language; `detail` is for the log.
    Failed { error: Option<CheckError>, detail: String },
    /// The exes on disk changed; Muhatap restarts as soon as no call is open.
    Installed(Restart),
}

/// What the settings and the banner show.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub checking: bool,
    pub last_check: Option<DateTime<Local>>,
    pub last: Option<Result<Found, CheckError>>,
    pub install: InstallState,
    /// The program folder is not writable: the release is offered for installing by hand instead.
    pub protected: bool,
    /// The update to this version failed at its first start and the previous version was put back.
    pub rolled_back: Option<String>,
    /// The previous version is still kept (`muhatap.exe.old`), so it can be put back.
    pub can_revert: bool,
    /// The version before the last update, when the update marker names it.
    pub previous: Option<Version>,
    /// Putting the previous version back failed (the detail is in the log).
    pub revert_failed: bool,
}

impl Status {
    /// The release on offer, from the last check.
    pub fn available(&self) -> Option<&Candidate> {
        match &self.last {
            Some(Ok(Found::Newer(c))) => Some(c),
            _ => None,
        }
    }

    /// The release to offer: the one on offer, unless it is the version that failed at its first start and was
    /// rolled back (offering it again would only repeat the failure). The banner and the tray's "Update available"
    /// both use it, so the tray never opens a window that offers nothing.
    pub fn offer(&self) -> Option<&Candidate> {
        let failed = |c: &Candidate| {
            self.rolled_back.as_deref().is_some_and(|v| Version::parse(v).is_ok_and(|v| v == c.version))
        };
        self.available().filter(|c| !failed(c))
    }
}

/// Delays of the worker; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub first_check: Duration,
    pub confirm_after: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { first_check: FIRST_CHECK_AFTER, confirm_after: CONFIRM_AFTER }
    }
}

enum Msg {
    Settings(UpdateSettings),
    Check(UpdateSettings),
    Install,
    Revert,
}

/// The update worker: owns a thread that checks and installs, and the shared [`Status`].
pub struct Updater {
    status: Arc<Mutex<Status>>,
    tx: Sender<Msg>,
}

/// What the worker thread needs.
struct Worker {
    status: Arc<Mutex<Status>>,
    source: Source,
    /// The folder holding `muhatap.exe`; None when it is unknown (nothing can be installed).
    install_dir: Option<PathBuf>,
    current: Version,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

impl Updater {
    /// Starts the worker for the real repository and the running program's folder. Also removes the GitHub token
    /// the private beta used, which nothing reads any more.
    pub fn start(paths: &Paths, settings: UpdateSettings, repaint: Arc<dyn Fn() + Send + Sync>) -> Self {
        let install_dir = program_dir();
        forget_old_token(paths, install_dir.as_deref());
        Self::start_with(
            Source::github(),
            install_dir,
            release::current_version(),
            settings,
            Timing::default(),
            repaint,
        )
    }

    /// [`Updater::start`] with every input given (tests).
    pub fn start_with(
        source: Source,
        install_dir: Option<PathBuf>,
        current: Version,
        settings: UpdateSettings,
        timing: Timing,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut status = Status::default();
        let mut confirm_at = None;
        if let Some(dir) = &install_dir {
            status.rolled_back = take_rolled_back(dir);
            status.can_revert = install::has_previous(dir);
            if let Some(pending) = read_pending(dir) {
                status.previous = pending.from.as_deref().and_then(|v| Version::parse(v).ok());
                confirm_at = Some(Instant::now() + timing.confirm_after);
            }
        }
        let status = Arc::new(Mutex::new(status));
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker = Worker { status: status.clone(), source, install_dir, current, repaint };
        let spawned = std::thread::Builder::new()
            .name("muhatap-update".into())
            .spawn(move || worker.run(&rx, settings, timing.first_check, confirm_at));
        if let Err(e) = spawned {
            log::warn!("update: no worker thread: {e}");
        }
        Self { status, tx }
    }

    pub fn status(&self) -> Status {
        self.lock().clone()
    }

    /// The saved settings changed (auto check, beta).
    pub fn set_settings(&self, s: UpdateSettings) {
        let _ = self.tx.send(Msg::Settings(s));
    }

    /// Checks now with `s` (the form's switches, saved or not).
    pub fn check_now(&self, s: UpdateSettings) {
        self.lock().checking = true;
        let _ = self.tx.send(Msg::Check(s));
    }

    /// Downloads and installs the release on offer. Only on the user's click; the caller makes sure no call is open.
    pub fn install(&self) {
        let _ = self.tx.send(Msg::Install);
    }

    /// Puts the previous version back (after the user confirmed); Muhatap then restarts into it.
    pub fn revert(&self) {
        let _ = self.tx.send(Msg::Revert);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Puts the status in a given shape (UI tests).
    #[cfg(test)]
    pub(crate) fn edit_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.lock());
    }
}

/// When the next automatic check may run after `result`: at GitHub's reset time when the request limit was hit
/// (at least a minute away), otherwise after [`CHECK_EVERY`].
pub(crate) fn next_check_delay(result: &Result<Found, CheckError>, now: DateTime<Local>) -> Duration {
    match result {
        Err(CheckError::RateLimited { until }) => {
            (*until - now).to_std().unwrap_or_default().max(Duration::from_secs(60))
        }
        _ => CHECK_EVERY,
    }
}

impl Worker {
    fn lock(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(self, rx: &Receiver<Msg>, mut settings: UpdateSettings, first_check: Duration, confirm: Option<Instant>) {
        let mut next = Instant::now() + first_check;
        // Set while GitHub's request limit is used up: no automatic check before then.
        let mut limited: Option<Instant> = None;
        let mut confirm_at = confirm;
        loop {
            let now = Instant::now();
            if confirm_at.is_some_and(|at| now >= at) {
                confirm_at = None;
                self.confirm();
                continue;
            }
            if settings.auto_check && now >= next {
                let delay = self.check(settings.beta);
                (next, limited) = after_check(delay, &self.lock().last);
                continue;
            }
            let mut wait = if settings.auto_check { next - now } else { Duration::from_secs(3600) };
            if let Some(at) = confirm_at {
                wait = wait.min(at - now);
            }
            match rx.recv_timeout(wait) {
                Ok(Msg::Settings(s)) => {
                    // Turning the check on, or changing what counts after a check, asks again soon.
                    let turned_on = s.auto_check && !settings.auto_check;
                    let beta_changed = s.beta != settings.beta && self.lock().last.is_some();
                    if s.auto_check && (turned_on || beta_changed) {
                        let soon = Instant::now() + Duration::from_secs(2);
                        next = limited.map_or(soon, |at| at.max(soon));
                    }
                    settings = s;
                }
                Ok(Msg::Check(s)) => {
                    let delay = self.check(s.beta);
                    (next, limited) = after_check(delay, &self.lock().last);
                }
                Ok(Msg::Install) => self.install(),
                Ok(Msg::Revert) => self.revert(),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    /// Checks once and returns how long the next automatic check waits.
    fn check(&self, beta: bool) -> Duration {
        self.lock().checking = true;
        (self.repaint)();
        let result = release::check(&self.source, &self.current, beta);
        match &result {
            Ok(Found::Newer(c)) => log::info!("update: {} available ({}, beta: {})", c.version, c.tag, c.beta),
            Ok(Found::UpToDate { latest }) => {
                let latest = latest.as_ref().map_or_else(|| "none".to_string(), Version::to_string);
                log::info!("update: up to date ({}; newest release counted: {latest})", self.current);
            }
            Err(CheckError::RateLimited { until }) => {
                log::warn!(
                    "update check: GitHub request limit reached; next automatic check after {}",
                    until.format("%H:%M")
                );
            }
            Err(e) => log::warn!("update check failed: {e}"),
        }
        let delay = next_check_delay(&result, Local::now());
        // Probed only when there is something to install, so the message comes before any download.
        let protected =
            matches!(result, Ok(Found::Newer(_))) && self.install_dir.as_deref().is_some_and(|d| !install::writable(d));
        if protected {
            log::warn!("update: the program folder is not writable; the update is offered for installing by hand");
        }
        {
            let mut st = self.lock();
            st.checking = false;
            st.last_check = Some(Local::now());
            st.last = Some(result);
            st.protected = protected;
        }
        (self.repaint)();
        delay
    }

    fn install(&self) {
        let Some(cand) = self.lock().available().cloned() else { return };
        if matches!(self.lock().install, InstallState::Running(_) | InstallState::Installed(_)) {
            return;
        }
        let progress = Arc::new(Progress::default());
        self.lock().install = InstallState::Running(progress.clone());
        (self.repaint)();
        log::info!("update: installing {} ({})", cand.version, cand.zip.name);
        let result = (|| {
            let Some(dir) = &self.install_dir else { anyhow::bail!("the program folder is unknown") };
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
            let work = std::env::temp_dir().join(format!("muhatap-update-{}-{stamp}", std::process::id()));
            install::install(&self.source, &cand, dir, &work, &progress)?;
            // Also written here, not only by the new process: should Muhatap be started some other way first (a
            // reboot before the restart), the previous version is still kept until the new one has proven itself.
            let pending = Pending::now(&cand.version, Some(&self.current));
            if let Err(e) = write_pending(dir, &pending) {
                log::warn!("update: could not write {PENDING_FILE}: {e}");
            }
            Ok(dir.clone())
        })();
        let state = match result {
            Ok(dir) => {
                log::info!("update: {} installed; Muhatap restarts when no call is open", cand.version);
                set_pending_restart(Restart::Update(cand.version.clone()));
                let mut st = self.lock();
                st.can_revert = install::has_previous(&dir);
                st.previous = Some(self.current.clone());
                InstallState::Installed(Restart::Update(cand.version.clone()))
            }
            Err(e) => {
                log::warn!("update install failed: {e:#}");
                let error = e.chain().find_map(|c| c.downcast_ref::<CheckError>()).cloned();
                InstallState::Failed { error, detail: format!("{e:#}") }
            }
        };
        self.lock().install = state;
        (self.repaint)();
    }

    /// "Return to previous version": the `.old` exes take their names back and Muhatap restarts into them.
    fn revert(&self) {
        let Some(dir) = &self.install_dir else { return };
        if matches!(self.lock().install, InstallState::Running(_) | InstallState::Installed(_)) {
            return;
        }
        match install::restore_previous(dir) {
            Ok(()) => {
                let _ = fs::remove_file(dir.join(PENDING_FILE));
                let to = self.lock().previous.clone();
                let shown = to.as_ref().map_or_else(|| "the previous version".to_string(), Version::to_string);
                log::info!("update: {} put back on request; restarting", shown);
                set_pending_restart(Restart::Revert { to: to.clone() });
                let mut st = self.lock();
                st.can_revert = false;
                st.revert_failed = false;
                st.install = InstallState::Installed(Restart::Revert { to });
            }
            Err(e) => {
                log::warn!("update: the previous version could not be put back: {e:#}");
                self.lock().revert_failed = true;
            }
        }
        (self.repaint)();
    }

    /// The new version has run for [`CONFIRM_AFTER`]: the previous one and the marker go.
    fn confirm(&self) {
        let Some(dir) = &self.install_dir else { return };
        if matches!(self.lock().install, InstallState::Installed(_)) {
            return; // another swap waits for its restart; its files are not ours to delete
        }
        let removed = install::cleanup(dir);
        let _ = fs::remove_file(dir.join(PENDING_FILE));
        log::info!(
            "update: {} has run for {} s without trouble; removed {removed} file(s) of the previous version",
            self.current,
            CONFIRM_AFTER.as_secs()
        );
        self.lock().can_revert = install::has_previous(dir);
        (self.repaint)();
    }
}

/// The next automatic check time after a check that asked to wait `delay`, and whether that wait is GitHub's limit.
fn after_check(delay: Duration, last: &Option<Result<Found, CheckError>>) -> (Instant, Option<Instant>) {
    let next = Instant::now() + delay;
    let limited = matches!(last, Some(Err(CheckError::RateLimited { .. }))).then_some(next);
    (next, limited)
}

/// Deletes `secrets\github-token.bin`, the token the private beta used (DPAPI-encrypted), and the `secrets` folder
/// when nothing else is in it. Updates need no token since the repository is public.
fn forget_old_token(paths: &Paths, install_dir: Option<&Path>) {
    let mut dirs: Vec<PathBuf> = paths.config_file.parent().map(Path::to_path_buf).into_iter().collect();
    dirs.extend(install_dir.map(Path::to_path_buf).filter(|d| !dirs.contains(d)));
    for base in dirs {
        let secrets = base.join("secrets");
        let file = secrets.join("github-token.bin");
        if !file.is_file() {
            continue;
        }
        match fs::remove_file(&file) {
            Ok(()) => {
                let _ = fs::remove_dir(&secrets); // only when empty
                log::info!(
                    "update: removed the GitHub token of the private beta ({}); updates need none",
                    file.display()
                );
            }
            Err(e) => log::warn!("update: could not remove {}: {e}", file.display()),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The update marker

/// The content of [`PENDING_FILE`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    /// The version that was installed.
    #[serde(default)]
    version: String,
    /// The version it replaced, when the installer knew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default)]
    time: String,
}

impl Pending {
    fn now(version: &Version, from: Option<&Version>) -> Self {
        Self { version: version.to_string(), from: from.map(Version::to_string), time: Local::now().to_rfc3339() }
    }
}

/// The marker, or None when there is none. A marker that cannot be read still counts (its fields are empty).
fn read_pending(dir: &Path) -> Option<Pending> {
    let text = fs::read_to_string(dir.join(PENDING_FILE)).ok()?;
    Some(toml::from_str(&text).unwrap_or_default())
}

fn write_pending(dir: &Path, pending: &Pending) -> std::io::Result<()> {
    let text = toml::to_string(pending).map_err(std::io::Error::other)?;
    fs::write(dir.join(PENDING_FILE), text)
}

/// The rollback note left for this start, removed once read so it shows in one session only.
fn take_rolled_back(dir: &Path) -> Option<String> {
    let file = dir.join(ROLLED_BACK_FILE);
    let text = fs::read_to_string(&file).ok()?;
    let _ = fs::remove_file(&file);
    let version = text.trim().to_string();
    Some(if version.is_empty() { "?".into() } else { version })
}

// ---------------------------------------------------------------------------------------------------------------------
// Restart

/// The folder of the running exe.
fn program_dir() -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf))
}

/// Set by the worker together with [`InstallState::Installed`]; taken by [`schedule_relaunch`].
static PENDING_RESTART: Mutex<Option<Restart>> = Mutex::new(None);

/// Set by the UI when it closes for an update; `main` starts the new exe after the old one has let go.
static RELAUNCH: Mutex<Option<(PathBuf, Restart)>> = Mutex::new(None);

fn set_pending_restart(restart: Restart) {
    *PENDING_RESTART.lock().unwrap_or_else(PoisonError::into_inner) = Some(restart);
}

/// The argument that tells the new process it was started by an update.
pub const AFTER_UPDATE_ARG: &str = "--after-update";

/// Set by [`note_start`] when this process was started by an update: when, and the id of the process that started
/// it (given after [`AFTER_UPDATE_ARG`]), which may be watching this start.
static STARTED_BY_UPDATE: OnceLock<(Instant, Option<u32>)> = OnceLock::new();

/// Called first thing in `main`: remembers whether an update started this process, and which process did.
pub fn note_start(args: &[String]) {
    if let Some(i) = args.iter().position(|a| a == AFTER_UPDATE_ARG) {
        let _ = STARTED_BY_UPDATE.set((Instant::now(), starter_pid(args.get(i + 1))));
    }
}

/// The process id given after [`AFTER_UPDATE_ARG`]; None when it is missing, not a number, or 0 (no process).
fn starter_pid(arg: Option<&String>) -> Option<u32> {
    arg.and_then(|a| a.parse().ok()).filter(|&pid| pid != 0)
}

/// True when a failure at start must end the process at once rather than show the blocking error box: the previous
/// version watches this start for [`WATCH_FOR`] and puts itself back when it ends with an error (the restored
/// version then says the update failed). A box left open past the watch would keep the broken version installed,
/// and every later start would show the same box with no way back. A build from before the watch (0.1.0) also
/// starts the new version with [`AFTER_UPDATE_ARG`] but exits at once: then nobody would roll back, so the box shows.
/// Deciding that can take [`WATCHER_GRACE`].
pub fn fail_without_box() -> bool {
    let started = STARTED_BY_UPDATE.get();
    quiet_failure(started.map(|(at, _)| at.elapsed()), || started.and_then(|s| s.1).is_some_and(watcher_stays))
}

/// `since_start`: how long ago this process was started by an update, None when it was not; `watched`: whether the
/// process that started it is still there to roll back (asked only within the watch, since it may wait).
fn quiet_failure(since_start: Option<Duration>, watched: impl FnOnce() -> bool) -> bool {
    since_start.is_some_and(|d| d < QUIET_FAILURE_FOR) && watched()
}

/// Whether process `pid`, the one that started this process after an update, watches this start: it still runs
/// after [`WATCHER_GRACE`].
#[cfg(windows)]
fn watcher_stays(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the pseudo handle of this process needs no closing.
    let Some(this_started) = (unsafe { created(GetCurrentProcess()) }) else { return false };
    runs_from_before(pid, this_started, WATCHER_GRACE)
}

#[cfg(not(windows))]
fn watcher_stays(pid: u32) -> bool {
    // No error box is shown here, only a line on stderr: a visible process counts as the watcher.
    std::thread::sleep(WATCHER_GRACE);
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Whether process `pid` was started no later than `since` (a FILETIME, as [`created`] gives) and still runs after
/// `grace`. A process started later is not the one that started this process: it only took over the id of one that
/// has ended.
#[cfg(windows)]
fn runs_from_before(pid: u32, since: u64, grace: Duration) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    let wait_ms = u32::try_from(grace.as_millis()).unwrap_or(u32::MAX);
    // SAFETY: plain Win32 calls on a process id; the handle is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let from_before = created(handle).is_some_and(|t| t <= since);
        let runs = from_before && WaitForSingleObject(handle, wait_ms) == WAIT_TIMEOUT;
        CloseHandle(handle);
        runs
    }
}

/// When `process` was started, as a FILETIME (100 ns steps since 1601).
///
/// # Safety
/// `process` must be a valid process handle with query access.
#[cfg(windows)]
unsafe fn created(process: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut start, mut end, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the caller's handle; four writable FILETIMEs.
    let ok = unsafe { GetProcessTimes(process, &raw mut start, &raw mut end, &raw mut kernel, &raw mut user) } != 0;
    ok.then(|| (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

/// Asks `main` to start the freshly installed (or restored) `muhatap.exe` once this process is done.
pub fn schedule_relaunch() {
    let Some(dir) = program_dir() else { return };
    let restart = PENDING_RESTART.lock().unwrap_or_else(PoisonError::into_inner).take();
    let restart = restart.unwrap_or(Restart::Revert { to: None });
    *RELAUNCH.lock().unwrap_or_else(PoisonError::into_inner) = Some((dir, restart));
}

/// How the new process did while the old one watched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Still running at the end of the watch: the update stands (it is confirmed later, after [`CONFIRM_AFTER`]).
    Running,
    /// Closed with exit code 0 (the user quit, or another instance was already running).
    Exited,
    /// Ended with a non-zero code (a panic is 101, a crash an NTSTATUS), or no code at all: roll back.
    Failed(Option<i32>),
}

/// `exit` is None while the process runs, else its exit code.
pub(crate) fn verdict(exit: Option<Option<i32>>) -> Verdict {
    match exit {
        None => Verdict::Running,
        Some(Some(0)) => Verdict::Exited,
        Some(code) => Verdict::Failed(code),
    }
}

/// Waits up to `limit` for `child` to exit.
fn watch(child: &mut Child, limit: Duration) -> Verdict {
    let end = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return verdict(Some(status.code())),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => return verdict(None),
            Err(e) => {
                log::warn!("update: cannot watch the new process: {e}");
                return Verdict::Running;
            }
        }
    }
}

/// Called by `main` after the window has closed: starts the new version if an update asked for it. After an
/// update the new process is watched for [`WATCH_FOR`]; if it cannot start or exits with an error in that time, the
/// previous version is put back and started instead, and it shows "the update failed and was rolled back".
pub fn relaunch_if_scheduled() {
    let Some((dir, restart)) = RELAUNCH.lock().unwrap_or_else(PoisonError::into_inner).take() else { return };
    let exe = dir.join(install::EXES[0]);
    let Restart::Update(version) = restart else {
        match std::process::Command::new(&exe).spawn() {
            Ok(_) => log::info!("update: started the previous version again ({})", exe.display()),
            Err(e) => log::warn!("update: could not start {}: {e}", exe.display()),
        }
        return;
    };
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg(AFTER_UPDATE_ARG).arg(std::process::id().to_string());
    let verdict = match cmd.spawn() {
        Ok(mut child) => {
            log::info!("update: started {} ({version}); watching it for {} s", exe.display(), WATCH_FOR.as_secs());
            watch(&mut child, WATCH_FOR)
        }
        Err(e) => {
            log::error!("update: could not start {}: {e}", exe.display());
            Verdict::Failed(None)
        }
    };
    match verdict {
        Verdict::Running => {
            log::info!("update: {version} is running; the previous version stays until it is confirmed")
        }
        Verdict::Exited => log::info!("update: {version} closed normally right after its start"),
        Verdict::Failed(code) => roll_back(&dir, &version, code),
    }
}

/// The new version failed at its first start: put the previous one back, leave the note and start it.
fn roll_back(dir: &Path, version: &Version, code: Option<i32>) {
    let code = code.map_or_else(|| "no exit code".to_string(), |c| format!("exit code {c:#x}"));
    log::error!("update: {version} failed at its first start ({code}); putting the previous version back");
    if let Err(e) = restore_after_failure(dir, version) {
        log::error!("update: the previous version could not be put back: {e:#}");
        return;
    }
    let exe = dir.join(install::EXES[0]);
    match std::process::Command::new(&exe).spawn() {
        Ok(_) => log::info!("update: rolled back from {version}; started the previous version"),
        Err(e) => log::error!("update: rolled back from {version}, but could not start {}: {e}", exe.display()),
    }
}

/// The file part of a rollback: the previous exes take their names back, the marker goes and the note for the
/// restored version's start is written.
fn restore_after_failure(dir: &Path, version: &Version) -> anyhow::Result<()> {
    install::restore_previous(dir)?;
    let _ = fs::remove_file(dir.join(PENDING_FILE));
    if let Err(e) = fs::write(dir.join(ROLLED_BACK_FILE), version.to_string()) {
        log::warn!("update: could not write {ROLLED_BACK_FILE}: {e}");
    }
    Ok(())
}

/// What the start of a process does with the files of an earlier update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartAction {
    /// Started by an update: write the marker and keep the previous version until this one is confirmed.
    MarkPending,
    /// An update is still unconfirmed (an earlier start ended too soon): keep the previous version.
    KeepPrevious,
    /// Nothing pending: remove what earlier updates left (`.old`, `.bad`, stray `.new`).
    Cleanup,
}

pub(crate) fn start_action(after_update: bool, pending: bool) -> StartAction {
    match (after_update, pending) {
        (true, _) => StartAction::MarkPending,
        (false, true) => StartAction::KeepPrevious,
        (false, false) => StartAction::Cleanup,
    }
}

/// Start of a process. After an update (`--after-update <pid>`) the `.old` files are kept and [`PENDING_FILE`] is
/// written; the [`Updater`] deletes both once this version has run for [`CONFIRM_AFTER`]. Otherwise the files an
/// earlier update left are removed, unless an update is still unconfirmed.
pub fn after_start(args: &[String]) {
    let Some(dir) = program_dir() else { return };
    let after_update = args.iter().any(|a| a == AFTER_UPDATE_ARG);
    let pending = read_pending(&dir);
    let version = env!("CARGO_PKG_VERSION");
    match start_action(after_update, pending.is_some()) {
        StartAction::MarkPending => {
            let current = release::current_version();
            let from = pending.and_then(|p| p.from).and_then(|v| Version::parse(&v).ok());
            match write_pending(&dir, &Pending::now(&current, from.as_ref())) {
                Ok(()) => log::info!("Muhatap {version} started after an update; the previous version is kept for now"),
                Err(e) => log::warn!("Muhatap {version} started after an update; {PENDING_FILE} not written: {e}"),
            }
        }
        StartAction::KeepPrevious => log::info!("update to {version} not confirmed yet; the previous version is kept"),
        StartAction::Cleanup => {
            let n = install::cleanup(&dir);
            if n > 0 {
                log::info!("update: removed {n} file(s) left by an earlier update");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_until(updater: &Updater, what: &str, ok: impl Fn(&Status) -> bool) -> Status {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let st = updater.status();
            if ok(&st) {
                return st;
            }
            assert!(Instant::now() < end, "timed out waiting for {what}: {st:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn timing(first_check: Duration) -> Timing {
        Timing { first_check, confirm_after: Duration::from_secs(3600) }
    }

    const OFF: UpdateSettings = UpdateSettings { auto_check: false, beta: true };

    #[test]
    fn the_repository_splits_into_owner_and_name() {
        let (owner, name) = repository();
        assert_eq!(format!("github.com/{owner}/{name}"), REPOSITORY);
        assert!(!owner.is_empty() && !name.contains('/'));
    }

    #[test]
    fn betas_are_on_by_default_only_while_running_a_beta() {
        let running_beta = !release::current_version().pre.is_empty();
        assert_eq!(UpdateSettings::default(), UpdateSettings { auto_check: true, beta: running_beta });
        let s: UpdateSettings = toml::from_str("beta = false").unwrap();
        assert_eq!(s, UpdateSettings { auto_check: true, beta: false });
        let s: UpdateSettings = toml::from_str("auto_check = false").unwrap();
        assert_eq!(s, UpdateSettings { auto_check: false, beta: running_beta });
    }

    #[test]
    fn a_rate_limit_delays_the_next_automatic_check_until_the_reset() {
        let now = Local::now();
        let until = now + chrono::Duration::minutes(15);
        assert_eq!(next_check_delay(&Err(CheckError::RateLimited { until }), now), Duration::from_secs(900));
        let past = now - chrono::Duration::minutes(5);
        let soon = next_check_delay(&Err(CheckError::RateLimited { until: past }), now);
        assert_eq!(soon, Duration::from_secs(60), "never sooner than a minute");
        assert_eq!(next_check_delay(&Err(CheckError::Network("x".into())), now), CHECK_EVERY);
        assert_eq!(next_check_delay(&Ok(Found::UpToDate { latest: None }), now), CHECK_EVERY);
    }

    #[test]
    fn a_failed_start_rolls_back_and_a_clean_or_running_one_does_not() {
        assert_eq!(verdict(None), Verdict::Running);
        assert_eq!(verdict(Some(Some(0))), Verdict::Exited);
        assert_eq!(verdict(Some(Some(101))), Verdict::Failed(Some(101)), "a panic");
        assert_eq!(verdict(Some(Some(0xC000_0005_u32 as i32))), Verdict::Failed(Some(0xC000_0005_u32 as i32)));
        assert_eq!(verdict(Some(None)), Verdict::Failed(None));
    }

    /// update-release.1: a start by an update that fails within the watch ends at once, so the watcher rolls back;
    /// any other start, or a failure after the watch, still shows the error box.
    #[test]
    fn a_failure_right_after_an_update_skips_the_box_so_the_watcher_rolls_back() {
        let watched = || true;
        assert!(quiet_failure(Some(Duration::ZERO), watched));
        assert!(quiet_failure(Some(Duration::from_secs(10)), watched));
        assert!(!quiet_failure(Some(QUIET_FAILURE_FOR), watched), "past the watch nobody would roll back");
        assert!(!quiet_failure(None, watched), "a normal start shows the box");
    }

    /// update note 1: a build from before the watch also passes `--after-update <pid>` but exits at once; with
    /// nobody left to roll back, the failure shows the box. Nobody is asked outside the watch (asking may wait).
    #[test]
    fn a_failure_after_an_update_shows_the_box_when_nobody_watches() {
        assert!(!quiet_failure(Some(Duration::ZERO), || false));
        assert!(!quiet_failure(None, || panic!("asked on a normal start")));
        assert!(!quiet_failure(Some(QUIET_FAILURE_FOR), || panic!("asked past the watch")));
        let arg = |s: &str| Some(s.to_string());
        assert_eq!(starter_pid(arg("4242").as_ref()), Some(4242));
        assert_eq!(starter_pid(arg("0").as_ref()), None, "0 is no process");
        assert_eq!(starter_pid(arg("--minimized").as_ref()), None);
        assert_eq!(starter_pid(None), None);
    }

    /// update note 1: the watcher is a process that ran before this one and still runs after the grace; one that has
    /// ended does not watch, nor does a newer process that took over the id.
    #[cfg(windows)]
    #[test]
    fn only_a_running_older_process_counts_as_the_watcher() {
        let grace = Duration::from_millis(50);
        assert!(runs_from_before(std::process::id(), u64::MAX, grace), "a running process from before");
        assert!(!runs_from_before(std::process::id(), 0, grace), "started after this one: a reused id");
        let mut ended = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        ended.wait().unwrap();
        // `ended` still holds its handle, so the id cannot go to another process yet.
        assert!(!runs_from_before(ended.id(), u64::MAX, grace), "a process that has ended");
        assert!(!runs_from_before(0, u64::MAX, grace), "no such process");
        assert!(watcher_stays(std::process::id()), "this process runs from before itself");
    }

    /// update note 2: the tray's "Update available" and the banner leave out the release that was just rolled back;
    /// a newer one is offered again.
    #[test]
    fn a_rolled_back_release_is_not_offered_again() {
        let asset = |name: &str| release::Asset { name: name.into(), url: String::new(), size: 1 };
        let found = |v: &str| {
            Some(Ok(Found::Newer(Candidate {
                version: Version::parse(v).unwrap(),
                tag: format!("v{v}"),
                beta: true,
                page: String::new(),
                zip: asset("a.zip"),
                sha256: asset("a.zip.sha256"),
            })))
        };
        let mut st = Status { last: found("0.2.0-beta.2"), ..Status::default() };
        assert_eq!(st.offer().map(|c| c.version.to_string()).as_deref(), Some("0.2.0-beta.2"));
        st.rolled_back = Some("0.2.0-beta.2".into());
        assert!(st.available().is_some(), "the check still found it");
        assert_eq!(st.offer(), None, "but it failed at its first start");
        st.last = found("0.2.0-beta.3");
        assert_eq!(st.offer().map(|c| c.version.to_string()).as_deref(), Some("0.2.0-beta.3"));
        st.rolled_back = Some("not a version".into());
        assert!(st.offer().is_some(), "an unreadable note hides nothing");
    }

    #[test]
    fn the_previous_version_is_kept_while_an_update_is_unconfirmed() {
        assert_eq!(start_action(true, false), StartAction::MarkPending);
        assert_eq!(start_action(true, true), StartAction::MarkPending);
        assert_eq!(start_action(false, true), StartAction::KeepPrevious);
        assert_eq!(start_action(false, false), StartAction::Cleanup);
    }

    #[test]
    fn the_marker_round_trips_and_a_damaged_one_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_pending(dir.path()), None);
        let p = Pending::now(&Version::parse("0.2.0-beta.1").unwrap(), Some(&Version::new(0, 1, 0)));
        write_pending(dir.path(), &p).unwrap();
        assert_eq!(read_pending(dir.path()), Some(p));
        fs::write(dir.path().join(PENDING_FILE), "not = [toml").unwrap();
        assert_eq!(read_pending(dir.path()), Some(Pending::default()));
    }

    #[test]
    fn the_old_beta_token_is_removed_with_its_empty_folder() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path().join("cfg"), dir.path().join("local"));
        let cfg_dir = paths.config_file.parent().unwrap().to_path_buf();
        let secrets = cfg_dir.join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::write(secrets.join("github-token.bin"), b"fake encrypted blob").unwrap();
        // A second copy in the program folder, next to another file that must stay.
        let inst = dir.path().join("inst");
        fs::create_dir_all(inst.join("secrets")).unwrap();
        fs::write(inst.join("secrets").join("github-token.bin"), b"fake").unwrap();
        fs::write(inst.join("secrets").join("other.txt"), b"keep").unwrap();
        forget_old_token(&paths, Some(&inst));
        assert!(!secrets.exists(), "the empty secrets folder goes too");
        assert!(!inst.join("secrets").join("github-token.bin").exists());
        assert!(inst.join("secrets").join("other.txt").exists());
        forget_old_token(&paths, Some(&inst)); // nothing left: no error
    }

    #[test]
    fn the_check_needs_no_token_and_a_dead_server_is_reported() {
        // Nothing listens on the port: the check runs anonymously and reports the network error.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let source = Source::local(&format!("http://127.0.0.1:{port}"));
        let u = Updater::start_with(
            source,
            None,
            Version::new(0, 1, 0),
            UpdateSettings { auto_check: true, beta: true },
            timing(Duration::from_millis(10)),
            Arc::new(|| {}),
        );
        let st = wait_until(&u, "the first automatic check", |s| s.last.is_some());
        assert!(matches!(st.last, Some(Err(CheckError::Network(_)))), "{:?}", st.last);
        assert!(st.last_check.is_some() && !st.checking);
    }

    /// The whole path against a fake GitHub: the automatic check finds the beta, nothing is installed until
    /// `install` (the click), then only the exes and documents change in the fake program folder.
    #[test]
    fn a_found_update_installs_only_after_the_click() {
        use install::tests as fake;
        let zip = fake::release_zip(b"new app", b"new cli");
        let sums = format!("{}  {}\n", fake::sha_hex(&zip), fake::ZIP);
        let gh = fake::FakeGitHub::start(move |base| {
            let mut routes = fake::asset_routes(base, &zip, &sums);
            routes.push(("/repos/o/r/releases".into(), fake::ok(fake::releases_json(base))));
            routes
        });
        let dir = tempfile::tempdir().unwrap();
        let inst = dir.path().join("Muhatap");
        fs::create_dir_all(&inst).unwrap();
        fake::fake_install(&inst);
        let before = fake::untouched(&inst);

        let u = Updater::start_with(
            gh.source(),
            Some(inst.clone()),
            Version::new(0, 1, 0),
            UpdateSettings { auto_check: true, beta: true },
            timing(Duration::from_millis(10)),
            Arc::new(|| {}),
        );
        let st = wait_until(&u, "the automatic check", |s| s.last.is_some());
        assert_eq!(st.available().map(|c| c.version.to_string()), Some("0.2.0-beta.1".into()), "{:?}", st.last);
        assert!(!st.protected);
        assert!(matches!(st.install, InstallState::Idle), "nothing is installed without the click");
        assert_eq!(fs::read(inst.join("muhatap.exe")).unwrap(), b"old app");

        u.install();
        let st = wait_until(&u, "the install", |s| {
            matches!(s.install, InstallState::Installed(_) | InstallState::Failed { .. })
        });
        let installed = Restart::Update(Version::parse("0.2.0-beta.1").unwrap());
        assert!(matches!(&st.install, InstallState::Installed(r) if *r == installed), "{:?}", st.install);
        assert!(st.can_revert && st.previous == Some(Version::new(0, 1, 0)));
        assert_eq!(fs::read(inst.join("muhatap.exe")).unwrap(), b"new app");
        assert_eq!(fs::read(inst.join("muhatap-cli.exe")).unwrap(), b"new cli");
        assert_eq!(fs::read(inst.join("muhatap.exe.old")).unwrap(), b"old app");
        let marker = read_pending(&inst).unwrap();
        assert_eq!((marker.version.as_str(), marker.from.as_deref()), ("0.2.0-beta.1", Some("0.1.0")));
        fs::remove_file(inst.join(PENDING_FILE)).unwrap();
        assert_eq!(fake::untouched(&inst), before, "every data folder stays as it was");
    }

    #[test]
    fn install_without_an_offer_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::local("http://127.0.0.1:9");
        let u = Updater::start_with(
            source,
            Some(dir.path().into()),
            Version::new(0, 1, 0),
            OFF,
            timing(Duration::ZERO),
            Arc::new(|| {}),
        );
        u.install();
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(u.status().install, InstallState::Idle));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A fake program folder right after an update: new exes, the previous ones as `.old`, and the marker.
    fn updated_folder(dir: &Path) {
        for (name, data) in [
            ("muhatap.exe", b"new app".as_slice()),
            ("muhatap-cli.exe", b"new cli"),
            ("muhatap.exe.old", b"old app"),
            ("muhatap-cli.exe.old", b"old cli"),
        ] {
            fs::write(dir.join(name), data).unwrap();
        }
        let pending = Pending::now(&Version::parse("0.2.0").unwrap(), Some(&Version::new(0, 1, 0)));
        write_pending(dir, &pending).unwrap();
    }

    #[test]
    fn the_previous_version_goes_once_the_new_one_has_run_long_enough() {
        let dir = tempfile::tempdir().unwrap();
        updated_folder(dir.path());
        let t = Timing { first_check: Duration::from_secs(3600), confirm_after: Duration::from_millis(50) };
        let source = Source::local("http://127.0.0.1:9");
        let u = Updater::start_with(source, Some(dir.path().into()), Version::new(0, 2, 0), OFF, t, Arc::new(|| {}));
        let st = u.status();
        assert!(st.can_revert && st.previous == Some(Version::new(0, 1, 0)), "kept until confirmed");
        wait_until(&u, "the confirmation", |s| !s.can_revert);
        assert!(!dir.path().join("muhatap.exe.old").exists() && !dir.path().join("muhatap-cli.exe.old").exists());
        assert!(!dir.path().join(PENDING_FILE).exists());
        assert_eq!(fs::read(dir.path().join("muhatap.exe")).unwrap(), b"new app");
    }

    #[test]
    fn return_to_previous_version_swaps_back_and_asks_for_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        updated_folder(dir.path());
        let source = Source::local("http://127.0.0.1:9");
        let u = Updater::start_with(
            source,
            Some(dir.path().into()),
            Version::new(0, 2, 0),
            OFF,
            timing(Duration::from_secs(3600)),
            Arc::new(|| {}),
        );
        u.revert();
        let st = wait_until(&u, "the revert", |s| matches!(s.install, InstallState::Installed(_)));
        let back = Restart::Revert { to: Some(Version::new(0, 1, 0)) };
        assert!(matches!(&st.install, InstallState::Installed(r) if *r == back), "{:?}", st.install);
        assert!(!st.can_revert);
        assert_eq!(fs::read(dir.path().join("muhatap.exe")).unwrap(), b"old app");
        assert_eq!(fs::read(dir.path().join("muhatap-cli.exe")).unwrap(), b"old cli");
        assert_eq!(fs::read(dir.path().join("muhatap.exe.bad")).unwrap(), b"new app");
        assert!(!dir.path().join(PENDING_FILE).exists());
    }

    #[test]
    fn a_revert_without_a_previous_version_reports_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("muhatap.exe"), b"app").unwrap();
        let source = Source::local("http://127.0.0.1:9");
        let u = Updater::start_with(
            source,
            Some(dir.path().into()),
            Version::new(0, 2, 0),
            OFF,
            timing(Duration::from_secs(3600)),
            Arc::new(|| {}),
        );
        assert!(!u.status().can_revert);
        u.revert();
        let st = wait_until(&u, "the failed revert", |s| s.revert_failed);
        assert!(matches!(st.install, InstallState::Idle));
        assert_eq!(fs::read(dir.path().join("muhatap.exe")).unwrap(), b"app");
    }

    #[test]
    fn a_rollback_note_shows_once() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(ROLLED_BACK_FILE), "0.2.0-beta.2\n").unwrap();
        let start = || {
            let source = Source::local("http://127.0.0.1:9");
            let t = timing(Duration::from_secs(3600));
            Updater::start_with(source, Some(dir.path().into()), Version::new(0, 2, 0), OFF, t, Arc::new(|| {}))
        };
        assert_eq!(start().status().rolled_back.as_deref(), Some("0.2.0-beta.2"));
        assert!(!dir.path().join(ROLLED_BACK_FILE).exists());
        assert_eq!(start().status().rolled_back, None);
    }

    #[test]
    fn rolling_back_puts_the_previous_exes_back_and_leaves_the_note() {
        // Only the file part; no process is started.
        let dir = tempfile::tempdir().unwrap();
        updated_folder(dir.path());
        restore_after_failure(dir.path(), &Version::parse("0.2.0").unwrap()).unwrap();
        assert_eq!(fs::read(dir.path().join("muhatap.exe")).unwrap(), b"old app");
        assert_eq!(fs::read(dir.path().join("muhatap.exe.bad")).unwrap(), b"new app");
        assert_eq!(fs::read_to_string(dir.path().join(ROLLED_BACK_FILE)).unwrap(), "0.2.0");
        assert!(!dir.path().join(PENDING_FILE).exists());
    }
}
