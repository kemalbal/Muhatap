//! Cross-process lock file. OWNER: store agent.
//!
//! The lock file holds `pid@host` and a per-lock token. A lock left by a crashed Muhatap on this computer is taken
//! over at once (its process is gone); any other lock is taken over only when it is older than a minute. The
//! takeover renames the old file aside first, so two writers that both find it stale cannot both win, and a lock
//! is removed on drop only while it still holds our token.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;

/// Lock-file suffix used when none is configured.
pub const DEFAULT_SUFFIX: &str = ".lock";

/// A lock older than this is assumed to belong to a crashed writer.
const STALE_AFTER: Duration = Duration::from_secs(60);
const RETRY_EVERY: Duration = Duration::from_millis(100);
/// How long "access denied" without a lock file is retried before the folder counts as not writable (Windows also
/// reports it for a lock file that is being deleted).
const DENIED_FOR: Duration = Duration::from_secs(1);

/// Why a lock could not be taken. Typed, so the app can tell the user in plain words what to do.
#[derive(Debug)]
pub enum LockError {
    /// Another writer holds the lock for longer than the wait.
    Busy {
        path: PathBuf,
        /// `pid@host` of the holder as written in the lock file (empty when another tool wrote nothing).
        holder: String,
    },
    /// The folder does not allow creating the lock file (read-only, no permission).
    NotWritable { path: PathBuf, source: std::io::Error },
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy { path, holder } if holder.is_empty() => {
                write!(f, "another program is saving this file (lock {}); try again in a moment", path.display())
            }
            Self::Busy { path, holder } => write!(
                f,
                "another program ({holder}) is saving this file (lock {}); try again in a moment",
                path.display()
            ),
            Self::NotWritable { path, .. } => {
                write!(f, "the folder of {} cannot be written to (read-only or no permission)", path.display())
            }
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Busy { .. } => None,
            Self::NotWritable { source, .. } => Some(source),
        }
    }
}

impl LockError {
    /// The lock error anywhere in `e`'s chain.
    pub fn find(e: &anyhow::Error) -> Option<&Self> {
        e.chain().find_map(|c| c.downcast_ref::<Self>())
    }
}

/// Held while writing; the lock file is removed on drop.
#[derive(Debug)]
pub struct FileLock {
    path: PathBuf,
    content: String,
}

impl FileLock {
    /// Creates `<target><suffix>` exclusively, retrying every 100 ms until `wait`. A lock whose process is gone (same
    /// computer) or that is older than 60 s is treated as left over by a crashed writer and taken over. `suffix` is
    /// configurable so that another tool editing the same file can share the lock; an empty suffix falls back to
    /// [`DEFAULT_SUFFIX`].
    pub fn acquire(target: &Path, suffix: &str, wait: Duration) -> Result<Self> {
        let suffix = if suffix.is_empty() { DEFAULT_SUFFIX } else { suffix };
        let mut name = target.as_os_str().to_owned();
        name.push(suffix);
        let path = PathBuf::from(name);
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let content = format!("{}@{}\n{}\n", std::process::id(), host(), token());
        let deadline = Instant::now() + wait;
        let mut denied_since: Option<Instant> = None;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    // The token makes the drop safe; a lock whose content could not be written is still a lock.
                    let _ = f.write_all(content.as_bytes()).and_then(|()| f.sync_data());
                    return Ok(Self { path, content });
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied && !path.exists() => {
                    let since = *denied_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= DENIED_FOR || Instant::now() >= deadline {
                        return Err(LockError::NotWritable { path, source: e }.into());
                    }
                    std::thread::sleep(RETRY_EVERY);
                }
                Err(e) if matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::PermissionDenied) => {
                    denied_since = None;
                    let held = std::fs::read_to_string(&path).unwrap_or_default();
                    if is_abandoned(&path, &held) && take_over(&path, &held) {
                        continue;
                    }
                    if Instant::now() >= deadline {
                        let holder = held.lines().next().unwrap_or("").trim().to_string();
                        return Err(LockError::Busy { path, holder }.into());
                    }
                    std::thread::sleep(RETRY_EVERY);
                }
                Err(e) => return Err(anyhow::Error::new(e).context(format!("creating lock {}", path.display()))),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // A lock that another writer took over (we were too slow) is theirs now and stays.
        if std::fs::read_to_string(&self.path).is_ok_and(|c| c == self.content) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// This computer's name as the lock files record it.
fn host() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_default().trim().to_string()
}

/// A token unique to one lock of this process.
fn token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{nanos:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Whether the lock at `path` (content `held`) belongs to no live writer: its process on this computer is gone, or
/// it is older than [`STALE_AFTER`].
fn is_abandoned(path: &Path, held: &str) -> bool {
    let owner = held.lines().next().unwrap_or("").trim();
    if let Some((pid, on)) = owner.split_once('@')
        && let Ok(pid) = pid.parse::<u32>()
        && !on.is_empty()
        && on.eq_ignore_ascii_case(&host())
        && pid != std::process::id()
        && !process_alive(pid)
    {
        return true;
    }
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > STALE_AFTER)
}

