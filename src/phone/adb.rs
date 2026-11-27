//! Thin wrapper around `adb.exe`. Every child process is started with [`crate::hide_console`].
//!
//! OWNER: device agent.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// File name of the adb executable on this platform.
const ADB_EXE: &str = if cfg!(windows) { "adb.exe" } else { "adb" };

const SHELL_TIMEOUT: Duration = Duration::from_secs(30);
const EXEC_OUT_TIMEOUT: Duration = Duration::from_secs(20);
/// Time limit of a push, and the base of a pull's limit (see [`pull_timeout`]).
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
/// The slowest transfer rate a pull is given time for, in bytes per second (a slow wireless link). A 45-minute call
/// (about 173 MB) may take about 13 minutes; a fixed limit would cut every attempt of it short.
const MIN_PULL_RATE: u64 = 250 * 1024;
/// How often a running child is checked for completion.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// When adb last said that its server had another version than the client (another program's adb, for example
/// Android Studio's or scrcpy's): each one then kills the other's server, and the phone connection drops again and
/// again.
static LAST_VERSION_CONFLICT: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether adb's output reports a client/server version mismatch
/// ("adb server version (41) doesn't match this client (39); killing...").
pub fn mentions_version_conflict(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("doesn't match this client") || lower.contains("does not match this client")
}

/// Remembers a version conflict seen in `output`.
pub(crate) fn note_output(output: &str) {
    if mentions_version_conflict(output) {
        log::warn!("adb version conflict: {}", output.lines().find(|l| mentions_version_conflict(l)).unwrap_or(""));
        *LAST_VERSION_CONFLICT.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    }
}

/// Whether adb reported a version conflict within the last `window`.
pub fn version_conflict_within(window: Duration) -> bool {
    LAST_VERSION_CONFLICT.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|t| t.elapsed() <= window)
}

#[derive(Debug, Clone)]
pub struct Adb {
    pub path: PathBuf,
}

/// Everything a finished adb invocation produced.
struct Captured {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Adb {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Finds adb: `configured` if it exists, then `tools_dir/platform-tools/adb.exe`, then `PATH`.
    pub fn locate(configured: Option<&Path>, tools_dir: &Path) -> Option<PathBuf> {
        if let Some(path) = configured.filter(|p| p.is_file()) {
            return Some(path.to_path_buf());
        }
        let bundled = tools_dir.join("platform-tools").join(ADB_EXE);
        if bundled.is_file() {
            return Some(bundled);
        }
        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var).map(|dir| dir.join(ADB_EXE)).find(|candidate| candidate.is_file())
    }

    /// Runs `adb <args>` and returns stdout+stderr as text. Kills the process after `timeout`.
    ///
    /// A non-zero exit status is not an error here: adb reports many failures (`adb connect`, `adb pair`) as text
    /// with exit code 0, and callers inspect the text.
    pub fn run(&self, args: &[&str], timeout: Duration) -> Result<String> {
        let out = self.capture(args, timeout)?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok(text)
    }

    /// `adb version`'s first line, for the log (which adb is in use, and which version).
    pub fn version(&self) -> String {
        match self.run(&["version"], SHELL_TIMEOUT) {
            Ok(text) => text.lines().next().unwrap_or_default().trim().to_string(),
            Err(e) => format!("{e:#}"),
        }
    }

    /// `adb -s <serial> shell <cmd>`, text output, 30 s timeout.
    pub fn shell(&self, serial: &str, cmd: &str) -> Result<String> {
        self.run(&["-s", serial, "shell", cmd], SHELL_TIMEOUT)
    }

    /// `adb -s <serial> exec-out <cmd>`, raw bytes (binary safe), 20 s timeout.
    pub fn exec_out(&self, serial: &str, cmd: &str) -> Result<Vec<u8>> {
        Ok(self.capture(&["-s", serial, "exec-out", cmd], EXEC_OUT_TIMEOUT)?.stdout)
    }

    /// Long-running `adb -s <serial> shell <cmd>` with stdout and stderr piped (for the watcher stream).
    ///
    /// stdin is closed. The local adb client's own messages (why the stream ended, a version conflict) arrive on
    /// stderr, which the caller must read; append `2>&1` to `cmd` to receive the remote's stderr on stdout.
    pub fn spawn_shell(&self, serial: &str, cmd: &str) -> Result<Child> {
        let mut command = Command::new(&self.path);
        command.args(["-s", serial, "shell", cmd]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::hide_console(&mut command);
        command.spawn().with_context(|| self.spawn_error())
    }

    pub fn push(&self, serial: &str, local: &Path, remote: &str) -> Result<()> {
        let local = local.to_string_lossy();
        self.transfer(&["-s", serial, "push", &local, remote], "send a file to", TRANSFER_TIMEOUT)
    }

    /// Copies `remote` (`size` bytes, which sets the time limit: [`pull_timeout`]) to `local`.
    pub fn pull(&self, serial: &str, remote: &str, local: &Path, size: u64) -> Result<()> {
        let local = local.to_string_lossy();
        self.transfer(&["-s", serial, "pull", remote, &local], "copy a file from", pull_timeout(size))
    }

    /// Runs a push/pull and turns a failure into an error carrying adb's message.
    fn transfer(&self, args: &[&str], what: &str, timeout: Duration) -> Result<()> {
        let out = self.capture(args, timeout)?;
        if out.status.success() {
            return Ok(());
        }
        let message = String::from_utf8_lossy(&out.stderr);
        let message = message.trim();
        bail!("Could not {what} the phone: {}", if message.is_empty() { "adb reported an error" } else { message })
    }

    fn spawn_error(&self) -> String {
        format!("Could not start adb ({}). Is it installed?", self.path.display())
    }

    /// Spawns adb, drains both pipes on their own threads (so a chatty child cannot fill a pipe and block) and waits
    /// for it, killing it when `timeout` expires.
    fn capture(&self, args: &[&str], timeout: Duration) -> Result<Captured> {
        let mut command = Command::new(&self.path);
        command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        crate::hide_console(&mut command);
        let mut child = command.spawn().with_context(|| self.spawn_error())?;

        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());

        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().context("Could not check on adb")? {
                break status;
            }
            if Instant::now() >= deadline {
                // Best effort. The reader threads are left to finish on their own: a daemon that adb itself
                // started may keep the pipes open, and we must not wait for it.
                let _ = child.kill();
                let _ = child.wait();
                bail!(
                    "adb {} did not finish within {} seconds",
                    args.iter().find(|a| !a.starts_with('-')).copied().unwrap_or(""),
                    timeout.as_secs()
                );
            }
            thread::sleep(POLL_INTERVAL);
        };
        let captured = Captured { status, stdout: join(stdout), stderr: join(stderr) };
        note_output(&String::from_utf8_lossy(&captured.stderr));
        Ok(captured)
    }
}

/// Time limit of pulling `size` bytes: [`TRANSFER_TIMEOUT`] plus the time the file takes at [`MIN_PULL_RATE`].
fn pull_timeout(size: u64) -> Duration {
    TRANSFER_TIMEOUT + Duration::from_secs(size / MIN_PULL_RATE)
}

/// Reads a pipe to the end on a background thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            // A read error (pipe broken by a kill) just ends the capture with what we have.
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn join(handle: thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle.join().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_prefers_configured_file() {
        let dir = std::env::temp_dir().join(format!("muhatap-adb-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("my-adb");
        std::fs::write(&fake, b"").unwrap();
        assert_eq!(Adb::locate(Some(&fake), &dir), Some(fake.clone()));

        // A missing configured path falls through to the bundled platform-tools folder.
        let bundled_dir = dir.join("platform-tools");
        std::fs::create_dir_all(&bundled_dir).unwrap();
        let bundled = bundled_dir.join(ADB_EXE);
        std::fs::write(&bundled, b"").unwrap();
        assert_eq!(Adb::locate(Some(&dir.join("missing")), &dir), Some(bundled));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recognises_version_conflicts() {
        assert!(mentions_version_conflict(
            "adb server version (41) doesn't match this client (39); killing...\n* daemon started successfully"
        ));
        assert!(!mentions_version_conflict("List of devices attached\n192.168.1.110:40755\tdevice\n"));
    }

    #[test]
    fn a_pull_gets_time_for_its_size() {
        assert_eq!(pull_timeout(0), TRANSFER_TIMEOUT);
        // A 45-minute stereo 16 kHz call: 64 KB/s.
        let long_call = 45 * 60 * 64_000;
        let limit = pull_timeout(long_call);
        assert!(limit > Duration::from_secs(700), "{limit:?}");
        // It still finishes in time over a slow wireless link (1.2 MB/s needs about 145 s).
        assert!(limit.as_secs_f64() > long_call as f64 / 1_200_000.0);
    }

    #[test]
    fn missing_binary_has_friendly_error() {
        let adb = Adb::new(PathBuf::from("definitely-not-adb-xyz"));
        let err = adb.run(&["devices"], Duration::from_secs(2)).unwrap_err();
        assert!(err.to_string().contains("Could not start adb"), "{err}");
    }

    #[cfg(windows)]
    #[test]
    fn captures_output_and_enforces_timeout() {
        let cmd = Adb::new(PathBuf::from("cmd.exe"));
        let out = cmd.run(&["/C", "echo hello"], Duration::from_secs(10)).unwrap();
        assert_eq!(out.trim(), "hello");

        let started = Instant::now();
        let err = cmd.run(&["/C", "ping -n 20 127.0.0.1 >nul"], Duration::from_millis(500)).unwrap_err();
        assert!(err.to_string().contains("did not finish"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