/// Removes an abandoned lock without racing another writer that does the same: the file is renamed aside (only one
/// rename can succeed) and deleted only when it is the lock that was judged abandoned. A fresh lock taken in
/// between is put back. Returns whether the caller should try to create the lock again.
fn take_over(path: &Path, held: &str) -> bool {
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".{}.stale", token()));
    let aside = PathBuf::from(aside);
    if std::fs::rename(path, &aside).is_err() {
        // Someone else moved or removed it first; just try again.
        return true;
    }
    let moved = std::fs::read_to_string(&aside).unwrap_or_default();
    if moved == held {
        let _ = std::fs::remove_file(&aside);
        return true;
    }
    // That was a new writer's lock: give it back unless yet another lock exists by now.
    let _ = std::fs::hard_link(&aside, path);
    let _ = std::fs::remove_file(&aside);
    false
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain Win32 calls on a process id; the handle is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // No such process; any other failure (access denied) means it exists.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &raw mut code) != 0;
        CloseHandle(handle);
        // A process that still runs reports STILL_ACTIVE; one that ended (its process object kept by another
        // handle) its exit code. A failed query counts as alive (the age rule still applies).
        !ok || code == STILL_ACTIVE.cast_unsigned()
    }
}

#[cfg(not(windows))]
fn process_alive(pid: u32) -> bool {
    // Without /proc nothing is known, and an unknown process counts as alive (the age rule still applies).
    let proc = Path::new("/proc");
    !proc.exists() || proc.join(pid.to_string()).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_secs(1)).unwrap();
        let busy = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(250)).unwrap_err();
        let Some(LockError::Busy { holder, .. }) = LockError::find(&busy) else { panic!("{busy:#}") };
        assert!(holder.starts_with(&format!("{}@", std::process::id())), "{holder}");
        drop(lock);
        assert!(FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(250)).is_ok());
    }

    #[test]
    fn custom_suffix_names_the_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock = FileLock::acquire(&target, ".lck", Duration::from_secs(1)).unwrap();
        assert!(dir.path().join("x.csv.lck").exists());
        assert!(!dir.path().join("x.csv.lock").exists());
        // A different suffix is a different lock.
        assert!(FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(250)).is_ok());
        assert!(FileLock::acquire(&target, ".lck", Duration::from_millis(250)).is_err());
        drop(lock);
        assert!(!dir.path().join("x.csv.lck").exists());
    }

    #[test]
    fn stale_lock_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock_path = dir.path().join("x.csv.lock");
        let f = std::fs::File::create(&lock_path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(120)).unwrap();
        drop(f);
        let lock = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(300)).unwrap();
        assert!(lock_path.exists());
        drop(lock);
        assert!(!lock_path.exists());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "no side file is left: {left:?}");
    }

    #[test]
    fn a_lock_of_a_crashed_process_on_this_computer_is_taken_over_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock_path = dir.path().join("x.csv.lock");
        // A fresh lock whose process does not exist (pids are multiples of 4 on Windows; this one is huge).
        std::fs::write(&lock_path, format!("4294967291@{}\nold\n", host())).unwrap();
        let started = Instant::now();
        let lock = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_secs(3)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(lock);
        // A fresh lock of a live process (this one, from "another" writer) is waited for.
        std::fs::write(&lock_path, format!("{}@{}\nother\n", std::process::id(), host())).unwrap();
        assert!(FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(250)).is_err());
    }

    /// update check 1: a fresh lock of another process that still runs on this computer (the GUI writing while an
    /// agent's CLI wants the file) is waited for, never taken over; once that process ended its lock goes at once.
    #[cfg(windows)]
    #[test]
    fn a_lock_of_a_running_process_on_this_computer_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock_path = dir.path().join("x.csv.lock");
        let mut ping = std::process::Command::new("ping");
        ping.args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null());
        let mut child = crate::hide_console(&mut ping).spawn().unwrap();
        std::fs::write(&lock_path, format!("{}@{}\nother\n", child.id(), host())).unwrap();
        let busy = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_millis(300));
        // Only the child this test started is stopped. Its handle stays open until the end, so its pid is not reused.
        let _ = child.kill();
        let _ = child.wait();
        let busy = busy.unwrap_err();
        assert!(matches!(LockError::find(&busy), Some(LockError::Busy { .. })), "{busy:#}");
        assert!(lock_path.exists());

        let started = Instant::now();
        let lock = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_secs(3)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "the ended process's lock is taken over at once");
        drop(lock);
        drop(child);
    }

    #[test]
    fn drop_leaves_a_lock_that_is_no_longer_ours() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("x.csv");
        let lock_path = dir.path().join("x.csv.lock");
        let lock = FileLock::acquire(&target, DEFAULT_SUFFIX, Duration::from_secs(1)).unwrap();
        std::fs::write(&lock_path, "1@elsewhere\nnew\n").unwrap();
        drop(lock);
        assert!(lock_path.exists());
    }
}
